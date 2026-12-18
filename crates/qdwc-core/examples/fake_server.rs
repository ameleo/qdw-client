// SPDX-License-Identifier: GPL-3.0-only

//! A stand-in for qemu-dbus-webrtc, to develop the client without a VM: it speaks `qdw.v1` on a
//! WebSocket like the real server (Hello, offer, answer, trickled candidates) and sends a moving
//! test pattern encoded by libwebrtc, at 30 frames per second. Like the real server it opens the
//! `input`, `pointer` and `clipboard` data channels: it logs every input event it receives,
//! sends a test pointer shape (a red arrow), and plays a guest that copied files: a folder
//! `demo` with `hello.txt` and a 10 MiB `big.bin` whose byte at offset n is n % 251, plus an
//! unsafe `../evil.txt` the client must refuse.
//!
//! A printer announced with a scanner is asked, through the client, for its eSCL capabilities
//! and status, and for a path out of its root, which the client must refuse; with `scan` last
//! on the command line, it also scans a page (grey, 75 dpi), saved as `scan-<printer>.<ext>`.
//!
//! `cargo run --example fake_server -- [listen address] [codec] [WIDTHxHEIGHT] [scan]`, for
//! example `-- 127.0.0.1:8091 video/AV1 1920x1080`, then connect a client to
//! `ws://127.0.0.1:8091/ws`.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::{SinkExt, StreamExt};
use libwebrtc::peer_connection::TrackEvent;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::video_source::native::NativeVideoSource;
use log::{info, warn};
use qdw_protocol::Message as _;
use qdw_protocol::fragment::{self, Reassembler};
use qdw_protocol::v1::{
    BandwidthEstimate, CameraMessage, CameraStart, CameraStop, ClientMessage, ClipboardData,
    ClipboardFile, ClipboardFileData, ClipboardFileList, ClipboardGrab, ClipboardMessage,
    ControlMessage, Error as WireError, IceCandidate as WireIce, Input, IppFetch, IppHttpRequest,
    IppMessage, IppPrinterAdded, IppRequest, IppRequestData, IppRequestEnd, IppResponseAck,
    PointerMode, PointerPosition, PointerShape, PointerUpdate, ServerMessage,
    SessionDescription as WireSdp, camera_message, client_message, clipboard_message,
    control_message, ipp_message, pointer_update, server_message,
};
use qdw_protocol::{
    CAMERA_CHANNEL, CLIPBOARD_CHANNEL, CONTROL_CHANNEL, FILE_LIST_MIME, INPUT_CHANNEL, IPP_CHANNEL,
    MAX_CHUNK, POINTER_CHANNEL,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Whether a page is scanned on each printer's scanner.
static SCAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// A grey page at 75 dpi, the whole glass (A4), as JPEG: what a guest's scan asks.
const SCAN_SETTINGS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.63</pwg:Version>
  <pwg:ScanRegions>
    <pwg:ScanRegion>
      <pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits>
      <pwg:XOffset>0</pwg:XOffset>
      <pwg:YOffset>0</pwg:YOffset>
      <pwg:Width>2480</pwg:Width>
      <pwg:Height>3508</pwg:Height>
    </pwg:ScanRegion>
  </pwg:ScanRegions>
  <pwg:InputSource>Platen</pwg:InputSource>
  <scan:ColorMode>Grayscale8</scan:ColorMode>
  <scan:XResolution>75</scan:XResolution>
  <scan:YResolution>75</scan:YResolution>
  <pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
</scan:ScanSettings>"#;

/// A scan exchange of the fake server: what it asked, and what came back.
#[derive(Default)]
struct ScanExchange {
    printer: u32,
    what: &'static str,
    status: u32,
    content_type: String,
    body: Vec<u8>,
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut args = std::env::args().skip(1);
    let listen = args.next().unwrap_or_else(|| "127.0.0.1:8091".into());
    // A codec, and optionally a format parameter the codec must have: "video/VP9;profile-id=1"
    // sends VP9 in 4:4:4.
    let codec: &'static str = args.next().unwrap_or_else(|| "video/AV1".into()).leak();
    let (width, height) = args
        .next()
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((1280u32, 720u32));
    let _ = SCAN.set(args.next().as_deref() == Some("scan"));

    let listener = TcpListener::bind(&listen).await?;
    info!("serving {codec} {width}x{height} on ws://{listen}/ws");
    loop {
        let (tcp, peer) = listener.accept().await?;
        tokio::spawn(async move {
            info!("{peer}: connected");
            match viewer(tcp, codec, width, height).await {
                Ok(()) => info!("{peer}: left"),
                Err(e) => warn!("{peer}: {e:#}"),
            }
        });
    }
}

async fn send(ws: &mut WebSocketStream<TcpStream>, message: server_message::Message) -> Result<()> {
    let bytes = ServerMessage {
        message: Some(message),
    }
    .encode_to_vec();
    ws.send(WsMessage::Binary(bytes.into())).await?;
    Ok(())
}

/// A test pattern: a colour gradient (chroma that 4:2:0 visibly blurs at its edges), a bar
/// sweeping across to show motion, and a grid of one-pixel lines like text strokes.
fn pattern(n: u32, width: u32, height: u32) -> I420Buffer {
    let mut b = I420Buffer::new(width, height);
    let (sy, su, sv) = b.strides();
    let (y, u, v) = b.data_mut();
    let bar = (n * 8) % width;
    for row in 0..height {
        for col in 0..width {
            let luma = if col.abs_diff(bar) < 24 {
                235
            } else if col % 64 == 0 || row % 64 == 0 {
                200
            } else {
                40 + (row * 120 / height) as u8 as u32
            };
            y[(row * sy + col) as usize] = luma as u8;
        }
    }
    for row in 0..height / 2 {
        for col in 0..width / 2 {
            u[(row * su + col) as usize] = (col * 255 / (width / 2)) as u8;
            v[(row * sv + col) as usize] = (row * 255 / (height / 2)) as u8;
        }
    }
    b
}

/// The pattern in 4:4:4: each chroma sample of the 4:2:0 one repeated over its four pixels.
fn pattern_444(n: u32, width: u32, height: u32) -> I444Buffer {
    let small = pattern(n, width, height);
    let (sy, su, sv) = small.strides();
    let (y, u, v) = small.data();
    let mut b = I444Buffer::new(width, height);
    let (by, bu, bv) = b.strides();
    let (oy, ou, ov) = b.data_mut();
    for row in 0..height {
        for col in 0..width {
            oy[(row * by + col) as usize] = y[(row * sy + col) as usize];
            let (r, c) = ((row / 2).min(height / 2 - 1), (col / 2).min(width / 2 - 1));
            ou[(row * bu + col) as usize] = u[(r * su + c) as usize];
            ov[(row * bv + col) as usize] = v[(r * sv + c) as usize];
        }
    }
    b
}

async fn viewer(tcp: TcpStream, codec: &'static str, width: u32, height: u32) -> Result<()> {
    let (codec, parameter) = codec.split_once(';').unwrap_or((codec, ""));
    let chroma_444 = parameter == "profile-id=1";
    let mut ws = tokio_tungstenite::accept_async(tcp).await?;

    let first = ws.next().await.context("no hello")??;
    let Some(client_message::Message::Hello(hello)) =
        ClientMessage::decode(first.into_data().as_ref())?.message
    else {
        bail!("the first message is not a hello");
    };
    // QDWC_FAKE_ACCOUNT=user:password asks for them, as the real server does.
    if let Ok(account) = std::env::var("QDWC_FAKE_ACCOUNT") {
        let (user, password) = account.split_once(':').unwrap_or((&account, ""));
        let refusal = if hello.user.is_empty() {
            Some("an account is required")
        } else if hello.user != user || hello.password != password {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            Some("wrong user or password")
        } else {
            None
        };
        if let Some(message) = refusal {
            info!("{message} (user {:?})", hello.user);
            send(
                &mut ws,
                server_message::Message::Error(WireError {
                    message: message.to_string(),
                }),
            )
            .await?;
            let _ = ws.close(None).await;
            return Ok(());
        }
        info!("logged in as {user}");
    }
    info!("client decodes {:?}", hello.codecs);
    // Each codec comes with its format parameters, if any: the media type is what counts here.
    if !hello.codecs.iter().any(|c| {
        c.split(';')
            .next()
            .is_some_and(|m| m.eq_ignore_ascii_case(codec))
    }) {
        let message = format!("this client does not decode {codec} in WebRTC");
        send(
            &mut ws,
            server_message::Message::Error(WireError {
                message: message.clone(),
            }),
        )
        .await?;
        bail!(message);
    }

    let factory = PeerConnectionFactory::default();
    let pc = factory
        .create_peer_connection(RtcConfiguration::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    let (ice_tx, mut ice_rx) = mpsc::unbounded_channel();
    pc.on_ice_candidate(Some(Box::new(move |c| {
        let _ = ice_tx.send(c);
    })));

    let source = NativeVideoSource::new(VideoResolution { width, height }, true);
    let track = factory.create_video_track("console", source.clone());
    let transceiver = pc
        .add_transceiver(
            MediaStreamTrack::Video(track),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec!["console".into()],
                send_encodings: vec![],
            },
        )
        .map_err(|e| anyhow!("{e:?}"))?;
    let only: Vec<_> = factory
        .get_rtp_sender_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| c.mime_type.eq_ignore_ascii_case(codec))
        .filter(|c| {
            parameter.is_empty()
                || c.sdp_fmtp_line
                    .as_deref()
                    .is_some_and(|f| f.split(';').any(|p| p.trim() == parameter))
        })
        .collect();
    if only.is_empty() {
        bail!("libwebrtc cannot encode {codec}");
    }
    transceiver
        .set_codec_preferences(only.clone())
        .map_err(|e| anyhow!("{e:?}"))?;
    // Further guest screens, as the real server offers them: right after the first, before
    // the sound. QDWC_FAKE_SCREENS=2 for two.
    let screens: u32 = std::env::var("QDWC_FAKE_SCREENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let mut others = Vec::new();
    for i in 1..screens {
        let source = NativeVideoSource::new(VideoResolution { width, height }, true);
        let track = factory.create_video_track(&format!("screen-{i}"), source.clone());
        pc.add_transceiver(
            MediaStreamTrack::Video(track),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec!["console".into()],
                send_encodings: vec![],
            },
        )
        .map_err(|e| anyhow!("{e:?}"))?
        .set_codec_preferences(only.clone())
        .map_err(|e| anyhow!("{e:?}"))?;
        others.push(source);
    }

    // QDWC_FAKE_RELATIVE=1: a guest without tablet nor agent, which takes the pointer by
    // relative moves. The fake guest moves its pointer by them, within its first screen, and
    // says where it is, as the real server does.
    let relative = std::env::var("QDWC_FAKE_RELATIVE").is_ok_and(|v| v == "1");
    let guest_pointer = std::sync::Arc::new(std::sync::Mutex::new((
        (width / 2) as i64,
        (height / 2) as i64,
    )));
    let pointer_slot: std::sync::Arc<std::sync::Mutex<Option<DataChannel>>> = Default::default();

    // The data channels, as the real server opens them: reliable and ordered.
    let input = pc
        .create_data_channel(INPUT_CHANNEL, DataChannelInit::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    let (moving, moved_to) = (guest_pointer.clone(), pointer_slot.clone());
    input.on_message(Some(Box::new(
        move |buffer: DataBuffer| match Input::decode(buffer.data) {
            Ok(input) => {
                for e in input.events {
                    info!("input: {:?}", e.event);
                    if let Some(qdw_protocol::v1::input_event::Event::PointerMotion(m)) = e.event
                        && relative
                    {
                        let at = {
                            let mut p = moving.lock().unwrap();
                            p.0 = (p.0 + i64::from(m.dx)).clamp(0, i64::from(width) - 1);
                            p.1 = (p.1 + i64::from(m.dy)).clamp(0, i64::from(height) - 1);
                            *p
                        };
                        if let Some(pointer) = moved_to.lock().unwrap().as_ref() {
                            let _ = pointer.send(&position(at), true);
                        }
                    }
                }
            }
            Err(e) => warn!("unreadable input: {e}"),
        },
    )));
    // What the client wants of its session: logged.
    let control = pc
        .create_data_channel(CONTROL_CHANNEL, DataChannelInit::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    // The server's estimate of the bandwidth, as its congestion control would send it.
    let estimating = control.clone();
    control.on_state_change(Some(Box::new(move |state| {
        if state == DataChannelState::Open {
            let estimate = ControlMessage {
                message: Some(control_message::Message::BandwidthEstimate(
                    BandwidthEstimate { kbps: 12_345 },
                )),
            };
            let _ = estimating.send(&estimate.encode_to_vec(), true);
            if relative {
                let mode = ControlMessage {
                    message: Some(control_message::Message::PointerMode(PointerMode {
                        relative: true,
                    })),
                };
                let _ = estimating.send(&mode.encode_to_vec(), true);
                info!("pointer said relative");
            }
        }
    })));
    control.on_message(Some(Box::new(
        |buffer: DataBuffer| match ControlMessage::decode(buffer.data) {
            Ok(m) => info!("control: {:?}", m.message),
            Err(e) => warn!("unreadable control message: {e}"),
        },
    )));
    let clipboard = pc
        .create_data_channel(CLIPBOARD_CHANNEL, DataChannelInit::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    let reply = clipboard.clone();
    clipboard.on_message(Some(Box::new(move |buffer: DataBuffer| {
        for answer in guest_clipboard(buffer.data) {
            let _ = reply.send(&answer, true);
        }
    })));
    let announcer = clipboard.clone();
    clipboard.on_state_change(Some(Box::new(move |state| {
        if state == DataChannelState::Open {
            let grab = ClipboardMessage {
                message: Some(clipboard_message::Message::Grab(ClipboardGrab {
                    mimes: vec![FILE_LIST_MIME.into()],
                })),
            };
            let _ = announcer.send(&grab.encode_to_vec(), true);
            info!("guest files announced");
        }
    })));
    let pointer = pc
        .create_data_channel(POINTER_CHANNEL, DataChannelInit::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    let shape = PointerUpdate {
        update: Some(pointer_update::Update::Shape(arrow())),
        screen: 0,
    }
    .encode_to_vec();
    let sender = pointer.clone();
    *pointer_slot.lock().unwrap() = Some(pointer.clone());
    let placed = guest_pointer.clone();
    pointer.on_state_change(Some(Box::new(move |state| {
        if state == DataChannelState::Open {
            match sender.send(&shape, true) {
                Ok(()) => info!("pointer shape sent"),
                Err(e) => warn!("pointer shape not sent: {e:?}"),
            }
            if relative {
                let at = *placed.lock().unwrap();
                let _ = sender.send(&position(at), true);
            }
        }
    })));

    // The client's microphone: received, its level logged once a second.
    pc.add_transceiver_for_media(
        MediaType::Audio,
        RtpTransceiverInit {
            direction: RtpTransceiverDirection::RecvOnly,
            stream_ids: vec![],
            send_encodings: vec![],
        },
    )
    .map_err(|e| anyhow!("{e:?}"))?;
    // A camera track, as the server keeps them: receive-only, H.264. Its mid is known once the
    // offer is made.
    let camera_track = pc
        .add_transceiver_for_media(
            MediaType::Video,
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::RecvOnly,
                stream_ids: vec![],
                send_encodings: vec![],
            },
        )
        .map_err(|e| anyhow!("{e:?}"))?;
    let h264: Vec<_> = factory
        .get_rtp_receiver_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| c.mime_type.eq_ignore_ascii_case("video/H264"))
        .collect();
    if let Err(e) = camera_track.set_codec_preferences(h264) {
        warn!("camera track without H.264: {e:?}");
    }
    let camera_mid = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    // The client's camera: announced, then asked for in its second format, its frames counted.
    let camera = pc
        .create_data_channel(CAMERA_CHANNEL, DataChannelInit::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    let camera_reply = camera.clone();
    let asked_mid = camera_mid.clone();
    camera.on_message(Some(Box::new(
        move |buffer: DataBuffer| match CameraMessage::decode(buffer.data) {
            Ok(CameraMessage {
                message: Some(camera_message::Message::Announce(a)),
            }) => {
                info!(
                    "client camera {:?} ({}): {} formats, {} controls, the first {:?}",
                    a.name,
                    a.id,
                    a.formats.len(),
                    a.controls.len(),
                    a.formats.first()
                );
                // QDWC_FAKE_CAMERA_FORMAT picks the format (an index), the fifth otherwise.
                let format = std::env::var("QDWC_FAKE_CAMERA_FORMAT")
                    .ok()
                    .and_then(|f| f.parse().ok())
                    .unwrap_or(if a.formats.len() > 4 { 4 } else { 0 });
                let start = CameraMessage {
                    message: Some(camera_message::Message::Start(CameraStart {
                        id: a.id,
                        format,
                        mid: asked_mid.lock().unwrap().clone(),
                    })),
                };
                info!(
                    "camera {} asked in format {format}: {:?}",
                    a.id,
                    a.formats.get(format as usize)
                );
                let _ = camera_reply.send(&start.encode_to_vec(), true);
                // Closed again after a while, as when the guest's application lets it go.
                let stopping = camera_reply.clone();
                let id = a.id;
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(6));
                    let stop = CameraMessage {
                        message: Some(camera_message::Message::Stop(CameraStop { id })),
                    };
                    let _ = stopping.send(&stop.encode_to_vec(), true);
                    info!("camera {id} stopped");
                });
            }
            Ok(other) => info!("camera message: {:?}", other.message),
            Err(e) => warn!("unreadable camera message: {e}"),
        },
    )));
    // The client's printers: each announced one is plugged, then asked for its attributes, once
    // without a document and once with one (zeros the printer ignores), as the guest would.
    let ipp = pc
        .create_data_channel(IPP_CHANNEL, DataChannelInit::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    let ipp_reply = ipp.clone();
    let reassembler = std::sync::Mutex::new(Reassembler::<IppMessage>::default());
    let scans = std::sync::Mutex::new(std::collections::HashMap::<u32, ScanExchange>::new());
    let ask_scanner =
        move |channel: &DataChannel,
              scans: &std::sync::Mutex<std::collections::HashMap<u32, ScanExchange>>,
              (exchange, printer, what): (u32, u32, &'static str),
              (method, path): (&str, &str),
              body: Option<&str>| {
            info!("scan exchange {exchange}: {method} {path}");
            scans.lock().unwrap().insert(
                exchange,
                ScanExchange {
                    printer,
                    what,
                    ..Default::default()
                },
            );
            let mut parts = vec![ipp_message::Message::HttpRequest(IppHttpRequest {
                exchange,
                printer_id: printer,
                method: method.into(),
                path: path.into(),
                query: String::new(),
                content_type: if body.is_some() {
                    "text/xml".into()
                } else {
                    String::new()
                },
                body: body.is_some(),
            })];
            if let Some(body) = body {
                parts.push(ipp_message::Message::RequestData(IppRequestData {
                    exchange,
                    data: body.as_bytes().to_vec(),
                }));
                parts.push(ipp_message::Message::RequestEnd(IppRequestEnd { exchange }));
            }
            for message in parts {
                for part in fragment::encode(&IppMessage {
                    message: Some(message),
                }) {
                    let _ = channel.send(&part, true);
                }
            }
        };
    let send_ipp = move |channel: &DataChannel, message: ipp_message::Message| {
        for part in fragment::encode(&IppMessage {
            message: Some(message),
        }) {
            let _ = channel.send(&part, true);
        }
    };
    ipp.on_message(Some(Box::new(move |buffer: DataBuffer| {
        let message = match reassembler.lock().unwrap().push(buffer.data) {
            Ok(Some(message)) => message,
            Ok(None) => return,
            Err(e) => {
                warn!("unreadable IPP message: {e}");
                return;
            }
        };
        match message.message {
            Some(ipp_message::Message::Announce(a)) => {
                info!(
                    "client printer {:?} ({}): {} {:?} {}",
                    a.name, a.id, a.uri, a.device_id, a.uuid
                );
                send_ipp(
                    &ipp_reply,
                    ipp_message::Message::Added(IppPrinterAdded {
                        id: a.id,
                        error: String::new(),
                    }),
                );
                let operation = qdwc_core::ipp::codec::get_printer_attributes(
                    &a.uri,
                    1,
                    &["printer-description", "printer-icons"],
                );
                send_ipp(
                    &ipp_reply,
                    ipp_message::Message::Request(IppRequest {
                        exchange: a.id * 10,
                        printer_id: a.id,
                        operation: operation.clone(),
                        document: false,
                    }),
                );
                let exchange = a.id * 10 + 1;
                send_ipp(
                    &ipp_reply,
                    ipp_message::Message::Request(IppRequest {
                        exchange,
                        printer_id: a.id,
                        operation,
                        document: true,
                    }),
                );
                for _ in 0..3 {
                    send_ipp(
                        &ipp_reply,
                        ipp_message::Message::RequestData(IppRequestData {
                            exchange,
                            data: vec![0; 16 * 1024],
                        }),
                    );
                }
                send_ipp(
                    &ipp_reply,
                    ipp_message::Message::RequestEnd(IppRequestEnd { exchange }),
                );
                if !a.escl.is_empty() {
                    info!("client printer {} scans at {}", a.id, a.escl);
                    let base = a.id * 1000;
                    for (n, what, path) in [
                        (1, "capabilities", "/ScannerCapabilities"),
                        (2, "status", "/ScannerStatus"),
                        (3, "out of the root (refused)", "/../index.html"),
                    ] {
                        ask_scanner(
                            &ipp_reply,
                            &scans,
                            (base + n, a.id, what),
                            ("GET", path),
                            None,
                        );
                    }
                    if SCAN.get() == Some(&true) {
                        ask_scanner(
                            &ipp_reply,
                            &scans,
                            (base + 4, a.id, "scan job"),
                            ("POST", "/ScanJobs"),
                            Some(SCAN_SETTINGS),
                        );
                    }
                }
            }
            Some(ipp_message::Message::ResponseHead(h)) => {
                let mut guard = scans.lock().unwrap();
                let Some(scan) = guard.get_mut(&h.exchange) else {
                    return;
                };
                info!(
                    "scan exchange {} ({}): HTTP {}, {:?}, {:?} bytes, Location {:?}",
                    h.exchange, scan.what, h.http_status, h.content_type, h.length, h.location
                );
                scan.status = h.http_status;
                scan.content_type = h.content_type.clone();
                // The job is made: its pages, at the job's place under the root.
                if scan.what == "scan job" && h.http_status == 201 {
                    let job = h
                        .location
                        .split_once("/eSCL")
                        .map(|(_, path)| path.trim_end_matches('/').to_owned())
                        .unwrap_or_default();
                    let printer = scan.printer;
                    drop(guard);
                    let path = format!("{job}/NextDocument");
                    ask_scanner(
                        &ipp_reply,
                        &scans,
                        (printer * 1000 + 5, printer, "page"),
                        ("GET", &path),
                        None,
                    );
                }
            }
            Some(ipp_message::Message::ResponseData(d)) => {
                if let Some(scan) = scans.lock().unwrap().get_mut(&d.exchange) {
                    scan.body.extend_from_slice(&d.data);
                }
                // The guest read it.
                send_ipp(
                    &ipp_reply,
                    ipp_message::Message::ResponseAck(IppResponseAck {
                        exchange: d.exchange,
                        bytes: d.data.len() as u32,
                    }),
                );
            }
            Some(ipp_message::Message::ResponseEnd(e)) => {
                let Some(scan) = scans.lock().unwrap().remove(&e.exchange) else {
                    return;
                };
                let text = String::from_utf8_lossy(&scan.body);
                let shown: String = text.chars().take(160).collect();
                info!(
                    "scan exchange {} ({}): {} bytes of {:?}: {}",
                    e.exchange,
                    scan.what,
                    scan.body.len(),
                    scan.content_type,
                    if scan.content_type.contains("xml") {
                        shown.replace('\n', " ")
                    } else {
                        String::new()
                    }
                );
                if scan.what == "page" && scan.status == 200 {
                    let ext = if scan.content_type.contains("jpeg") {
                        "jpg"
                    } else if scan.content_type.contains("pdf") {
                        "pdf"
                    } else {
                        "bin"
                    };
                    let file = format!("scan-{}.{ext}", scan.printer);
                    match std::fs::write(&file, &scan.body) {
                        Ok(()) => info!("page saved as {file}"),
                        Err(e) => warn!("page not saved: {e}"),
                    }
                }
            }
            Some(ipp_message::Message::Abort(a)) => {
                let what = scans
                    .lock()
                    .unwrap()
                    .remove(&a.exchange)
                    .map(|s| s.what)
                    .unwrap_or("?");
                info!(
                    "scan exchange {} ({what}): aborted by the client",
                    a.exchange
                );
            }
            Some(ipp_message::Message::Response(r)) => {
                let parsed = qdwc_core::ipp::codec::parse(&r.body);
                info!(
                    "IPP exchange {}: HTTP {}, {} bytes of {:?}, IPP status {:04x?}, error {:?}",
                    r.exchange,
                    r.http_status,
                    r.body.len(),
                    r.content_type,
                    parsed.as_ref().map(|p| p.status),
                    r.error
                );
                // Then the printer's icon, as the guest asks for it, and two files the client
                // must refuse: one elsewhere, one on the printer that it did not name.
                if r.exchange % 10 == 0
                    && let Some(icon) = parsed.and_then(|p| p.text("printer-icons"))
                {
                    let unnamed = reqwest::Url::parse(&icon)
                        .and_then(|u| u.join("/"))
                        .map(String::from)
                        .unwrap_or_default();
                    for (exchange, uri) in [
                        (r.exchange + 2, icon),
                        (r.exchange + 3, "http://192.0.2.1/elsewhere".to_owned()),
                        (r.exchange + 4, unnamed),
                    ] {
                        info!("IPP exchange {exchange}: fetch {uri}");
                        send_ipp(
                            &ipp_reply,
                            ipp_message::Message::Fetch(IppFetch {
                                exchange,
                                printer_id: r.exchange / 10,
                                uri,
                            }),
                        );
                    }
                }
            }
            Some(ipp_message::Message::Ack(a)) => {
                info!("IPP exchange {}: {} bytes taken", a.exchange, a.bytes);
            }
            other => info!("IPP message: {other:?}"),
        }
    })));
    let microphone = std::sync::Arc::new(std::sync::Mutex::new(None));
    let level = microphone.clone();
    // libwebrtc calls back on its own threads, outside the runtime.
    let runtime = tokio::runtime::Handle::current();
    let counting = runtime.clone();
    let camera_frames = std::sync::Arc::new(std::sync::Mutex::new(None));
    let frames = camera_frames.clone();
    pc.on_track(Some(Box::new(move |event: TrackEvent| match event.track {
        MediaStreamTrack::Audio(track) => {
            info!("client microphone received");
            *level.lock().unwrap() = Some(runtime.spawn(log_level(track)));
        }
        MediaStreamTrack::Video(track) => {
            info!("client camera track received");
            *frames.lock().unwrap() = Some(counting.spawn(count_frames(track)));
        }
    })));

    // Unset, not false: false turns the receive-only transceivers (microphone, camera)
    // inactive.
    let offer = pc
        .create_offer(OfferOptions {
            offer_to_receive_audio: None,
            offer_to_receive_video: None,
            ..OfferOptions::default()
        })
        .await
        .map_err(|e| anyhow!("{e:?}"))?;
    pc.set_local_description(offer.clone())
        .await
        .map_err(|e| anyhow!("{e:?}"))?;
    *camera_mid.lock().unwrap() = camera_track.mid().unwrap_or_default();
    send(
        &mut ws,
        server_message::Message::Offer(WireSdp {
            sdp: offer.to_string(),
            vm_name: "fake".into(),
            // For the client's printers.
            usb_slots: 2,
            ..Default::default()
        }),
    )
    .await?;

    let capture = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        let mut n = 0u32;
        loop {
            tick.tick().await;
            n = n.wrapping_add(1);
            // The other screens' bars sweep faster, to tell them apart.
            for (i, other) in others.iter().enumerate() {
                other.capture_frame(&VideoFrame {
                    rotation: VideoRotation::VideoRotation0,
                    timestamp_us: 0,
                    frame_metadata: None,
                    buffer: pattern(n.wrapping_mul(i as u32 + 2), width, height),
                });
            }
            if chroma_444 {
                source.capture_frame(&VideoFrame {
                    rotation: VideoRotation::VideoRotation0,
                    timestamp_us: 0,
                    frame_metadata: None,
                    buffer: pattern_444(n, width, height),
                });
            } else {
                source.capture_frame(&VideoFrame {
                    rotation: VideoRotation::VideoRotation0,
                    timestamp_us: 0,
                    frame_metadata: None,
                    buffer: pattern(n, width, height),
                });
            }
        }
    });

    // QDWC_FAKE_END=<seconds> ends the session as the server does: a clean close.
    let end_after = std::env::var("QDWC_FAKE_END")
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    let end = async move {
        match end_after {
            Some(secs) => tokio::time::sleep(std::time::Duration::from_secs(secs)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(end);
    let result = async {
        loop {
            tokio::select! {
                () = &mut end => {
                    ws.close(None).await?;
                    return Ok(());
                }
                incoming = ws.next() => {
                    let Some(message) = incoming else { return Ok(()) };
                    let WsMessage::Binary(bytes) = message? else { continue };
                    match ClientMessage::decode(bytes.as_ref())?.message {
                        Some(client_message::Message::Answer(WireSdp { sdp, .. })) => {
                            let answer = SessionDescription::parse(&sdp, SdpType::Answer)
                                .map_err(|e| anyhow!("{e:?}"))?;
                            pc.set_remote_description(answer).await.map_err(|e| anyhow!("{e:?}"))?;
                        }
                        Some(client_message::Message::Ice(ice)) if !ice.candidate.is_empty() => {
                            match IceCandidate::parse("", ice.sdp_mline_index as i32, &ice.candidate) {
                                Ok(c) => {
                                    if let Err(e) = pc.add_ice_candidate(c).await {
                                        warn!("client candidate refused: {e:?}");
                                    }
                                }
                                Err(e) => warn!("unreadable client candidate: {e:?}"),
                            }
                        }
                        _ => {}
                    }
                }
                Some(c) = ice_rx.recv() => {
                    let ice = WireIce {
                        candidate: c.candidate(),
                        sdp_mline_index: u32::try_from(c.sdp_mline_index()).unwrap_or(0),
                    };
                    send(&mut ws, server_message::Message::Ice(ice)).await?;
                }
            }
        }
    }
    .await;
    capture.abort();
    input.on_message(None);
    pointer.on_state_change(None);
    control.on_message(None);
    camera.on_message(None);
    ipp.on_message(None);
    if let Some(task) = camera_frames.lock().unwrap().take() {
        task.abort();
    }
    control.on_state_change(None);
    pc.on_track(None);
    if let Some(task) = microphone.lock().unwrap().take() {
        task.abort();
    }
    clipboard.on_message(None);
    clipboard.on_state_change(None);
    pc.close();
    result
}

/// Logs the client's camera frames once a second: how many, and their size.
async fn count_frames(track: RtcVideoTrack) {
    let mut stream = libwebrtc::video_stream::native::NativeVideoStream::new(track);
    let (mut count, mut started) = (0u32, std::time::Instant::now());
    while let Some(frame) = stream.next().await {
        count += 1;
        if started.elapsed() >= Duration::from_secs(1) {
            info!(
                "client camera: {count} frames/s, {}x{}",
                frame.buffer.width(),
                frame.buffer.height()
            );
            count = 0;
            started = std::time::Instant::now();
        }
    }
}

/// Logs the level of the client's microphone once a second: the loudest sample, in dBFS.
async fn log_level(track: RtcAudioTrack) {
    let mut stream = libwebrtc::audio_stream::native::NativeAudioStream::new(track, 48_000, 1);
    let mut peak = 0i32;
    let mut frames = 0;
    while let Some(frame) = stream.next().await {
        peak = frame
            .data
            .iter()
            .fold(peak, |p, &s| p.max(i32::from(s).abs()));
        frames += 1;
        if frames == 100 {
            let dbfs = 20.0 * (f64::from(peak.max(1)) / 32768.0).log10();
            info!("client microphone: peak {dbfs:.0} dBFS");
            peak = 0;
            frames = 0;
        }
    }
}

const BIG: u64 = 10 * 1024 * 1024;
/// Chunks within the 64 KiB a message may take with its headers (RFC 8841).
const CHUNK: usize = if MAX_CHUNK < 60 * 1024 {
    MAX_CHUNK
} else {
    60 * 1024
};

/// The fake guest's copied files, in list order.
fn guest_files() -> Vec<ClipboardFile> {
    let file = |path: &str, directory: bool, size: u64| ClipboardFile {
        path: path.into(),
        directory,
        size,
        modified_ms: 1_762_000_000_000,
    };
    vec![
        file("demo", true, 0),
        file("demo/hello.txt", false, 13),
        file("demo/big.bin", false, BIG),
        file("../evil.txt", false, 4),
    ]
}

/// The content of file `index` of `guest_files`: empty past its end, as a guest reads it. The
/// client chooses `offset` and `length`: nothing it sends may panic in libwebrtc's callback.
fn guest_bytes(index: u32, offset: u64, length: u32) -> Option<Vec<u8>> {
    let size = guest_files().get(index as usize)?.size;
    let start = offset.min(size);
    let end = offset.saturating_add(u64::from(length)).min(size);
    Some(match index {
        1 => b"Hello, world!"[start as usize..end as usize].to_vec(),
        2 => (start..end).map(|n| (n % 251) as u8).collect(),
        3 => b"evil"[start as usize..end as usize].to_vec(),
        _ => return None,
    })
}

/// Answers the client's clipboard messages as a guest that copied `guest_files`.
fn guest_clipboard(bytes: &[u8]) -> Vec<Vec<u8>> {
    let encode =
        |m: clipboard_message::Message| ClipboardMessage { message: Some(m) }.encode_to_vec();
    let Ok(ClipboardMessage {
        message: Some(message),
    }) = ClipboardMessage::decode(bytes)
    else {
        return Vec::new();
    };
    match message {
        clipboard_message::Message::Request(r) => {
            info!("client asks for {:?}", r.mimes);
            let list = ClipboardFileList {
                files: guest_files(),
            }
            .encode_to_vec();
            vec![encode(clipboard_message::Message::Data(ClipboardData {
                id: r.id,
                mime: FILE_LIST_MIME.into(),
                data: list,
                last: true,
            }))]
        }
        clipboard_message::Message::Lock(l) => {
            info!("client locks {}", l.clip_data_id);
            Vec::new()
        }
        clipboard_message::Message::Unlock(u) => {
            info!("client unlocks {}", u.clip_data_id);
            Vec::new()
        }
        clipboard_message::Message::FileRequest(r) => {
            let file = |size: u64, data: Vec<u8>, last: bool, failed: bool| {
                encode(clipboard_message::Message::FileData(ClipboardFileData {
                    id: r.id,
                    size,
                    data,
                    last,
                    failed,
                }))
            };
            if r.size {
                return match guest_files().get(r.index as usize) {
                    Some(f) => vec![file(f.size, Vec::new(), true, false)],
                    None => vec![file(0, Vec::new(), true, true)],
                };
            }
            info!(
                "client reads file {} at {} ({} bytes, lock {:?})",
                r.index, r.offset, r.length, r.clip_data_id
            );
            let Some(data) = guest_bytes(r.index, r.offset, r.length) else {
                return vec![file(0, Vec::new(), true, true)];
            };
            if data.is_empty() {
                return vec![file(0, Vec::new(), true, false)];
            }
            let count = data.len().div_ceil(CHUNK);
            data.chunks(CHUNK)
                .enumerate()
                .map(|(i, c)| file(0, c.to_vec(), i + 1 == count, false))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// A 24x24 red arrow with a white outline, pointing up-left at (0, 0).
/// Where the fake guest's pointer is, on its first screen.
fn position((x, y): (i64, i64)) -> Vec<u8> {
    PointerUpdate {
        update: Some(pointer_update::Update::Position(PointerPosition {
            x: x as u32,
            y: y as u32,
        })),
        screen: 0,
    }
    .encode_to_vec()
}

fn arrow() -> PointerShape {
    const SIZE: u32 = 24;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            // Inside the triangle x <= y, x + y < SIZE * 1.4; the outline is its last pixel.
            let inside = x <= y && (x + y) * 10 < SIZE * 14;
            let edge = inside && (x == 0 || x == y || (x + y + 1) * 10 >= SIZE * 14);
            let i = ((y * SIZE + x) * 4) as usize;
            if edge {
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else if inside {
                rgba[i..i + 4].copy_from_slice(&[220, 30, 30, 255]);
            }
        }
    }
    PointerShape {
        width: SIZE,
        height: SIZE,
        hot_x: 0,
        hot_y: 0,
        rgba,
    }
}
