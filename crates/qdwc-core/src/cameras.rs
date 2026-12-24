// SPDX-License-Identifier: GPL-3.0-only

//! Client cameras shown in the guest, as RDP redirects cameras (MS-RDPECAM), on the server's
//! `camera` data channel.
//!
//! The client announces its cameras, with the formats each can send and its controls. When a
//! guest application opens one, the server asks for it (`CameraStart`) on one of its offer's
//! receive-only video tracks, by mid: those tracks are set to send before answering, and the
//! camera's frames go to that track's sender, which libwebrtc encodes as H.264. The resolution
//! is kept under load (the frame rate gives way): the guest's camera announced that size.
//! The platform captures ([`CameraSystem`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::rtp_parameters::DegradationPreference;
use libwebrtc::video_frame::NV12Buffer;
use libwebrtc::video_source::native::NativeVideoSource;
use log::{debug, info, warn};
use qdw_protocol::Message as _;
use qdw_protocol::v1::{
    CameraAdded, CameraAnnounce, CameraControlValue, CameraMessage, CameraRemove, CameraStart,
    CameraStop, camera_message,
};

/// Bumped when the cameras to share changed (see [`refresh`]).
static REFRESH: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(0));

/// The cameras the system lists changed (the user shares them, or no longer, or plugged one
/// in or out): the system lists them again, the session announces those new to the guest and
/// removes those gone, stopping them.
pub fn refresh() {
    REFRESH.send_modify(|n| *n += 1);
}

pub use qdw_protocol::v1::{CameraControl as Control, CameraFormat as Format};

/// A client camera, as announced to the guest.
#[derive(Debug, Clone, PartialEq)]
pub struct Camera {
    /// Chosen by the client, named in every request.
    pub id: u32,
    pub name: String,
    /// What it can send; the server names one by its index.
    pub formats: Vec<Format>,
    /// Its controls, numbered as in MS-RDPECAM.
    pub controls: Vec<Control>,
}

/// A capture under way: it stops when dropped.
pub trait Capture: Send {}

/// The cameras of the platform.
pub trait CameraSystem: Send + Sync + 'static {
    /// The cameras as last listed.
    fn cameras(&self) -> Vec<Camera>;
    /// Lists the cameras again, plugged in or unplugged since: blocking, as opening a new one
    /// is. A camera listed keeps its id.
    fn rescan(&self) {}
    /// Starts camera `id` in `format`, its frames going to `frames`.
    fn start(&self, id: u32, format: &Format, frames: Frames) -> Result<Box<dyn Capture>, String>;
    /// Sets a control (`mode` 1 manual with `value`, 2 auto): the mode and value it took.
    fn set_control(
        &self,
        id: u32,
        set: u32,
        property: u32,
        mode: u32,
        value: i32,
    ) -> Option<(u32, i32)>;
}

/// Where a capture puts its frames: the source of the camera's track.
#[derive(Clone)]
pub struct Frames {
    source: NativeVideoSource,
    /// The capture's start, for the frames' timestamps.
    started: std::time::Instant,
}

impl Frames {
    /// One NV12 frame: `y` and `uv` planes with their row pitches.
    pub fn nv12(&self, width: u32, height: u32, y: (&[u8], u32), uv: (&[u8], u32)) {
        let mut buffer = NV12Buffer::new(width, height);
        let (sy, suv) = buffer.strides();
        let (dy, duv) = buffer.data_mut();
        // A plane shorter than its rows (a capture that gives less) leaves the rest black.
        let rows = |src: &[u8],
                    src_pitch: u32,
                    dst: &mut [u8],
                    dst_pitch: u32,
                    count: u32,
                    bytes: usize| {
            for row in 0..count as usize {
                let (s, d) = (row * src_pitch as usize, row * dst_pitch as usize);
                if s >= src.len() || d >= dst.len() {
                    break;
                }
                let n = bytes.min(src.len() - s).min(dst.len() - d);
                dst[d..d + n].copy_from_slice(&src[s..s + n]);
            }
        };
        rows(y.0, y.1, dy, sy, height, width as usize);
        // A chroma row is a U and a V for every two pixels, the last one too at an odd width.
        let chroma = width.div_ceil(2) as usize * 2;
        rows(uv.0, uv.1, duv, suv, height.div_ceil(2), chroma);
        // A real time: the encoder's rate control reads the frame rate from it.
        self.source.capture_frame(&VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: self.started.elapsed().as_micros() as i64,
            frame_metadata: None,
            buffer,
        });
    }
}

/// A camera streaming: its capture, and the sender of its track.
struct Streaming {
    _capture: Box<dyn Capture>,
    sender: RtpSender,
}

/// What a session's camera channel shares, to announce the cameras again.
#[derive(Clone)]
struct Shared {
    system: Arc<dyn CameraSystem>,
    channel: Arc<Mutex<Option<DataChannel>>>,
    running: Arc<Mutex<Running>>,
    /// The cameras announced to the guest, by id.
    announced: Arc<Mutex<BTreeSet<u32>>>,
}

impl Shared {
    /// Announces the cameras the system lists that the guest does not have, and removes
    /// those it has that the system no longer lists. Blocking: listing opens each camera.
    fn sync(&self) {
        self.system.rescan();
        let cameras = self.system.cameras();
        let mut announced = self.announced.lock().unwrap();
        let gone: Vec<u32> = announced
            .iter()
            .copied()
            .filter(|id| !cameras.iter().any(|c| c.id == *id))
            .collect();
        for id in gone {
            announced.remove(&id);
            info!("camera {id} no longer shared");
            // Taken out under the lock, stopped after it (see the Start handler).
            let streaming = {
                let mut running = self.running.lock().unwrap();
                running.asked.ask(id, false);
                running.streaming.remove(&id)
            };
            if let Some(s) = streaming {
                let _ = s.sender.set_track(None);
            }
            send(
                &self.channel,
                camera_message::Message::Remove(CameraRemove { id }),
            );
        }
        for c in cameras {
            if !announced.insert(c.id) {
                continue;
            }
            info!(
                "camera {:?} ({}) shared: {} formats",
                c.name,
                c.id,
                c.formats.len()
            );
            send(
                &self.channel,
                camera_message::Message::Announce(CameraAnnounce {
                    id: c.id,
                    name: c.name,
                    formats: c.formats,
                    controls: c.controls,
                }),
            );
        }
    }
}

/// The cameras streaming, and what the guest last asked of each.
#[derive(Default)]
struct Running {
    streaming: HashMap<u32, Streaming>,
    asked: Asked,
    /// Each camera's opening, one at a time: two opens of one camera would race for its
    /// sender's track, and for the device, which most cameras give to one at a time.
    opening: HashMap<u32, Arc<Mutex<()>>>,
}

/// What the guest last asked of each camera, a Start or a Stop, counted per camera: a camera
/// takes seconds to open, and a Stop that comes meanwhile must not leave it capturing once
/// it is open.
#[derive(Default)]
struct Asked(HashMap<u32, (u64, bool)>);

/// What becomes of a camera opened for a Start, once open.
#[derive(Debug, PartialEq)]
enum Opened {
    /// Still what the guest wants: it streams.
    Wanted,
    /// Stopped meanwhile: closed, its track taken off.
    Stopped,
    /// Started again meanwhile: closed, the later Start having the track.
    Superseded,
}

impl Asked {
    /// The guest starts (or stops) camera `id`: the turn of this request.
    fn ask(&mut self, id: u32, start: bool) -> u64 {
        let (turn, started) = self.0.entry(id).or_default();
        *turn += 1;
        *started = start;
        *turn
    }

    /// Whether the Start of `turn` is still what the guest last asked of camera `id`.
    fn latest(&self, id: u32, turn: u64) -> bool {
        self.0.get(&id).is_some_and(|&(last, _)| last == turn)
    }

    /// What becomes of camera `id` opened for the Start of `turn`.
    fn opened(&self, id: u32, turn: u64) -> Opened {
        match self.0.get(&id) {
            Some(&(last, _)) if last == turn => Opened::Wanted,
            Some(&(_, true)) => Opened::Superseded,
            _ => Opened::Stopped,
        }
    }
}

/// The camera channel of a session.
pub(crate) struct Cameras {
    channel: Arc<Mutex<Option<DataChannel>>>,
    running: Arc<Mutex<Running>>,
}

impl Cameras {
    /// Serves `system` on `channel`, which the server opened, sending on `pc`'s tracks with
    /// tracks of `factory`.
    pub(crate) fn attach(
        channel: DataChannel,
        system: Arc<dyn CameraSystem>,
        pc: PeerConnection,
        factory: PeerConnectionFactory,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let slot = Arc::new(Mutex::new(Some(channel.clone())));
        let running: Arc<Mutex<Running>> = Arc::default();
        let announced: Arc<Mutex<BTreeSet<u32>>> = Arc::default();
        let shared = Shared {
            system: system.clone(),
            channel: slot.clone(),
            running: running.clone(),
            announced,
        };
        let opened = shared.clone();
        channel.on_state_change(Some(Box::new(move |state| {
            if state != DataChannelState::Open {
                return;
            }
            // Listing formats and controls opens each camera: not on libwebrtc's thread.
            let opened = opened.clone();
            std::thread::spawn(move || opened.sync());
        })));
        // Each change of the cameras to share, while the session lasts.
        let mut changes = REFRESH.subscribe();
        let watching = shared.clone();
        runtime.spawn(async move {
            while changes.changed().await.is_ok() {
                if watching.channel.lock().unwrap().is_none() {
                    return;
                }
                let watching = watching.clone();
                let _ = tokio::task::spawn_blocking(move || watching.sync()).await;
            }
        });
        let replies = slot.clone();
        let state = running.clone();
        channel.on_message(Some(Box::new(move |buffer: DataBuffer| {
            let message = match CameraMessage::decode(buffer.data) {
                Ok(m) => m,
                Err(e) => {
                    warn!("unreadable camera message: {e}");
                    return;
                }
            };
            match message.message {
                Some(camera_message::Message::Added(CameraAdded { id, error })) => {
                    if error.is_empty() {
                        info!("camera {id} shown in the guest");
                    } else {
                        warn!("camera {id} not shown in the guest: {error}");
                    }
                }
                Some(camera_message::Message::Start(start)) => {
                    let (turn, opening) = {
                        let mut running = state.lock().unwrap();
                        let turn = running.asked.ask(start.id, true);
                        (turn, running.opening.entry(start.id).or_default().clone())
                    };
                    let (system, pc, factory, state) =
                        (system.clone(), pc.clone(), factory.clone(), state.clone());
                    // Opening a camera takes a moment.
                    runtime.spawn_blocking(move || {
                        let id = start.id;
                        let _opening = opening.lock().unwrap();
                        // Asked again while an earlier open ran: the later request decides.
                        if !state.lock().unwrap().asked.latest(id, turn) {
                            debug!("camera {id} asked again before it opened");
                            return;
                        }
                        let streaming = match begin(system.as_ref(), &pc, &factory, &start) {
                            Ok(streaming) => streaming,
                            Err(e) => {
                                warn!("camera {id} not started: {e}");
                                return;
                            }
                        };
                        // Decided under the lock, acted on after it: set_track waits for
                        // libwebrtc's signalling thread, whose data channel callbacks (Start,
                        // Stop) take this lock first.
                        let outcome = {
                            let mut running = state.lock().unwrap();
                            let outcome = running.asked.opened(id, turn);
                            if outcome == Opened::Wanted {
                                running.streaming.insert(id, streaming);
                                return;
                            }
                            outcome
                        };
                        // Its track comes off: a later Start opens after this one, and sets its own.
                        match outcome {
                            Opened::Stopped => info!("camera {id} stopped while it opened"),
                            _ => debug!("camera {id} started again meanwhile"),
                        }
                        let _ = streaming.sender.set_track(None);
                    });
                }
                Some(camera_message::Message::Stop(CameraStop { id })) => {
                    let mut running = state.lock().unwrap();
                    running.asked.ask(id, false);
                    if let Some(s) = running.streaming.remove(&id) {
                        info!("camera {id} stopped");
                        let _ = s.sender.set_track(None);
                    }
                }
                Some(camera_message::Message::SetControl(c)) => {
                    let (system, replies) = (system.clone(), replies.clone());
                    runtime.spawn_blocking(move || {
                        let Some((mode, value)) =
                            system.set_control(c.id, c.set, c.property, c.mode, c.value)
                        else {
                            return;
                        };
                        send(
                            &replies,
                            camera_message::Message::ControlValue(CameraControlValue {
                                mode,
                                value,
                                ..c
                            }),
                        );
                    });
                }
                other => debug!("camera message not for a client: {other:?}"),
            }
        })));
        Self {
            channel: slot,
            running,
        }
    }

    /// The session ends: the channel's callbacks go, and the cameras stop.
    pub(crate) fn detach(&self) {
        if let Some(channel) = self.channel.lock().unwrap().take() {
            channel.on_message(None);
            channel.on_state_change(None);
        }
        // Taken out under the lock, stopped after it (see the Start handler: set_track waits
        // for the signalling thread, which may be waiting for this lock).
        let streaming: Vec<_> = self.running.lock().unwrap().streaming.drain().collect();
        for (_, s) in streaming {
            let _ = s.sender.set_track(None);
        }
    }
}

/// Starts a camera as `start` asks: a track on the sender of its mid, fed by the capture.
fn begin(
    system: &dyn CameraSystem,
    pc: &PeerConnection,
    factory: &PeerConnectionFactory,
    start: &CameraStart,
) -> Result<Streaming, String> {
    let camera = system
        .cameras()
        .into_iter()
        .find(|c| c.id == start.id)
        .ok_or("no such camera")?;
    let format = *camera
        .formats
        .get(start.format as usize)
        .ok_or("no such format")?;
    let transceiver = pc
        .transceivers()
        .into_iter()
        .find(|t| t.mid().as_deref() == Some(start.mid.as_str()))
        .ok_or_else(|| format!("no track {}", start.mid))?;
    let source = NativeVideoSource::new(
        VideoResolution {
            width: format.width,
            height: format.height,
        },
        false,
    );
    let track = factory.create_video_track(&format!("camera-{}", start.id), source.clone());
    let sender = transceiver.sender();
    sender
        .set_track(Some(MediaStreamTrack::Video(track)))
        .map_err(|e| format!("{e:?}"))?;
    // The guest's camera has this size: under load the frame rate gives way, not the size.
    let mut parameters = sender.parameters();
    parameters.set_degradation_preference(DegradationPreference::MaintainResolution);
    if let Err(e) = sender.set_parameters(parameters) {
        debug!("camera {}: resolution not kept under load: {e:?}", start.id);
    }
    let frames = Frames {
        source,
        started: std::time::Instant::now(),
    };
    let capture = system.start(start.id, &format, frames)?;
    info!(
        "camera {} streaming {}x{} at {}/{} fps on {}",
        start.id,
        format.width,
        format.height,
        format.fps_numerator,
        format.fps_denominator,
        start.mid
    );
    Ok(Streaming {
        _capture: capture,
        sender,
    })
}

fn send(slot: &Mutex<Option<DataChannel>>, message: camera_message::Message) {
    let guard = slot.lock().unwrap();
    let Some(channel) = guard.as_ref() else {
        return;
    };
    let bytes = CameraMessage {
        message: Some(message),
    }
    .encode_to_vec();
    if let Err(e) = channel.send(&bytes, true) {
        warn!("camera message not sent: {e:?}");
    }
}

/// Bitrates for the cameras' H.264, in kbit/s. libwebrtc's send-side estimate starts at a few
/// hundred kbit/s and rises only with the receiver's congestion reports, while OpenH264 skips
/// frames below what the resolution needs: a floor keeps the encoder above that, a ceiling
/// leaves room for 2K and 4K. At 1 Mbit/s a 1080p camera in a dim room (a noisy sensor) got
/// under one frame a second through: libwebrtc dropped frames before the encoder, which
/// skipped most of the rest.
const START_KBPS: u32 = 4_000;
const MIN_KBPS: u32 = 2_500;
const MAX_KBPS: u32 = 10_000;

/// `sdp` (the server's offer) with bitrates for the cameras' H.264, in the fmtp of its
/// receive-only video sections: libwebrtc reads `x-google-*-bitrate` there for what it sends.
pub(crate) fn camera_bitrates(sdp: &str) -> String {
    let lines: Vec<&str> = sdp.split_inclusive('\n').collect();
    // Section boundaries: the index of each m= line, and the end.
    let mut starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with("m="))
        .map(|(i, _)| i)
        .collect();
    starts.push(lines.len());
    let rates = format!(
        "x-google-start-bitrate={START_KBPS};x-google-min-bitrate={MIN_KBPS};\
         x-google-max-bitrate={MAX_KBPS}"
    );
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    for pair in starts.windows(2) {
        let section = &lines[pair[0]..pair[1]];
        let body = |l: &&str| l.trim_end_matches(['\r', '\n']).to_string();
        let camera =
            section[0].starts_with("m=video") && section.iter().any(|l| body(l) == "a=recvonly");
        if !camera {
            continue;
        }
        let h264: Vec<String> = section
            .iter()
            .filter_map(|l| {
                let line = body(l);
                let (pt, codec) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
                codec
                    .to_ascii_uppercase()
                    .starts_with("H264/")
                    .then(|| pt.to_string())
            })
            .collect();
        for (i, line) in section.iter().enumerate() {
            let text = body(line);
            let Some((pt, params)) = text.strip_prefix("a=fmtp:").and_then(|r| r.split_once(' '))
            else {
                continue;
            };
            if h264.iter().any(|p| p == pt) && !params.contains("x-google-") {
                let end = &line[text.len()..];
                out[pair[0] + i] = format!("{text};{rates}{end}");
            }
        }
    }
    out.concat()
}

/// The mids of the offer's receive-only video sections: the tracks kept for the cameras.
pub(crate) fn camera_mids(sdp: &str) -> Vec<String> {
    sdp.split("\nm=")
        .skip(1)
        .filter(|section| section.starts_with("video"))
        .filter(|section| section.lines().any(|l| l.trim() == "a=recvonly"))
        .filter_map(|section| {
            section
                .lines()
                .find_map(|l| l.trim().strip_prefix("a=mid:"))
                .map(str::to_string)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camera_stopped_while_it_opens_does_not_stream() {
        let mut asked = Asked::default();
        let first = asked.ask(1, true);
        assert_eq!(asked.opened(1, first), Opened::Wanted);
        // Stopped before it is open.
        let started = asked.ask(1, true);
        asked.ask(1, false);
        assert_eq!(asked.opened(1, started), Opened::Stopped);
        // Started again before it is open: the later Start streams.
        let early = asked.ask(1, true);
        let late = asked.ask(1, true);
        assert_eq!(asked.opened(1, early), Opened::Superseded);
        assert_eq!(asked.opened(1, late), Opened::Wanted);
        // Each camera on its own.
        let other = asked.ask(2, true);
        asked.ask(1, false);
        assert_eq!(asked.opened(2, other), Opened::Wanted);
    }

    #[test]
    fn an_open_asked_again_meanwhile_is_not_made() {
        let mut asked = Asked::default();
        // Start, Stop, Start: the first open, waiting for none, finds it is no longer the
        // latest and is not made; the last one is.
        let first = asked.ask(1, true);
        asked.ask(1, false);
        let last = asked.ask(1, true);
        assert!(!asked.latest(1, first));
        assert!(asked.latest(1, last));
        assert!(!asked.latest(2, 1));
    }

    #[test]
    fn the_cameras_h264_gets_its_bitrates() {
        let sdp = "v=0\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 45\r\na=sendonly\r\na=rtpmap:45 AV1/90000\r\n\
                   a=fmtp:45 profile=0\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\na=recvonly\r\n\
                   a=rtpmap:102 H264/90000\r\na=fmtp:102 packetization-mode=1\r\n\
                   a=rtpmap:103 rtx/90000\r\na=fmtp:103 apt=102\r\n";
        let out = camera_bitrates(sdp);
        assert!(out.contains("a=fmtp:45 profile=0\r\n"));
        assert!(out.contains(
            "a=fmtp:102 packetization-mode=1;x-google-start-bitrate=4000;\
             x-google-min-bitrate=2500;x-google-max-bitrate=10000\r\n"
        ));
        assert!(out.contains("a=fmtp:103 apt=102\r\n"));
        assert_eq!(camera_bitrates(&out), out);
    }

    #[test]
    fn the_camera_tracks_are_the_receive_only_video_ones() {
        let sdp = "v=0\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 45\r\na=mid:video0\r\na=sendonly\r\n\
                   m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:audio1\r\na=sendrecv\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:video2\r\na=recvonly\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:video3\r\na=recvonly\r\n\
                   m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:application4\r\n";
        assert_eq!(camera_mids(sdp), ["video2", "video3"]);
    }
}
