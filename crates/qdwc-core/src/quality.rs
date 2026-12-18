// SPDX-License-Identifier: GPL-3.0-only

//! The connection quality the session bar shows as signal bars, from libwebrtc's statistics:
//! packet loss over the last interval and the round-trip time of the selected ICE pair; and the
//! rates received.

use std::time::{Duration, Instant};

use libwebrtc::stats::RtcStats;

/// Signal bars, 0 (nothing received) to 4 (excellent).
pub type Bars = u8;

/// What one statistics sample says, for the bars and the details panel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sample {
    pub bars: Bars,
    /// Video packets lost over the interval, in percent.
    pub loss_percent: f64,
    /// Round-trip time of the selected ICE pair, in milliseconds.
    pub rtt_ms: Option<f64>,
    /// Video received over the interval, in kbit/s: all the screens.
    pub kbps: f64,
    /// All the transport received over the interval, in kbit/s: the screens, the sound, the
    /// data channels, and RTCP; what compares with the bandwidth the server estimates. None
    /// on the first report, and when the transport changed in between.
    pub total_kbps: Option<f64>,
    /// All the transport sent over the interval, in kbit/s: the cameras, the input, the data
    /// channels, and RTCP; None as `total_kbps`.
    pub sent_kbps: Option<f64>,
}

/// How long nothing may come from the server before the bars say nothing is received. The
/// video alone cannot tell: it sends nothing while the guest's screen does not change, or while
/// it is paused. The selected ICE pair always hears something: the sound, RTCP, and the answers
/// to the connectivity checks libwebrtc sends every few seconds.
const QUIET_TIME: Duration = Duration::from_secs(5);

/// Turns successive statistics reports into [`Sample`]s: loss is measured between two reports,
/// not since the start, so the bars follow the network as it is now.
#[derive(Debug, Default)]
pub struct Meter {
    previous: Option<Totals>,
    /// When the selected ICE pair last received anything.
    heard: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct Totals {
    received: u64,
    lost: i64,
    bytes: u64,
    /// What the selected ICE pair received: packets, and answers and requests of the
    /// connectivity checks.
    pair_received: u64,
    /// The bytes the transport received (`RTCTransportStats.bytesReceived`), if it said.
    transport: Option<u64>,
    /// The bytes the transport sent (`RTCTransportStats.bytesSent`), if it said.
    transport_sent: Option<u64>,
    /// When the report was read: the reports' own timestamps do not survive their conversion
    /// to Rust, so the client's clock measures the interval.
    at: Instant,
}

impl Meter {
    pub fn sample(&mut self, report: &[RtcStats]) -> Sample {
        self.sample_at(report, Instant::now())
    }

    fn sample_at(&mut self, report: &[RtcStats], at: Instant) -> Sample {
        let mut totals = Totals {
            received: 0,
            lost: 0,
            bytes: 0,
            pair_received: 0,
            transport: None,
            transport_sent: None,
            at,
        };
        let mut rtt_ms = None;
        for stats in report {
            match stats {
                RtcStats::InboundRtp(s) if s.stream.kind == "video" => {
                    totals.received += s.received.packets_received;
                    totals.lost += s.received.packets_lost;
                    totals.bytes += s.inbound.bytes_received;
                }
                RtcStats::Transport(t) => {
                    *totals.transport.get_or_insert(0) += t.transport.bytes_received;
                    *totals.transport_sent.get_or_insert(0) += t.transport.bytes_sent;
                }
                RtcStats::CandidatePair(p) if p.candidate_pair.nominated => {
                    let pair = &p.candidate_pair;
                    totals.pair_received +=
                        pair.packets_received + pair.responses_received + pair.requests_received;
                    if pair.current_round_trip_time > 0.0 {
                        rtt_ms = Some(pair.current_round_trip_time * 1000.0);
                    }
                }
                _ => {}
            }
        }
        let previous = self.previous.replace(totals);
        let Some(previous) = previous else {
            return Sample {
                rtt_ms,
                ..Sample::default()
            };
        };
        let received = totals.received.saturating_sub(previous.received);
        if received > 0 || totals.pair_received > previous.pair_received {
            self.heard = Some(totals.at);
        }
        let receiving = self
            .heard
            .is_some_and(|heard| totals.at.duration_since(heard) < QUIET_TIME);
        let lost = (totals.lost - previous.lost).max(0) as u64;
        let seconds = totals.at.duration_since(previous.at).as_secs_f64();
        let loss_percent = if received + lost == 0 {
            0.0
        } else {
            lost as f64 * 100.0 / (received + lost) as f64
        };
        let kbps = if seconds > 0.0 {
            totals.bytes.saturating_sub(previous.bytes) as f64 * 8.0 / 1000.0 / seconds
        } else {
            0.0
        };
        // A total that went back is another transport's: nothing to measure against.
        let rate = |before: Option<u64>, now: Option<u64>| match (before, now) {
            (Some(before), Some(now)) if now >= before && seconds > 0.0 => {
                Some((now - before) as f64 * 8.0 / 1000.0 / seconds)
            }
            _ => None,
        };
        let total_kbps = rate(previous.transport, totals.transport);
        let sent_kbps = rate(previous.transport_sent, totals.transport_sent);
        Sample {
            bars: bars(receiving, loss_percent, rtt_ms),
            loss_percent,
            rtt_ms,
            kbps,
            total_kbps,
            sent_kbps,
        }
    }
}

/// Bars for a loss rate and round-trip time. A desktop stays usable up to a few percent of loss
/// (retransmissions repair it) and about 150 ms; beyond that typing feels late.
fn bars(receiving: bool, loss_percent: f64, rtt_ms: Option<f64>) -> Bars {
    if !receiving {
        return 0;
    }
    let rtt = rtt_ms.unwrap_or(0.0);
    match () {
        _ if loss_percent < 1.0 && rtt < 50.0 => 4,
        _ if loss_percent < 3.0 && rtt < 150.0 => 3,
        _ if loss_percent < 8.0 && rtt < 300.0 => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libwebrtc::stats::{CandidatePairStats, InboundRtpStats, TransportStats};

    fn report(video_packets: u64, pair_received: u64) -> Vec<RtcStats> {
        let mut video = InboundRtpStats::default();
        video.stream.kind = "video".into();
        video.received.packets_received = video_packets;
        let mut pair = CandidatePairStats::default();
        pair.candidate_pair.nominated = true;
        pair.candidate_pair.current_round_trip_time = 0.01;
        pair.candidate_pair.packets_received = pair_received;
        vec![RtcStats::InboundRtp(video), RtcStats::CandidatePair(pair)]
    }

    #[test]
    fn nothing_heard_for_a_while_is_nothing_received() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut meter = Meter::default();
        meter.sample_at(&report(100, 200), at(0));
        assert_eq!(meter.sample_at(&report(200, 300), at(1)).bars, 4);
        // A still screen: no video, the pair still hears the server.
        assert_eq!(meter.sample_at(&report(200, 310), at(2)).bars, 4);
        // Nothing at all: the bars stay a moment, as the checks come every few seconds.
        assert_eq!(meter.sample_at(&report(200, 310), at(3)).bars, 4);
        assert_eq!(meter.sample_at(&report(200, 310), at(7)).bars, 0);
        // Back.
        assert_eq!(meter.sample_at(&report(300, 400), at(8)).bars, 4);
    }

    #[test]
    fn the_total_is_all_the_transport_received() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let with = |video_bytes: u64, transport_bytes: u64| {
            let sent = transport_bytes / 10;
            let mut report = report(100, 200);
            if let RtcStats::InboundRtp(v) = &mut report[0] {
                v.inbound.bytes_received = video_bytes;
            }
            let mut transport = TransportStats::default();
            transport.transport.bytes_received = transport_bytes;
            transport.transport.bytes_sent = sent;
            report.push(RtcStats::Transport(transport));
            report
        };
        let mut meter = Meter::default();
        assert_eq!(meter.sample_at(&with(0, 0), at(0)).total_kbps, None);
        let sample = meter.sample_at(&with(100_000, 125_000), at(1));
        assert_eq!(sample.kbps, 800.0);
        assert_eq!(sample.total_kbps, Some(1000.0));
        assert_eq!(sample.sent_kbps, Some(100.0));
        // Another transport: its total started again.
        assert_eq!(
            meter.sample_at(&with(200_000, 1_000), at(2)).total_kbps,
            None
        );
        assert_eq!(
            meter.sample_at(&with(300_000, 251_000), at(4)).total_kbps,
            Some(1000.0)
        );
        // No transport in the report.
        assert_eq!(meter.sample_at(&report(100, 200), at(5)).total_kbps, None);
    }

    #[test]
    fn thresholds() {
        assert_eq!(bars(false, 0.0, Some(1.0)), 0);
        assert_eq!(bars(true, 0.0, Some(10.0)), 4);
        assert_eq!(bars(true, 0.0, None), 4);
        assert_eq!(bars(true, 2.0, Some(10.0)), 3);
        assert_eq!(bars(true, 0.5, Some(120.0)), 3);
        assert_eq!(bars(true, 5.0, Some(10.0)), 2);
        assert_eq!(bars(true, 20.0, Some(10.0)), 1);
        assert_eq!(bars(true, 0.0, Some(500.0)), 1);
    }
}
