// SPDX-License-Identifier: GPL-3.0-only

//! Signalling with qemu-dbus-webrtc over its WebSocket (protocol `qdw.v1`, one protobuf message
//! per binary WebSocket message): the client says which codecs it decodes, the server offers,
//! the client answers, and both trickle their ICE candidates.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use futures::{SinkExt, StreamExt};
use libwebrtc::peer_connection::TrackEvent;
use libwebrtc::prelude::*;
use libwebrtc::video_frame::EncodedVideoCodec;
use log::{debug, info, warn};
use qdw_protocol::Message as _;
use qdw_protocol::v1::{
    ClientMessage, ControlMessage, DeviceMap, EncodeLatency, Hello, IceCandidate as WireIce, Input,
    InputEvent, Leave, Monitor, MonitorLayout, PointerUpdate, ServerMessage,
    SessionDescription as WireSdp, VideoPause, client_message, control_message, ended,
    server_message,
};
use qdw_protocol::{
    CAMERA_CHANNEL, CLIPBOARD_CHANNEL, CONTROL_CHANNEL, INPUT_CHANNEL, IPP_CHANNEL,
    POINTER_CHANNEL, USB_CHANNEL,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// How long the TLS and WebSocket handshakes may take once TCP is connected: a proxy or a
/// middlebox that accepts the connection and never answers must not hang the client.
const HANDSHAKE_TIME: std::time::Duration = std::time::Duration::from_secs(15);
/// How long the server may take to offer after the hello: it checks the password and may start
/// the VM first (it gives that 15 s).
const OFFER_TIME: std::time::Duration = std::time::Duration::from_secs(45);
/// How often the client pings the server: proxies close a WebSocket that stays idle, and the
/// pongs show the server is still there.
const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
/// How long the signalling may stay silent, pongs included, once the server offered: past that,
/// the connection is lost. The server reads its socket all along a session, so it pongs.
const SILENCE_TIME: std::time::Duration = std::time::Duration::from_secs(45);
/// How long a close waits for the other side to finish the close handshake.
const CLOSE_TIME: std::time::Duration = std::time::Duration::from_millis(500);

/// A running session: the received video tracks arrive on `tracks`, each with the guest screen
/// it shows (0 the first), the
/// guest's sound on `audio`, the guest pointer's shape and visibility on `pointer`, keyboard and mouse go out through `input`,
/// and `signalling` ends with the reason the session ended.
pub struct Session {
    pub tracks: mpsc::UnboundedReceiver<(usize, RtcVideoTrack)>,
    pub audio: mpsc::UnboundedReceiver<RtcAudioTrack>,
    pub pointer: mpsc::UnboundedReceiver<PointerUpdate>,
    pub input: InputSender,
    /// What the client wants of its session: the video paused while the window is hidden.
    pub control: ControlSender,
    /// The guest clipboard's messages, and the way to send ours.
    pub clipboard: mpsc::UnboundedReceiver<crate::clipboard::Event>,
    pub clipboard_sender: crate::clipboard::ClipboardSender,
    pub signalling: JoinHandle<Result<()>>,
    /// The state of the peer connection, as libwebrtc reports it.
    pub connection: tokio::sync::watch::Receiver<PeerConnectionState>,
    /// What the server's offer says of the VM, once it came.
    pub offer: tokio::sync::watch::Receiver<Option<Offer>>,
    peer_connection: PeerConnection,
    /// To the signalling task: the user closes the session.
    local: mpsc::UnboundedSender<Local>,
    // Every data channel the server opened. A channel's callbacks are unregistered when its last
    // handle drops, so the session keeps them all for its lifetime.
    _channels: Arc<Mutex<Vec<DataChannel>>>,
    // Holds the sockets and threads of the peer connection: it lives as long as the session.
    _factory: PeerConnectionFactory,
    // The microphone's track, and its capture while the guest records.
    _microphone: Arc<Mutex<Mic>>,
    /// The mids of the guest screens' video tracks, in screen order, once the offer came.
    screen_mids: Arc<Mutex<Vec<String>>>,
    // The client cameras, served while the session lasts.
    cameras: Arc<Mutex<Option<crate::cameras::Cameras>>>,
    // The client USB devices, likewise.
    usb: Arc<Mutex<Option<crate::usb::Usb>>>,
    // The client printers, likewise.
    ipp: Arc<Mutex<Option<crate::ipp::Ipp>>>,
}

/// What the server's offer says of the VM, besides the media.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Offer {
    /// Its name, for the user; empty from a server that does not say it.
    pub vm_name: String,
    /// How many USB devices the client may attach at once; none for a shadow client.
    pub usb_slots: u32,
}

/// The peer connection's ICE configuration from the server's `offer`: its STUN servers, its
/// TURN servers with their credentials, and the relay alone when it says so.
fn ice_configuration(offer: &WireSdp) -> RtcConfiguration {
    let mut config = RtcConfiguration::default();
    if !offer.ice_servers.is_empty() {
        config.ice_servers.push(IceServer {
            urls: offer.ice_servers.clone(),
            username: String::new(),
            password: String::new(),
        });
    }
    config
        .ice_servers
        .extend(offer.turn_servers.iter().map(|t| IceServer {
            urls: t.urls.clone(),
            username: t.username.clone(),
            password: t.credential.clone(),
        }));
    if offer.relay_only {
        config.ice_transport_type = IceTransportsType::Relay;
    }
    config
}

impl Session {
    pub fn peer_connection(&self) -> &PeerConnection {
        &self.peer_connection
    }

    /// The mids of the guest screens' video tracks, in screen order (0 the first): what tells
    /// a video stream's statistics apart. Filled once the server's offer came.
    pub fn screen_mids(&self) -> Arc<Mutex<Vec<String>>> {
        self.screen_mids.clone()
    }

    /// Ends the session as the user closes it: a clean close of the WebSocket (the server takes
    /// it as an end, not a loss), then of the peer connection. Waits at most `within`.
    pub async fn close(&mut self, within: std::time::Duration) {
        let _ = self.local.send(Local::Close);
        let _ = tokio::time::timeout(within, &mut self.signalling).await;
        self.peer_connection.close();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.signalling.abort();
        // The callbacks hold the channels and senders: release them with the connection.
        self.peer_connection.on_data_channel(None);
        self.peer_connection.on_track(None);
        self.control.detach();
        if let Some(cameras) = self.cameras.lock().unwrap().take() {
            cameras.detach();
        }
        if let Some(usb) = self.usb.lock().unwrap().take() {
            usb.detach();
        }
        if let Some(ipp) = self.ipp.lock().unwrap().take() {
            ipp.detach();
        }
        self.peer_connection.close();
    }
}

/// Sends keyboard and mouse events on the server's `input` data channel. Cheap to clone; events
/// sent before the channel is open are dropped, as the guest could not have seen them anyway.
#[derive(Clone, Default)]
pub struct InputSender {
    channel: Arc<Mutex<Option<DataChannel>>>,
}

impl InputSender {
    /// Sends `events` as one `Input` message, applied in order. Returns whether it was sent.
    pub fn send(&self, events: Vec<InputEvent>) -> bool {
        if events.is_empty() {
            return true;
        }
        let guard = self.channel.lock().unwrap();
        let Some(channel) = guard.as_ref() else {
            return false;
        };
        if channel.state() != DataChannelState::Open {
            return false;
        }
        let bytes = Input { events }.encode_to_vec();
        match channel.send(&bytes, true) {
            Ok(()) => true,
            Err(e) => {
                warn!("input not sent: {e:?}");
                false
            }
        }
    }
}

/// Sends what the client wants of its session on the server's `control` data channel. Cheap to
/// clone. The latest wish is kept and sent when the channel opens, so a window minimised before
/// it does still pauses the video.
#[derive(Clone, Default)]
pub struct ControlSender {
    state: Arc<Mutex<Control>>,
    /// The server's latest estimate of the bandwidth to this client, in kbit/s; 0 before any.
    estimate: Arc<std::sync::atomic::AtomicU32>,
    /// Whether the guest records, so the microphone is wanted, as the server last said.
    microphone: Arc<tokio::sync::watch::Sender<bool>>,
    /// Whether the guest takes the pointer by relative moves, as the server last said.
    relative: Arc<tokio::sync::watch::Sender<bool>>,
    /// The latest encoding latency the server said for each guest screen, with when it came.
    encode: Arc<Mutex<std::collections::HashMap<u32, (EncodeLatency, std::time::Instant)>>>,
    /// The VM's usb-redir slots and what holds them, as the server last said.
    device_map: Arc<Mutex<Option<DeviceMap>>>,
}

#[derive(Default)]
struct Control {
    channel: Option<DataChannel>,
    paused: bool,
    /// The screens the client wants the guest at, one per monitor, once known.
    layout: Option<Vec<Monitor>>,
}

impl ControlSender {
    /// Pauses the video (the window is hidden) or resumes it; the sound goes on.
    pub fn pause(&self, paused: bool) {
        let mut state = self.state.lock().unwrap();
        if state.paused == paused {
            return;
        }
        state.paused = paused;
        Self::send_pause(&state);
    }

    /// Asks the guest's screen at `width` x `height` pixels (the window's, so the video shows
    /// unscaled), `width_mm` x `height_mm` in physical size (0 when unknown). The server waits
    /// for the size to settle; the same size is not asked twice.
    pub fn layout(&self, width: u32, height: u32, width_mm: u32, height_mm: u32) {
        self.monitors(vec![Monitor {
            x: 0,
            y: 0,
            width,
            height,
            width_mm,
            height_mm,
        }]);
    }

    /// Asks one guest screen per monitor, the first at (0, 0) and the others where they are
    /// from it, in pixels: the guest arranges its desktop likewise. The first monitor shows the
    /// first screen. The same layout is not asked twice.
    pub fn monitors(&self, monitors: Vec<Monitor>) {
        let mut state = self.state.lock().unwrap();
        if monitors.is_empty() || state.layout.as_ref() == Some(&monitors) {
            return;
        }
        state.layout = Some(monitors);
        Self::send_layout(&state);
    }

    fn send_pause(state: &Control) {
        let message = control_message::Message::VideoPause(VideoPause {
            paused: state.paused,
        });
        if Self::send(state, message) {
            info!("video {}", if state.paused { "paused" } else { "resumed" });
        }
    }

    fn send_layout(state: &Control) {
        let Some(monitors) = state.layout.clone() else {
            return;
        };
        let asked: Vec<String> = monitors
            .iter()
            .map(|m| format!("{}x{} at {},{}", m.width, m.height, m.x, m.y))
            .collect();
        let message = control_message::Message::MonitorLayout(MonitorLayout { monitors });
        if Self::send(state, message) {
            debug!("guest screens asked: {}", asked.join(", "));
        }
    }

    /// Sends `message` if the channel is open; whether it went.
    fn send(state: &Control, message: control_message::Message) -> bool {
        let Some(channel) = state.channel.as_ref() else {
            return false;
        };
        if channel.state() != DataChannelState::Open {
            return false;
        }
        let message = ControlMessage {
            message: Some(message),
        };
        match channel.send(&message.encode_to_vec(), true) {
            Ok(()) => true,
            Err(e) => {
                warn!("control message not sent: {e:?}");
                false
            }
        }
    }

    /// The server's estimate of the bandwidth to this client (its congestion control, sound
    /// and video), in kbit/s, once it sent one.
    pub fn bandwidth_kbps(&self) -> Option<u32> {
        match self.estimate.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            kbps => Some(kbps),
        }
    }

    /// Whether the guest takes the pointer by relative moves (no tablet, no guest agent): the
    /// client then holds the pointer and sends its moves ([`InputEvent`] `pointer_motion`).
    /// Absolute until the server says otherwise.
    /// How long each guest screen's frames took on the server, from the guest drawing them to
    /// their encoding handed to the transport (the mean and the longest), as it said within the
    /// last few seconds: a screen it stopped saying it for is no longer encoded.
    pub fn encode_latency(
        &self,
    ) -> std::collections::HashMap<usize, (std::time::Duration, std::time::Duration)> {
        let fresh = std::time::Duration::from_secs(3);
        self.encode
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, (_, at))| at.elapsed() < fresh)
            .map(|(&screen, (l, _))| {
                (
                    screen as usize,
                    (
                        std::time::Duration::from_micros(u64::from(l.mean_us)),
                        std::time::Duration::from_micros(u64::from(l.max_us)),
                    ),
                )
            })
            .collect()
    }

    pub fn pointer_relative(&self) -> tokio::sync::watch::Receiver<bool> {
        self.relative.subscribe()
    }

    /// The VM's usb-redir slots and what holds them (USB devices, cameras, printers, this
    /// connection's or not), once the server said it.
    pub fn device_map(&self) -> Option<DeviceMap> {
        self.device_map.lock().unwrap().clone()
    }

    /// Drops the channel and its callbacks, which hold this sender's state.
    fn detach(&self) {
        // Out of the lock first: libwebrtc holds its handler's lock while the state callback
        // takes ours, so unregistering under ours would take the two in the opposite order.
        let channel = self.state.lock().unwrap().channel.take();
        if let Some(channel) = channel {
            channel.on_state_change(None);
            channel.on_message(None);
        }
    }

    /// The server opened the channel: it sends the wish so far once open.
    fn attach(&self, channel: DataChannel) {
        // The server's side of the channel: what it knows of the session.
        let estimate = self.estimate.clone();
        let microphone = self.microphone.clone();
        let relative = self.relative.clone();
        let encode = self.encode.clone();
        let device_map = self.device_map.clone();
        channel.on_message(Some(Box::new(
            move |buffer: DataBuffer| match ControlMessage::decode(buffer.data) {
                Ok(ControlMessage {
                    message: Some(control_message::Message::BandwidthEstimate(b)),
                }) => {
                    estimate.store(b.kbps, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(ControlMessage {
                    message: Some(control_message::Message::Microphone(m)),
                }) => {
                    microphone.send_replace(m.wanted);
                }
                Ok(ControlMessage {
                    message: Some(control_message::Message::PointerMode(m)),
                }) => {
                    info!(
                        "guest pointer {}",
                        if m.relative { "relative" } else { "absolute" }
                    );
                    relative.send_replace(m.relative);
                }
                Ok(ControlMessage {
                    message: Some(control_message::Message::EncodeLatency(l)),
                }) => {
                    encode
                        .lock()
                        .unwrap()
                        .insert(l.screen, (l, std::time::Instant::now()));
                }
                Ok(ControlMessage {
                    message: Some(control_message::Message::DeviceMap(map)),
                }) => {
                    info!(
                        "guest USB slots: {} of {} taken",
                        map.devices.len(),
                        map.usb_slots
                    );
                    *device_map.lock().unwrap() = Some(map);
                }
                Ok(other) => debug!("control message not for a client: {other:?}"),
                Err(e) => warn!("unreadable control message: {e}"),
            },
        )));
        let state = self.state.clone();
        channel.on_state_change(Some(Box::new(move |s| {
            if s == DataChannelState::Open {
                let state = state.lock().unwrap();
                // The server starts with the video playing: only a pause is news.
                if state.paused {
                    ControlSender::send_pause(&state);
                }
                ControlSender::send_layout(&state);
            }
        })));
        let mut state = self.state.lock().unwrap();
        state.channel = Some(channel);
        if state.paused {
            Self::send_pause(&state);
        }
        Self::send_layout(&state);
    }
}

/// The server stops (stopped or restarted): the session is not over, the client may connect
/// again once the server is back.
#[derive(Debug, Clone, Copy)]
pub struct ServerStopping;

impl std::fmt::Display for ServerStopping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server is stopping")
    }
}

impl std::error::Error for ServerStopping {}

/// The server failed (its WebSocket closed with status 1011, or with one this client does not
/// know): unlike an end, the session may work again, the client connects again.
#[derive(Debug, Clone, Copy)]
pub struct ServerFailed(pub u16);

impl std::fmt::Display for ServerFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server failed (WebSocket close status {})", self.0)
    }
}

impl std::error::Error for ServerFailed {}

/// What the server's Close status `code` (RFC 6455 7.4.1) says of the session, as `qdw.proto`
/// defines it: 1000 (or none) a normal end, 1001 the server going away (it may come back),
/// anything else a failure the client may try again after.
fn closed_by_server(code: Option<u16>) -> anyhow::Error {
    match code {
        None | Some(1000) => Ending::Closed.into(),
        Some(1001) => ServerStopping.into(),
        Some(code) => ServerFailed(code).into(),
    }
}

/// The server could not be reached: no answer, refused, the network down, a WebSocket that
/// does not open.
#[derive(Debug, Clone, Copy)]
pub struct Unreachable;

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server cannot be reached")
    }
}

/// The server answered the WebSocket with an HTTP error: an unknown VM (404), a VM that is off
/// (503), not allowed (401, 403). `reason` is what the server says, empty when it says nothing.
#[derive(Debug, Clone)]
pub struct HttpRefused {
    pub status: u16,
    pub reason: String,
}

impl std::fmt::Display for HttpRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server answered HTTP {}", self.status)?;
        if !self.reason.is_empty() {
            write!(f, ": {}", self.reason)?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpRefused {}

/// Why the server ended the session (`ServerMessage.ended`): reconnecting would not help, or
/// would take the session back from another client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Another client took the session over.
    TakenOver,
    /// The connection broker withdrew the user's access: their sign-in was not renewed, their
    /// account was disabled, or their right to the VM was withdrawn.
    Revoked,
    /// The server closed the session cleanly, with nothing more to say: the VM or the server
    /// stopped, for one.
    Closed,
}

impl std::fmt::Display for Ending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TakenOver => "another client took the session over",
            Self::Revoked => "the user's access was withdrawn",
            Self::Closed => "the server closed the session",
        })
    }
}

impl std::error::Error for Ending {}

/// The server ended or refused the session on purpose (another client took it over, a wrong
/// request): reconnecting would not help, or would take the session back.
#[derive(Debug, Clone)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// The signalling is not encrypted (`ws://` to another machine): the user and password are not
/// sent, as anyone on the way could read them.
#[derive(Debug, Clone, Copy)]
pub struct Unencrypted;

impl std::fmt::Display for Unencrypted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the signalling is not encrypted: the user and password are not sent")
    }
}

impl std::error::Error for Unencrypted {}

/// Whether the user and password may go over the signalling WebSocket at `url`: encrypted
/// (`wss`), or to this machine (`ws://127.0.0.1`, `ws://[::1]`, `ws://localhost`), where they do
/// not cross a network, so a local test server needs no certificate.
pub fn protects_account(url: &str) -> bool {
    let Ok(request) = url.into_client_request() else {
        return false;
    };
    let uri = request.uri();
    uri.scheme_str() == Some("wss")
        || uri.host().is_some_and(|host| {
            let host = host.trim_matches(['[', ']']);
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}

/// The server's user and password, sent in `Hello`: they open the server's door, the guest's
/// own logon still guards the guest.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the password, not even in a log.
        f.debug_struct("Account")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// The server asks for its user and password: none was given, or a wrong one. The client asks
/// the user for them and connects again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Login {
    /// None given, and the server wants one.
    Required,
    /// The user or the password is wrong.
    Wrong,
}

impl Login {
    /// The server's words for each, in its `Error`.
    fn from_error(message: &str) -> Option<Self> {
        match message {
            "an account is required" => Some(Self::Required),
            "wrong user or password" => Some(Self::Wrong),
            _ => None,
        }
    }
}

impl std::fmt::Display for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Required => "the server asks for a user and password",
            Self::Wrong => "wrong user or password",
        })
    }
}

impl std::error::Error for Login {}

/// The codecs to put in `Hello`: what this factory can receive, as the server compares them
/// with its codec, each with its format parameters when it has any, as a browser's
/// `getCapabilities` lists them ("video/VP9;profile-id=1" announces VP9 in 4:4:4). Repair and
/// redundancy formats are not codecs; H.264 is never offered.
pub fn decodable_codecs(factory: &PeerConnectionFactory) -> Vec<String> {
    const NOT_CODECS: [&str; 5] = [
        "video/rtx",
        "video/red",
        "video/ulpfec",
        "video/flexfec-03",
        "video/H264",
    ];
    let mut seen = HashSet::new();
    factory
        .get_rtp_receiver_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| {
            !NOT_CODECS
                .iter()
                .any(|n| n.eq_ignore_ascii_case(&c.mime_type))
        })
        .map(|c| match c.sdp_fmtp_line.as_deref().map(str::trim) {
            Some(fmtp) if !fmtp.is_empty() => format!("{};{fmtp}", c.mime_type),
            _ => c.mime_type,
        })
        .filter(|codec| seen.insert(codec.to_ascii_lowercase()))
        .collect()
}

/// What the peer connection reports to the signalling task.
enum Local {
    Candidate(IceCandidate),
    /// Gathering is complete: send the empty candidate that marks the end.
    EndOfCandidates,
    /// The user closes the session: a clean close of the WebSocket.
    Close,
}

/// Connects to the signalling WebSocket at `url` (for example `wss://host:8090/vm/<uuid>/signal`)
/// and starts a session whose `passthrough` codecs reach the application still encoded.
///
/// Over `wss`, the server's certificate must be trusted by the system or be one of `pinned`;
/// otherwise the error holds a [`crate::tls::UntrustedCertificate`] (`downcast_ref`), for the
/// caller to ask the user and connect again with it pinned.
pub async fn connect(
    url: &str,
    passthrough: &[EncodedVideoCodec],
    pinned: &[crate::tls::Fingerprint],
) -> Result<Session> {
    connect_with(url, passthrough, &[], pinned, None, Redirected::default()).await
}

/// What the client redirects to the guest, as mstsc does: none of it unless given.
#[derive(Clone, Default)]
pub struct Redirected {
    pub cameras: Option<Arc<dyn crate::cameras::CameraSystem>>,
    pub usb: Option<Arc<dyn crate::usb::UsbSystem>>,
    pub printers: Option<Arc<dyn crate::ipp::IppSystem>>,
}

/// [`connect`], the `full_chroma` pass-through codecs decoded in 4:4:4 too (see
/// [`crate::peer_connection_factory`]), with the server's user and password if it asks for
/// them (a [`Login`] error otherwise), redirecting the client's devices of `redirected` to the guest. A user
/// or password is never sent where [`protects_account`] says no: an [`Unencrypted`] error.
pub async fn connect_with(
    url: &str,
    passthrough: &[EncodedVideoCodec],
    full_chroma: &[EncodedVideoCodec],
    pinned: &[crate::tls::Fingerprint],
    account: Option<Account>,
    redirected: Redirected,
) -> Result<Session> {
    let Redirected {
        cameras,
        usb,
        printers,
    } = redirected;
    // Checked before anything goes out: a downgraded link (http:// for https://) must not get
    // the password a wss:// server was given.
    if account
        .as_ref()
        .is_some_and(|a| !a.user.is_empty() || !a.password.is_empty())
        && !protects_account(url)
    {
        return Err(Unencrypted.into());
    }
    let sends_cameras = cameras.is_some();
    let factory = crate::peer_connection_factory(passthrough, full_chroma);
    let codecs = decodable_codecs(&factory);
    info!("decodable codecs: {codecs:?}");

    let request = url
        .into_client_request()
        .with_context(|| format!("not a WebSocket URL: {url}"))?;
    let uri = request.uri();
    let host = uri.host().context("no host in the URL")?.to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    let tcp = crate::net::connect(host.trim_matches(['[', ']']), port)
        .await
        .context(Unreachable)?;
    let (tls, refused) = crate::tls::client_config(pinned)?;
    let connector = tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(tls));
    let handshake = tokio::time::timeout(
        HANDSHAKE_TIME,
        tokio_tungstenite::client_async_tls_with_config(request, tcp, None, Some(connector)),
    )
    .await
    .map_err(|_| anyhow!("no TLS or WebSocket handshake with {url} within {HANDSHAKE_TIME:?}"))
    .context(Unreachable)?;
    let ws = match handshake {
        Ok((ws, _)) => ws,
        Err(e) => {
            // A refused certificate is the user's call, not a plain failure.
            if let Some(untrusted) = refused.lock().unwrap().take() {
                return Err(untrusted.into());
            }
            // The server says why it refused in the body (a VM that is off, unknown):
            // that, rather than the bare status.
            if let tokio_tungstenite::tungstenite::Error::Http(response) = &e
                && let Some(reason) = response
                    .body()
                    .as_deref()
                    .map(|b| String::from_utf8_lossy(b).trim().to_string())
                    .filter(|b| !b.is_empty())
            {
                return Err(HttpRefused {
                    status: response.status().as_u16(),
                    reason,
                }
                .into());
            }
            if let tokio_tungstenite::tungstenite::Error::Http(response) = &e {
                return Err(HttpRefused {
                    status: response.status().as_u16(),
                    reason: String::new(),
                }
                .into());
            }
            return Err(e)
                .with_context(|| format!("cannot open the signalling WebSocket {url}"))
                .context(Unreachable);
        }
    };

    let peer_connection = factory
        .create_peer_connection(RtcConfiguration::default())
        .map_err(|e| anyhow!("cannot create the peer connection: {e:?}"))?;

    let (local_tx, local_rx) = mpsc::unbounded_channel();
    let candidates = local_tx.clone();
    let closer = local_tx.clone();
    peer_connection.on_ice_candidate(Some(Box::new(move |c| {
        let _ = candidates.send(Local::Candidate(c));
    })));
    peer_connection.on_ice_gathering_state_change(Some(Box::new(move |state| {
        if state == IceGatheringState::Complete {
            let _ = local_tx.send(Local::EndOfCandidates);
        }
    })));
    let (connection_tx, connection) = tokio::sync::watch::channel(PeerConnectionState::New);
    peer_connection.on_connection_state_change(Some(Box::new(move |state| {
        info!("peer connection: {state:?}");
        connection_tx.send_replace(state);
    })));
    let (tracks_tx, tracks) = mpsc::unbounded_channel();
    let (audio_tx, audio) = mpsc::unbounded_channel();
    // The mids of the guest screens' tracks, set from the offer before it is applied: libwebrtc
    // announces the tracks while applying it.
    let screens: Arc<Mutex<Vec<String>>> = Arc::default();
    let screens_seen = screens.clone();
    let mut unknown = 0;
    peer_connection.on_track(Some(Box::new(move |event: TrackEvent| match event.track {
        MediaStreamTrack::Video(track) => {
            let mid = event.transceiver.mid();
            let screen = mid
                .as_ref()
                .and_then(|m| screens_seen.lock().unwrap().iter().position(|s| s == m))
                .unwrap_or_else(|| {
                    // Not one of the offer's screens: after them, in the order it comes.
                    unknown += 1;
                    screens_seen.lock().unwrap().len() + unknown - 1
                });
            info!("screen {screen}: video track (mid {mid:?})");
            let _ = tracks_tx.send((screen, track));
        }
        MediaStreamTrack::Audio(track) => {
            let _ = audio_tx.send(track);
        }
    })));

    // The server opens both data channels in its offer.
    let input = InputSender::default();
    let input_slot = input.channel.clone();
    let control = ControlSender::default();
    let control_slot = control.clone();
    let cameras_served = Arc::new(Mutex::new(None));
    let cameras_slot = cameras_served.clone();
    let usb_served = Arc::new(Mutex::new(None));
    let usb_slot = usb_served.clone();
    let ipp_served = Arc::new(Mutex::new(None));
    let ipp_slot = ipp_served.clone();
    // Set from the offer, which comes before the channels open.
    let usb_slots = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let usb_offered = usb_slots.clone();
    let camera_pc = peer_connection.clone();
    let camera_factory = factory.clone();
    // libwebrtc calls back on its own threads, outside the runtime.
    let runtime = tokio::runtime::Handle::current();
    let (pointer_tx, pointer) = mpsc::unbounded_channel();
    let channels = Arc::new(Mutex::new(Vec::new()));
    let clipboard_sender = crate::clipboard::ClipboardSender::default();
    let clipboard_slot = clipboard_sender.channel.clone();
    let clipboard_asker = clipboard_sender.clone();
    let (clipboard_tx, clipboard) = mpsc::unbounded_channel();
    let kept = channels.clone();
    peer_connection.on_data_channel(Some(Box::new(move |channel: DataChannel| {
        kept.lock().unwrap().push(channel.clone());
        match channel.label().as_str() {
            INPUT_CHANNEL => *input_slot.lock().unwrap() = Some(channel),
            CONTROL_CHANNEL => control_slot.attach(channel),
            CAMERA_CHANNEL => match &cameras {
                Some(system) => {
                    *cameras_slot.lock().unwrap() = Some(crate::cameras::Cameras::attach(
                        channel,
                        system.clone(),
                        camera_pc.clone(),
                        camera_factory.clone(),
                        runtime.clone(),
                    ));
                }
                None => debug!("no camera redirected"),
            },
            IPP_CHANNEL => {
                let slots = usb_offered.load(std::sync::atomic::Ordering::Relaxed);
                match &printers {
                    // A printer takes a usb-redir slot too.
                    Some(system) if slots > 0 => {
                        *ipp_slot.lock().unwrap() =
                            Some(crate::ipp::Ipp::attach(channel, system.clone(), &runtime));
                    }
                    Some(_) => info!("printers not redirected: the server offers no slot"),
                    None => debug!("no printer redirected"),
                }
            }
            USB_CHANNEL => {
                let slots = usb_offered.load(std::sync::atomic::Ordering::Relaxed);
                match &usb {
                    // No slot: the devices stay on this machine.
                    Some(system) if slots > 0 => {
                        *usb_slot.lock().unwrap() = Some(crate::usb::Usb::attach(
                            channel,
                            system.clone(),
                            slots,
                            &runtime,
                        ));
                    }
                    Some(_) => info!("USB devices not redirected: the server offers no slot"),
                    None => debug!("no USB device redirected"),
                }
            }
            POINTER_CHANNEL => {
                let pointer_tx = pointer_tx.clone();
                channel.on_message(Some(Box::new(move |buffer: DataBuffer| {
                    match PointerUpdate::decode(buffer.data) {
                        Ok(update) => {
                            let _ = pointer_tx.send(update);
                        }
                        Err(e) => warn!("unreadable pointer update: {e}"),
                    }
                })));
            }
            CLIPBOARD_CHANNEL => {
                let clipboard_tx = clipboard_tx.clone();
                let mut receiver = crate::clipboard::Receiver::new(&clipboard_asker);
                channel.on_message(Some(Box::new(move |buffer: DataBuffer| {
                    receiver.on_message(buffer, &clipboard_tx);
                })));
                *clipboard_slot.lock().unwrap() = Some(channel);
            }
            other => debug!("data channel {other:?} not used"),
        }
    })));

    let microphone = Arc::new(Mutex::new(Mic::default()));
    // The device opens when the guest records and closes when it stops (the server waits a
    // moment before it says so); the track goes on, silent.
    // Only while the user lets it (see `audio::set_microphone`).
    let mut wanted = control.microphone.subscribe();
    let mut allowed = crate::audio::microphone_allowed();
    let mic = microphone.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = wanted.changed() => if changed.is_err() { return },
                changed = allowed.changed() => if changed.is_err() { return },
            }
            let now = *wanted.borrow_and_update() && *allowed.borrow_and_update();
            let mic = mic.clone();
            // Opening the device waits for it: not on the runtime's threads.
            let _ = tokio::task::spawn_blocking(move || microphone_wanted(&mic, now)).await;
        }
    });
    // The user of the session, not a shadow: the guest takes our window's size and input.
    let account = account.unwrap_or_default();
    let hello = Hello {
        codecs,
        shadow: false,
        user: account.user,
        password: account.password,
    };
    let (offer_tx, offer) = tokio::sync::watch::channel(None);
    let signalling = tokio::spawn(run(
        ws,
        peer_connection.clone(),
        hello,
        local_rx,
        factory.clone(),
        microphone.clone(),
        Offered {
            sends_cameras,
            screens: screens.clone(),
            offer: offer_tx,
            usb_slots: usb_slots.clone(),
        },
    ));
    Ok(Session {
        tracks,
        audio,
        pointer,
        input,
        control,
        clipboard,
        clipboard_sender,
        _channels: channels,
        signalling,
        connection,
        offer,
        peer_connection,
        local: closer,
        _factory: factory,
        _microphone: microphone,
        screen_mids: screens,
        cameras: cameras_served,
        usb: usb_served,
        ipp: ipp_served,
    })
}

type WebSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut WebSocket, message: client_message::Message) -> Result<()> {
    let bytes = ClientMessage {
        message: Some(message),
    }
    .encode_to_vec();
    ws.send(WsMessage::Binary(bytes.into())).await?;
    Ok(())
}

/// Finishes the close handshake (RFC 6455 5.5.1, 7.1.1) for at most [`CLOSE_TIME`]: reads on
/// until the server ends the stream. Reading sends the reply to the server's Close, which
/// tungstenite only queues, and dropping the socket after the server's own close does not
/// reset a connection that still has data to read.
async fn finish_close(ws: &mut WebSocket) {
    let _ = tokio::time::timeout(CLOSE_TIME, async {
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
}

/// What the offer is read for: whether the client sends cameras on its receive-only tracks,
/// and where the mids of the guest screens' tracks go.
struct Offered {
    sends_cameras: bool,
    screens: Arc<Mutex<Vec<String>>>,
    /// Where what the offer says of the VM goes.
    offer: tokio::sync::watch::Sender<Option<Offer>>,
    /// The offer's USB slots, for the USB channel when it opens.
    usb_slots: Arc<std::sync::atomic::AtomicU32>,
}

async fn run(
    mut ws: WebSocket,
    pc: PeerConnection,
    hello: Hello,
    mut local: mpsc::UnboundedReceiver<Local>,
    factory: PeerConnectionFactory,
    microphone: Arc<Mutex<Mic>>,
    offered: Offered,
) -> Result<()> {
    let Offered {
        sends_cameras,
        screens,
        offer: offer_tx,
        usb_slots,
    } = offered;
    send(&mut ws, client_message::Message::Hello(hello)).await?;

    // The server identifies a candidate's m-line by index only; libwebrtc also wants its mid,
    // read from the offer.
    let mut mids: Vec<String> = Vec::new();
    // Until the offer, the server may be busy starting the VM, and not read its socket: only
    // the offer's deadline applies. Then any message, a pong at least, pushes it back.
    let mut offered = false;
    let deadline = tokio::time::sleep(OFFER_TIME);
    tokio::pin!(deadline);
    let mut ping =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            incoming = ws.next() => {
                if offered && matches!(incoming, Some(Ok(_))) {
                    deadline.as_mut().reset(tokio::time::Instant::now() + SILENCE_TIME);
                }
                let bytes = match incoming {
                    // Gone without a Close frame: the network failed, not the session.
                    None => return Err(anyhow!("the signalling ended without a Close frame")),
                    Some(Err(e)) => return Err(e.into()),
                    Some(Ok(WsMessage::Binary(bytes))) => bytes,
                    // A clean close: its status says whether the session is over (the VM
                    // stopped, a refusal), the server goes away, or the server failed.
                    Some(Ok(WsMessage::Close(frame))) => {
                        info!("signalling closed by the server: {frame:?}");
                        finish_close(&mut ws).await;
                        return Err(closed_by_server(frame.map(|f| u16::from(f.code))));
                    }
                    Some(Ok(_)) => continue,
                };
                // A message this client does not know comes from a newer server: skip it.
                let Some(message) = ServerMessage::decode(bytes.as_ref())?.message else {
                    continue;
                };
                match message {
                    server_message::Message::Offer(offer) => {
                        let sdp = offer.sdp.clone();
                        debug!("offer:\n{sdp}");
                        // Before the answer, whose local description starts the gathering: the
                        // STUN and TURN servers of the offer, and whether the media must go
                        // through a relay.
                        if !offer.ice_servers.is_empty() || !offer.turn_servers.is_empty() {
                            info!(
                                "ICE servers: {} STUN, {} TURN{}",
                                offer.ice_servers.len(),
                                offer.turn_servers.len(),
                                if offer.relay_only { ", relayed only" } else { "" }
                            );
                        }
                        pc.set_configuration(ice_configuration(&offer))
                            .map_err(|e| anyhow!("ICE servers refused: {e:?}"))?;
                        usb_slots.store(offer.usb_slots, std::sync::atomic::Ordering::Relaxed);
                        offer_tx.send_replace(Some(Offer {
                            vm_name: offer.vm_name.clone(),
                            usb_slots: offer.usb_slots,
                        }));
                        mids = sdp
                            .lines()
                            .filter_map(|l| l.strip_prefix("a=mid:"))
                            .map(|m| m.trim().to_string())
                            .collect();
                        *screens.lock().unwrap() = screen_mids(&sdp);
                        let offer = SessionDescription::parse(&camera_bitrates_if(sends_cameras, &sdp), SdpType::Offer)
                            .map_err(|e| anyhow!("unreadable offer: {e:?}"))?;
                        pc.set_remote_description(offer)
                            .await
                            .map_err(|e| anyhow!("offer refused: {e:?}"))?;
                        if takes_sound(&sdp) {
                            send_microphone(&pc, &factory, &microphone);
                        }
                        // The offer's receive-only video tracks are for the cameras: they send
                        // in the answer, their track set when the guest opens a camera.
                        if sends_cameras {
                            let mids = crate::cameras::camera_mids(&sdp);
                            for t in pc.transceivers() {
                                if t.mid().is_some_and(|m| mids.contains(&m))
                                    && let Err(e) = t.set_direction(RtpTransceiverDirection::SendOnly)
                                {
                                    warn!("camera track not set to send: {e:?}");
                                }
                            }
                        }
                        let answer = pc
                            .create_answer(AnswerOptions::default())
                            .await
                            .map_err(|e| anyhow!("no answer: {e:?}"))?;
                        let answer =
                            SessionDescription::parse(&opus_stereo(&answer.to_string()), SdpType::Answer)
                                .map_err(|e| anyhow!("unreadable answer: {e:?}"))?;
                        pc.set_local_description(answer.clone())
                            .await
                            .map_err(|e| anyhow!("answer refused: {e:?}"))?;
                        let sdp = answer.to_string();
                        debug!("answer:\n{sdp}");
                        let answer = WireSdp {
                            sdp,
                            ..Default::default()
                        };
                        send(&mut ws, client_message::Message::Answer(answer)).await?;
                        offered = true;
                        deadline.as_mut().reset(tokio::time::Instant::now() + SILENCE_TIME);
                    }
                    server_message::Message::Ice(WireIce { candidate, sdp_mline_index }) => {
                        if candidate.is_empty() {
                            continue; // end of the server's candidates
                        }
                        let mid = mids.get(sdp_mline_index as usize).map_or("", String::as_str);
                        match IceCandidate::parse(mid, sdp_mline_index as i32, &candidate) {
                            Ok(c) => {
                                if let Err(e) = pc.add_ice_candidate(c).await {
                                    warn!("server candidate refused: {e:?}");
                                }
                            }
                            Err(e) => warn!("unreadable server candidate {candidate}: {e:?}"),
                        }
                    }
                    server_message::Message::Error(e) => {
                        return Err(match Login::from_error(&e.message) {
                            Some(login) => login.into(),
                            None => Refused(e.message).into(),
                        });
                    }
                    server_message::Message::Ended(e) => {
                        let ending = match e.reason() {
                            ended::Reason::TakenOver => Ending::TakenOver,
                            ended::Reason::Revoked => Ending::Revoked,
                            // A shadow client's alone, which this client is not.
                            ended::Reason::Unspecified | ended::Reason::ConsentStopped => {
                                Ending::Closed
                            }
                            // The sign-in's lifetime is over. TODO: ask the user for the
                            // account again rather than ending.
                            ended::Reason::Expired => {
                                info!("the sign-in expired");
                                Ending::Closed
                            }
                            // Not the session's end: the server comes back, the client connects
                            // again.
                            ended::Reason::ServerStopping => {
                                info!("the server is stopping");
                                return Err(ServerStopping.into());
                            }
                        };
                        info!("the server ended the session: {ending}");
                        return Err(ending.into());
                    }
                    // The answer to a Power, which this client does not send yet, and what a
                    // shadow client alone is told.
                    server_message::Message::PowerDone(_)
                    | server_message::Message::Waiting(_)
                    | server_message::Message::Control(_) => {}
                }
            }
            () = &mut deadline => {
                return Err(if offered {
                    anyhow!("the signalling stayed silent for {SILENCE_TIME:?}")
                } else {
                    anyhow!("no offer from the server within {OFFER_TIME:?}")
                }
                .context(Unreachable));
            }
            _ = ping.tick() => ws.send(WsMessage::Ping(Default::default())).await?,
            Some(event) = local.recv() => {
                let ice = match event {
                    Local::Candidate(c) => WireIce {
                        candidate: c.candidate(),
                        sdp_mline_index: u32::try_from(c.sdp_mline_index()).unwrap_or(0),
                    },
                    Local::EndOfCandidates => WireIce::default(),
                    // A Leave, then 1000: the user leaves, as qdw.proto says it. Without the
                    // Leave the server takes it for a lost connection, and tells the guest its
                    // user left only a minute later.
                    Local::Close => {
                        info!("closing the session");
                        let _ = send(&mut ws, client_message::Message::Leave(Leave {})).await;
                        let frame = CloseFrame {
                            code: CloseCode::Normal,
                            reason: "".into(),
                        };
                        if ws.close(Some(frame)).await.is_ok() {
                            finish_close(&mut ws).await;
                        }
                        return Ok(());
                    }
                };
                send(&mut ws, client_message::Message::Ice(ice)).await?;
            }
        }
    }
}

/// The mids of the offer's send-only video sections, in order: the guest's screens, 0 first.
fn screen_mids(sdp: &str) -> Vec<String> {
    sdp.split("\nm=")
        .skip(1)
        .filter(|section| section.starts_with("video"))
        .filter(|section| section.lines().any(|l| l.trim() == "a=sendonly"))
        .filter_map(|section| {
            section
                .lines()
                .find_map(|l| l.trim().strip_prefix("a=mid:"))
                .map(str::to_string)
        })
        .collect()
}

/// The offer, with bitrates for the cameras' H.264 when the client sends cameras.
fn camera_bitrates_if(sends_cameras: bool, sdp: &str) -> String {
    if sends_cameras {
        crate::cameras::camera_bitrates(sdp)
    } else {
        sdp.to_string()
    }
}

/// Whether the offer `sdp` takes sound from the client: an audio section that receives.
fn takes_sound(sdp: &str) -> bool {
    sdp.split("\nm=").skip(1).any(|section| {
        section.starts_with("audio")
            && section
                .lines()
                .any(|l| matches!(l.trim(), "a=sendrecv" | "a=recvonly"))
    })
}

/// The microphone: its track, sent from the first offer, and the device's capture while the
/// guest records.
#[derive(Default)]
struct Mic {
    track: Option<crate::audio::MicrophoneTrack>,
    capture: Option<crate::audio::Microphone>,
    /// Whether the guest records, as the server last said.
    wanted: bool,
}

/// Sends the microphone's track on the offer's audio section, once. Added after the offer and
/// before the answer, the track goes on the transceiver the offer made, which then sends and
/// receives. The device opens only when the guest records.
fn send_microphone(pc: &PeerConnection, factory: &PeerConnectionFactory, microphone: &Mutex<Mic>) {
    let mut mic = microphone.lock().unwrap();
    if mic.track.is_some() {
        return;
    }
    let (track, source) = crate::audio::microphone_track(factory);
    match pc.add_track(MediaStreamTrack::Audio(track), &["qdwc"]) {
        Ok(_) => {
            info!("microphone track sent to the guest, the device opens when the guest records");
            mic.track = Some(source);
            if mic.wanted {
                open_microphone(&mut mic);
            }
        }
        Err(e) => warn!("microphone not sent: {e:?}"),
    }
}

/// The guest started (`wanted`) or stopped recording: open or close the device. Blocks while
/// the device opens; within the Tokio runtime.
fn microphone_wanted(microphone: &Mutex<Mic>, wanted: bool) {
    let mut mic = microphone.lock().unwrap();
    mic.wanted = wanted;
    if wanted {
        open_microphone(&mut mic);
    } else if mic.capture.take().is_some() {
        info!("microphone closed: the guest stopped recording");
    }
}

fn open_microphone(mic: &mut Mic) {
    if mic.capture.is_some() {
        return;
    }
    let Some(track) = &mic.track else {
        return;
    };
    match track.start() {
        Ok(capture) => {
            info!("microphone open: the guest records");
            mic.capture = Some(capture);
        }
        Err(e) => warn!("no microphone: {e:#}"),
    }
}

/// `sdp` with stereo asked of every Opus payload: libwebrtc decodes Opus in mono unless its own
/// description says `stereo=1`, whatever the sender sends.
fn opus_stereo(sdp: &str) -> String {
    let opus: Vec<&str> = sdp
        .lines()
        .filter_map(|l| l.strip_prefix("a=rtpmap:"))
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, codec)| codec.to_ascii_lowercase().starts_with("opus/"))
        .map(|(pt, _)| pt)
        .collect();
    let mut out = String::with_capacity(sdp.len() + 32);
    for line in sdp.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let fmtp = body
            .strip_prefix("a=fmtp:")
            .and_then(|l| l.split_once(' '))
            .filter(|(pt, params)| opus.contains(pt) && !params.contains("stereo=1"));
        match fmtp {
            Some(_) => {
                out.push_str(body);
                out.push_str(";stereo=1;sprop-stereo=1");
                out.push_str(&line[body.len()..]);
            }
            None => out.push_str(line),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offer_s_servers_configure_ice() {
        let offer = WireSdp {
            ice_servers: vec!["stun:stun.example:3478".into()],
            turn_servers: vec![qdw_protocol::v1::TurnServer {
                urls: vec!["turns:relay.example:443?transport=tcp".into()],
                username: "1700000000:u".into(),
                credential: "secret".into(),
            }],
            relay_only: true,
            ..Default::default()
        };
        let config = ice_configuration(&offer);
        assert_eq!(config.ice_servers.len(), 2);
        assert_eq!(config.ice_servers[0].urls, ["stun:stun.example:3478"]);
        assert!(config.ice_servers[0].username.is_empty());
        assert_eq!(
            config.ice_servers[1].urls,
            ["turns:relay.example:443?transport=tcp"]
        );
        assert_eq!(config.ice_servers[1].username, "1700000000:u");
        assert_eq!(config.ice_servers[1].password, "secret");
        assert_eq!(config.ice_transport_type, IceTransportsType::Relay);
    }

    #[test]
    fn an_offer_without_servers_keeps_the_default() {
        let config = ice_configuration(&WireSdp::default());
        assert!(config.ice_servers.is_empty());
        assert_eq!(config.ice_transport_type, IceTransportsType::All);
    }

    #[test]
    fn the_server_s_login_errors_are_told_apart() {
        assert_eq!(
            Login::from_error("an account is required"),
            Some(Login::Required)
        );
        assert_eq!(
            Login::from_error("wrong user or password"),
            Some(Login::Wrong)
        );
        assert_eq!(Login::from_error("this client does not decode AV1"), None);
        let account = Account {
            user: "alice".into(),
            password: "secret".into(),
        };
        assert!(!format!("{account:?}").contains("secret"));
    }

    #[test]
    fn the_account_goes_only_encrypted_or_to_this_machine() {
        assert!(protects_account("wss://srv.example:8090/vm/x/signal"));
        assert!(protects_account("wss://[2a01:e0a::1]:8090/ws"));
        assert!(protects_account("ws://127.0.0.1:8091/ws"));
        assert!(protects_account("ws://[::1]:8091/ws"));
        assert!(protects_account("ws://LocalHost:8091/ws"));
        assert!(!protects_account("ws://srv.example:8090/vm/x/signal"));
        assert!(!protects_account("ws://192.168.1.10:8090/ws"));
        assert!(!protects_account("ws://[2a01:e0a::1]:8090/ws"));
        assert!(!protects_account("ws://localhost.example.com/ws"));
        assert!(!protects_account("not a url"));
    }

    #[test]
    fn the_close_status_says_how_the_session_ended() {
        assert_eq!(
            closed_by_server(None).downcast_ref::<Ending>(),
            Some(&Ending::Closed)
        );
        assert_eq!(
            closed_by_server(Some(1000)).downcast_ref::<Ending>(),
            Some(&Ending::Closed)
        );
        assert!(closed_by_server(Some(1001)).is::<ServerStopping>());
        assert_eq!(
            closed_by_server(Some(1011))
                .downcast_ref::<ServerFailed>()
                .map(|f| f.0),
            Some(1011)
        );
        assert!(closed_by_server(Some(4000)).is::<ServerFailed>());
    }

    #[test]
    fn the_screens_are_the_send_only_video_tracks_in_order() {
        let sdp = "v=0\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:video0\r\na=sendonly\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 98\r\na=mid:video1\r\na=sendonly\r\n\
                   m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:audio2\r\na=sendrecv\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 104\r\na=mid:video3\r\na=recvonly\r\n";
        assert_eq!(screen_mids(sdp), ["video0", "video1"]);
    }

    #[test]
    fn sound_is_sent_only_when_the_offer_receives_it() {
        let offer = |direction: &str| {
            format!(
                "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=sendonly\r\n\
                 m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na={direction}\r\n"
            )
        };
        assert!(!takes_sound(&offer("sendonly")));
        assert!(takes_sound(&offer("sendrecv")));
        assert!(takes_sound(&offer("recvonly")));
        assert!(!takes_sound(
            "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=recvonly\r\n"
        ));
    }

    #[test]
    fn opus_is_asked_in_stereo() {
        let sdp = "v=0\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\n\
                   a=rtpmap:96 VP9/90000\r\na=fmtp:96 profile-id=0\r\n";
        let out = opus_stereo(sdp);
        assert!(out.contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n"));
        assert!(out.contains("a=fmtp:96 profile-id=0\r\n"));
        assert_eq!(opus_stereo(&out), out);
    }
}
