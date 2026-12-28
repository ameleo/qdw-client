// SPDX-License-Identifier: GPL-3.0-only

//! What the connection details show, read from libwebrtc's statistics: the path the media takes,
//! its quality, the video and how it is decoded, and the encryption. Platform shells format it.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Instant;

use libwebrtc::stats::{IceCandidateType, RtcStats};

use crate::quality::Sample;

/// How the media reaches the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Path {
    /// No connection selected yet.
    #[default]
    Unknown,
    /// Both ends on the same network: host candidates on both sides.
    Local,
    /// Across the Internet, without a relay (address translation traversed).
    Direct,
    /// Through a TURN relay.
    Relayed,
}

#[derive(Debug, Clone, Default)]
pub struct Diagnostics {
    pub path: Path,
    /// "udp" or "tcp", as ICE reports it.
    pub protocol: String,
    pub sample: Sample,
    /// Bandwidth the congestion controller estimates for incoming media, in kbit/s, if known.
    pub available_kbps: Option<f64>,
    pub jitter_ms: f64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub frames_decoded: u32,
    pub frames_dropped: u32,
    /// The picture's pauses libwebrtc counted (freezeCount): a gap between frames far longer
    /// than the usual ones. The server sends a frame only when the screen changes, so a
    /// desktop at rest makes some too.
    pub freezes: u32,
    pub nacks: u32,
    pub plis: u32,
    /// Media type and SDP parameters of the video codec in use, e.g. "video/VP9" "profile-id=1".
    pub codec: String,
    pub codec_parameters: String,
    /// libwebrtc's name of the decoder: "libvpx", "dav1d", "Passthrough"...
    pub decoder: String,
    pub dtls_cipher: String,
    pub srtp_cipher: String,
    /// What the video jitter buffer held each frame, in ms: over the session from `read`, over
    /// the last interval once `RecentBuffers` applied.
    pub video_buffer_ms: Option<f64>,
    pub audio: Option<AudioDiagnostics>,
    /// The cameras the client sends, if any streams.
    pub cameras: Vec<CameraDiagnostics>,
    /// What the congestion controller lets this client send, in kbit/s, if known.
    pub outgoing_kbps: Option<f64>,
    /// Each guest screen's video, in screen order. The figures above (`fps`, `width`...) are
    /// the first screen's.
    pub screens: Vec<ScreenVideo>,
}

/// One guest screen's video stream.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScreenVideo {
    /// Its stream's statistics id.
    pub id: String,
    /// The guest screen it shows (0 the first), if its mid is one of the offer's screens.
    pub screen: Option<usize>,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub frames_decoded: u32,
    pub frames_dropped: u32,
    /// The picture's pauses libwebrtc counted (freezeCount): a gap between frames far longer
    /// than the usual ones. The server sends a frame only when the screen changes, so a
    /// desktop at rest makes some too.
    pub freezes: u32,
    /// What its jitter buffer held each frame, in ms, over the session (the first screen's is
    /// `Diagnostics::video_buffer_ms`, over the last interval).
    pub buffer_ms: Option<f64>,
    /// What it received over the last interval, in kbit/s, once `RecentBuffers` applied.
    pub kbps: Option<f64>,
    /// How long its frames took on the server (the mean and the longest), as it says.
    pub encode: Option<(std::time::Duration, std::time::Duration)>,
    /// How long its frames took in the client's hardware decoder (the mean and the longest).
    pub decode: Option<(std::time::Duration, std::time::Duration)>,
}

/// A camera as libwebrtc sends it.
#[derive(Debug, Clone, Default)]
pub struct CameraDiagnostics {
    /// The track it goes on.
    pub mid: String,
    pub width: u32,
    pub height: u32,
    /// Frames per second sent.
    pub fps: f64,
    /// Frames per second the capture gave libwebrtc: more than `fps` when libwebrtc or the
    /// encoder drops some.
    pub captured_fps: f64,
    /// Frames encoded and sent since the camera started.
    pub frames_encoded: u32,
    pub frames_sent: u32,
    /// Keyframes encoded, and those the receiver asked for (RTCP PLI and FIR).
    pub keyframes: u32,
    pub keyframes_asked: u32,
    pub encoder: String,
    /// The encoder's target, in kbit/s.
    pub target_kbps: f64,
    /// What holds it back: "bandwidth", "cpu", or nothing.
    pub limited_by: String,
}

/// The guest's sound as libwebrtc received it (NetEq), and the client's own queue.
#[derive(Debug, Clone, Default)]
pub struct AudioDiagnostics {
    /// What the jitter buffer held each sample, in ms (see `video_buffer_ms`).
    pub buffer_ms: f64,
    /// Share of the samples made up for missing ones (loss or late), in percent, and in how
    /// many stretches.
    pub concealed_percent: f64,
    pub concealment_events: u64,
    /// Time NetEq stretched (slowed, to wait) and squeezed (sped up, to catch up), in ms.
    pub slowed_ms: f64,
    pub sped_up_ms: f64,
    /// The client's queue before the sound card: times it ran dry, times it dropped its
    /// excess, and milliseconds dropped; filled by the platform.
    pub underruns: u64,
    pub catch_ups: u64,
    pub dropped_ms: u64,
}

/// The jitter buffers over the last interval rather than since the session started: their
/// delay grows during the start, and an average over the session hides the current state.
/// And each screen's rate over the interval.
#[derive(Debug, Default)]
pub struct RecentBuffers {
    /// Each received stream's totals (cumulated delay in seconds, count, bytes) at the
    /// previous report, by its statistics id: with several guest screens, each has its own
    /// video stream, and the interval of one is not measured against another's totals.
    previous: HashMap<String, (f64, u64, u64)>,
    /// When the previous report was read.
    at: Option<Instant>,
}

impl RecentBuffers {
    /// Puts in `d` what the buffers held each frame or sample since the previous report;
    /// nothing new came out, the session's average stays.
    /// Of several video streams, the first screen's counts, as for [`read`].
    /// Puts in each of `d.screens` its rate since the previous report.
    pub fn apply(&mut self, report: &[RtcStats], d: &mut Diagnostics, screen_mids: &[String]) {
        self.apply_at(report, d, screen_mids, Instant::now());
    }

    fn apply_at(
        &mut self,
        report: &[RtcStats],
        d: &mut Diagnostics,
        screen_mids: &[String],
        at: Instant,
    ) {
        let shown = first_screen(report, screen_mids);
        let seconds = self
            .at
            .replace(at)
            .map_or(0.0, |before| at.duration_since(before).as_secs_f64());
        // Only the streams of this report are kept: those gone are forgotten.
        let mut seen = HashMap::new();
        for stats in report {
            let RtcStats::InboundRtp(s) = stats else {
                continue;
            };
            let now = (
                s.inbound.jitter_buffer_delay,
                s.inbound.jitter_buffer_emitted_count,
                s.inbound.bytes_received,
            );
            let previous = self.previous.get(&s.rtc.id).copied();
            if let Some(screen) = d.screens.iter_mut().find(|v| v.id == s.rtc.id)
                && let Some((_, _, bytes)) = previous
                && now.2 >= bytes
                && seconds > 0.0
            {
                screen.kbps = Some((now.2 - bytes) as f64 * 8.0 / 1000.0 / seconds);
            }
            let value = match s.stream.kind.as_str() {
                "video" if Some(s.rtc.id.as_str()) == shown => d.video_buffer_ms.as_mut(),
                "video" => None,
                "audio" => d.audio.as_mut().map(|a| &mut a.buffer_ms),
                _ => continue,
            };
            if let Some((delay, count, _)) = previous
                && let Some(ms) = recent_ms((delay, count), (now.0, now.1))
                && let Some(value) = value
            {
                *value = ms;
            }
            seen.insert(s.rtc.id.clone(), now);
        }
        self.previous = seen;
    }
}

/// Which of two video streams speaks for the screens: the first screen's (by the screens'
/// `screen_mids`) before the others', and of streams of the same screen the one that decoded
/// the most. A screen whose sender changed its SSRC (a new encoder, a resumed session) keeps
/// the old stream in the report, dead: it must not hide the live one.
fn video_rank(
    s: &libwebrtc::stats::InboundRtpStats,
    screen_mids: &[String],
) -> (usize, Reverse<u32>) {
    let screen = screen_mids
        .iter()
        .position(|m| *m == s.inbound.mid)
        .unwrap_or(usize::MAX);
    (screen, Reverse(s.inbound.frames_decoded))
}

/// The stats id of the video stream of the first guest screen in `report` (see
/// [`video_rank`]); of streams of no known screen, the first in the report.
fn first_screen<'a>(report: &'a [RtcStats], screen_mids: &[String]) -> Option<&'a str> {
    report
        .iter()
        .filter_map(|stats| match stats {
            RtcStats::InboundRtp(s) if s.stream.kind == "video" => Some(s),
            _ => None,
        })
        .min_by_key(|s| video_rank(s, screen_mids))
        .map(|s| s.rtc.id.as_str())
}

/// The average delay of what came out between `before` and `now` (cumulated delay in seconds,
/// count), in ms.
fn recent_ms(before: (f64, u64), now: (f64, u64)) -> Option<f64> {
    let count = now.1.checked_sub(before.1).filter(|&c| c > 0)?;
    Some((now.0 - before.0).max(0.0) / count as f64 * 1000.0)
}

/// Reads one statistics report; `sample` brings the figures measured between two reports, and
/// `screen_mids` the mids of the guest screens' tracks in screen order: each video stream is
/// told apart by its mid, and the first screen's gives the video figures.
pub fn read(report: &[RtcStats], sample: Sample, screen_mids: &[String]) -> Diagnostics {
    let mut d = Diagnostics {
        sample,
        ..Diagnostics::default()
    };
    // The screen of the stream whose figures are kept: the first screen's wins over the others,
    // whatever the order of the report.
    let mut kept: Option<(usize, Reverse<u32>)> = None;
    let mut selected_pair = String::new();
    let mut codec_id = String::new();
    for stats in report {
        match stats {
            RtcStats::Transport(t) => {
                selected_pair = t.transport.selected_candidate_pair_id.clone();
                d.dtls_cipher = t.transport.dtls_cipher.clone();
                d.srtp_cipher = t.transport.srtp_cipher.clone();
            }
            RtcStats::InboundRtp(s) if s.stream.kind == "video" => {
                let screen = screen_mids.iter().position(|m| *m == s.inbound.mid);
                d.screens.push(ScreenVideo {
                    id: s.rtc.id.clone(),
                    screen,
                    fps: s.inbound.frames_per_second,
                    width: s.inbound.frame_width,
                    height: s.inbound.frame_height,
                    frames_decoded: s.inbound.frames_decoded,
                    frames_dropped: s.inbound.frames_dropped,
                    freezes: s.inbound.freeze_count,
                    buffer_ms: (s.inbound.jitter_buffer_emitted_count > 0).then_some(
                        s.inbound.jitter_buffer_delay
                            / s.inbound.jitter_buffer_emitted_count as f64
                            * 1000.0,
                    ),
                    // libwebrtc times its own (software) decoders, over the session; the
                    // pass-through decoder takes no time, the application's is timed apart.
                    decode: (s.inbound.decoder_implementation != "Passthrough"
                        && s.inbound.frames_decoded > 0)
                        .then(|| {
                            let mean = std::time::Duration::from_secs_f64(
                                s.inbound.total_decode_time / f64::from(s.inbound.frames_decoded),
                            );
                            (mean, mean)
                        }),
                    ..ScreenVideo::default()
                });
                let rank = video_rank(s, screen_mids);
                if kept.is_some_and(|k| k <= rank) {
                    continue;
                }
                kept = Some(rank);
                codec_id = s.stream.codec_id.clone();
                d.jitter_ms = s.received.jitter * 1000.0;
                d.fps = s.inbound.frames_per_second;
                d.width = s.inbound.frame_width;
                d.height = s.inbound.frame_height;
                d.frames_decoded = s.inbound.frames_decoded;
                d.frames_dropped = s.inbound.frames_dropped;
                d.freezes = s.inbound.freeze_count;
                d.nacks = s.inbound.nack_count;
                d.plis = s.inbound.pli_count;
                d.decoder = s.inbound.decoder_implementation.clone();
                if s.inbound.jitter_buffer_emitted_count > 0 {
                    d.video_buffer_ms = Some(
                        s.inbound.jitter_buffer_delay
                            / s.inbound.jitter_buffer_emitted_count as f64
                            * 1000.0,
                    );
                }
            }
            // A camera once its capture feeds the track, encoded or not yet: an encoder
            // that drops every frame must show.
            RtcStats::OutboundRtp(s)
                if s.stream.kind == "video" && !s.outbound.media_source_id.is_empty() =>
            {
                let o = &s.outbound;
                let captured_fps = report
                    .iter()
                    .find_map(|r| match r {
                        RtcStats::MediaSource(m) if m.rtc.id == o.media_source_id => {
                            Some(m.video.frames_per_second)
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                d.cameras.push(CameraDiagnostics {
                    mid: o.mid.clone(),
                    width: o.frame_width,
                    height: o.frame_height,
                    fps: o.frames_per_second,
                    captured_fps,
                    frames_encoded: o.frames_encoded,
                    frames_sent: o.frames_sent,
                    keyframes: o.key_frames_encoded,
                    keyframes_asked: o.pli_count + o.fir_count,
                    encoder: o.encoder_implementation.clone(),
                    target_kbps: o.target_bitrate / 1000.0,
                    limited_by: match o.quality_limitation_reason {
                        libwebrtc::stats::QualityLimitationReason::Bandwidth => "bande passante",
                        libwebrtc::stats::QualityLimitationReason::Cpu => "processeur",
                        libwebrtc::stats::QualityLimitationReason::Other => "autre",
                        libwebrtc::stats::QualityLimitationReason::None => "",
                    }
                    .to_string(),
                });
            }
            RtcStats::InboundRtp(s) if s.stream.kind == "audio" => {
                let i = &s.inbound;
                // 48 kHz: samples to milliseconds.
                let ms = |samples: u64| samples as f64 / 48.0;
                d.audio = Some(AudioDiagnostics {
                    buffer_ms: if i.jitter_buffer_emitted_count > 0 {
                        i.jitter_buffer_delay / i.jitter_buffer_emitted_count as f64 * 1000.0
                    } else {
                        0.0
                    },
                    concealed_percent: if i.total_samples_received > 0 {
                        i.concealed_samples as f64 * 100.0 / i.total_samples_received as f64
                    } else {
                        0.0
                    },
                    concealment_events: i.concealment_events,
                    slowed_ms: ms(i.inserted_samples_for_deceleration),
                    sped_up_ms: ms(i.removed_samples_for_acceleration),
                    ..Default::default()
                });
            }
            _ => {}
        }
    }
    let (mut local, mut remote) = (None, None);
    for stats in report {
        match stats {
            RtcStats::CandidatePair(p) if p.rtc.id == selected_pair => {
                let pair = &p.candidate_pair;
                // The selected pair's round trip, even under a millisecond (0 on a LAN).
                d.sample.rtt_ms = Some(pair.current_round_trip_time * 1000.0);
                if pair.available_incoming_bitrate > 0.0 {
                    d.available_kbps = Some(pair.available_incoming_bitrate / 1000.0);
                }
                if pair.available_outgoing_bitrate > 0.0 {
                    d.outgoing_kbps = Some(pair.available_outgoing_bitrate / 1000.0);
                }
                local = Some(pair.local_candidate_id.clone());
                remote = Some(pair.remote_candidate_id.clone());
            }
            RtcStats::Codec(c) if c.rtc.id == codec_id => {
                d.codec = c.codec.mime_type.clone();
                d.codec_parameters = c.codec.sdp_fmtp_line.clone();
            }
            _ => {}
        }
    }
    let (mut local_type, mut remote_type) = (None, None);
    for stats in report {
        match stats {
            RtcStats::LocalCandidate(c) if Some(&c.rtc.id) == local.as_ref() => {
                local_type = c.local_candidate.candidate_type;
                d.protocol = c.local_candidate.protocol.clone();
            }
            RtcStats::RemoteCandidate(c) if Some(&c.rtc.id) == remote.as_ref() => {
                remote_type = c.remote_candidate.candidate_type;
            }
            _ => {}
        }
    }
    // A screen once, by its live stream: the one that decoded the most.
    d.screens
        .sort_by_key(|v| (v.screen.unwrap_or(usize::MAX), Reverse(v.frames_decoded)));
    d.screens
        .dedup_by(|later, first| later.screen.is_some() && later.screen == first.screen);
    d.path = match (local_type, remote_type) {
        (None, _) | (_, None) => Path::Unknown,
        (Some(IceCandidateType::Relay), _) | (_, Some(IceCandidateType::Relay)) => Path::Relayed,
        (Some(IceCandidateType::Host), Some(IceCandidateType::Host)) => Path::Local,
        _ => Path::Direct,
    };
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use libwebrtc::stats::InboundRtpStats;

    /// A video stream whose id is also its mid.
    fn video(id: &str, delay: f64, count: u64) -> RtcStats {
        let mut s = InboundRtpStats::default();
        s.rtc.id = id.into();
        s.inbound.mid = id.into();
        s.stream.kind = "video".into();
        s.inbound.jitter_buffer_delay = delay;
        s.inbound.jitter_buffer_emitted_count = count;
        RtcStats::InboundRtp(s)
    }

    #[test]
    fn each_screen_is_measured_against_its_own_totals() {
        let mut buffers = RecentBuffers::default();
        let mut d = Diagnostics {
            video_buffer_ms: Some(0.0),
            ..Diagnostics::default()
        };
        // The second screen's track is "a", the first screen's "b".
        let mids = ["b".to_string(), "a".to_string()];
        buffers.apply(
            &[video("a", 100.0, 5000), video("b", 10.0, 300)],
            &mut d,
            &mids,
        );
        // a: 10 ms a frame since; b, the first screen, 20 ms.
        buffers.apply(
            &[video("a", 101.0, 5100), video("b", 12.0, 400)],
            &mut d,
            &mids,
        );
        assert_eq!(d.video_buffer_ms, Some(20.0));
        // Whatever the order of the report.
        buffers.apply(
            &[video("b", 14.0, 500), video("a", 102.0, 5200)],
            &mut d,
            &mids,
        );
        assert_eq!(d.video_buffer_ms, Some(20.0));
    }

    #[test]
    fn each_screen_has_its_rate() {
        let stream = |id: &str, bytes: u64| {
            let RtcStats::InboundRtp(mut s) = video(id, 0.0, 0) else {
                unreachable!()
            };
            s.inbound.bytes_received = bytes;
            RtcStats::InboundRtp(s)
        };
        let mids = ["a".to_string(), "b".to_string()];
        let start = Instant::now();
        let mut buffers = RecentBuffers::default();
        let report = [stream("b", 0), stream("a", 0)];
        let mut d = read(&report, Sample::default(), &mids);
        buffers.apply_at(&report, &mut d, &mids, start);
        assert!(d.screens.iter().all(|s| s.kbps.is_none()));
        let report = [stream("b", 250_000), stream("a", 500_000)];
        let mut d = read(&report, Sample::default(), &mids);
        buffers.apply_at(
            &report,
            &mut d,
            &mids,
            start + std::time::Duration::from_secs(2),
        );
        let rate = |screen| d.screens.iter().find(|s| s.screen == Some(screen))?.kbps;
        assert_eq!(rate(0), Some(2000.0));
        assert_eq!(rate(1), Some(1000.0));
    }

    #[test]
    fn a_dead_stream_does_not_hide_the_live_one() {
        let stream = |id: &str, decoded: u32, fps: f64| {
            let mut s = InboundRtpStats::default();
            s.rtc.id = id.into();
            s.stream.kind = "video".into();
            s.stream.codec_id = if decoded > 0 {
                "codec".into()
            } else {
                String::new()
            };
            s.inbound.mid = "0".into();
            s.inbound.frames_decoded = decoded;
            s.inbound.frames_per_second = fps;
            RtcStats::InboundRtp(s)
        };
        let mids = ["0".to_string()];
        // The old SSRC's stream first in the report, as it came.
        let report = [stream("old", 0, 0.0), stream("new", 900, 21.0)];
        let d = read(&report, Sample::default(), &mids);
        assert_eq!(d.fps, 21.0);
        assert_eq!(d.screens.len(), 1);
        assert_eq!(d.screens[0].frames_decoded, 900);
        assert_eq!(first_screen(&report, &mids), Some("new"));
    }

    #[test]
    fn the_first_screen_gives_the_video_figures() {
        let stream = |mid: &str, fps: f64, width: u32| {
            let mut s = InboundRtpStats::default();
            s.rtc.id = format!("in-{mid}");
            s.stream.kind = "video".into();
            s.inbound.mid = mid.into();
            s.inbound.frames_per_second = fps;
            s.inbound.frame_width = width;
            RtcStats::InboundRtp(s)
        };
        let mids = ["0".to_string(), "1".to_string()];
        // The second screen last in the report, as it may come.
        let report = [stream("0", 23.0, 3440), stream("1", 4.0, 1920)];
        let d = read(&report, Sample::default(), &mids);
        assert_eq!((d.fps, d.width), (23.0, 3440));
        // And first.
        let report = [stream("1", 4.0, 1920), stream("0", 23.0, 3440)];
        let d = read(&report, Sample::default(), &mids);
        assert_eq!((d.fps, d.width), (23.0, 3440));
        let screens: Vec<_> = d.screens.iter().map(|v| (v.screen, v.fps)).collect();
        assert_eq!(screens, vec![(Some(0), 23.0), (Some(1), 4.0)]);
    }

    #[test]
    fn the_last_interval_counts() {
        // 1000 samples held 30 s in all (30 ms each), then 100 more held 2 s (20 ms each).
        assert_eq!(recent_ms((30.0, 1000), (32.0, 1100)), Some(20.0));
        assert_eq!(recent_ms((32.0, 1100), (32.0, 1100)), None);
    }
}
