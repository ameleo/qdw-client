// SPDX-License-Identifier: GPL-3.0-only

//! Connects to a qemu-dbus-webrtc server and prints, every second and for each guest head, what
//! arrives: codec, profile (hence chroma), keyframes, frame rate and bitrate. Nothing is decoded
//! here: VP9, AV1 and H.265 are passed through and counted.
//!
//! `cargo run --example viewer -- ws://host:8090/vm/<uuid>/signal` (`RUST_LOG=debug` prints the
//! SDP); without a URL, the `fake_server` example's.

use std::time::{Duration, Instant};

use futures::StreamExt;
use libwebrtc::video_frame::EncodedVideoCodec;
use libwebrtc::video_stream::native::NativeVideoStream;
use log::{error, info};
use qdwc_core::bitstream::{av1_max_frame_size, av1_seq_profile, vp9_keyframe_size, vp9_profile};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ws://127.0.0.1:8091/ws".into());

    let mut session = qdwc_core::signalling::connect(
        &url,
        &[
            EncodedVideoCodec::AV1,
            EncodedVideoCodec::VP9,
            EncodedVideoCodec::H265,
        ],
        &[],
    )
    .await?;

    // What libwebrtc receives, before any frame is assembled: tells a silent server from a
    // stream that arrives but does not form frames.
    let pc = session.peer_connection().clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Ok(stats) = pc.get_stats().await else {
                continue;
            };
            for s in stats {
                if let libwebrtc::stats::RtcStats::InboundRtp(s) = s {
                    info!(
                        "inbound rtp: {} packets ({} lost), {} bytes, {} frames received,                          {} decoded ({} keyframes), {} PLI, {} NACK",
                        s.received.packets_received,
                        s.received.packets_lost,
                        s.inbound.bytes_received,
                        s.inbound.frames_received,
                        s.inbound.frames_decoded,
                        s.inbound.key_frames_decoded,
                        s.inbound.pli_count,
                        s.inbound.nack_count,
                    );
                }
            }
        }
    });

    loop {
        tokio::select! {
            track = session.tracks.recv() => {
                let Some((head, track)) = track else { break };
                info!("head {head}: video track received");
                tokio::spawn(watch(head, NativeVideoStream::new(track)));
            }
            ended = &mut session.signalling => {
                match ended {
                    Ok(Ok(())) => info!("session ended"),
                    Ok(Err(e)) => error!("session failed: {e:#}"),
                    Err(e) => error!("signalling task: {e}"),
                }
                break;
            }
        }
    }
    Ok(())
}

/// Prints per-second statistics of one head's stream.
async fn watch(head: usize, mut stream: NativeVideoStream) {
    let (mut frames, mut keyframes, mut bytes) = (0u32, 0u32, 0usize);
    let mut profile = None;
    let mut size = None;
    let mut since = Instant::now();
    let mut first = true;
    while let Some(frame) = stream.next().await {
        if first {
            info!("head {head}: first frame");
            first = false;
        }
        let Some(unit) = frame.buffer.as_native().and_then(|n| n.encoded()) else {
            info!(
                "head {head}: a decoded frame {}x{}",
                frame.buffer.width(),
                frame.buffer.height()
            );
            continue;
        };
        frames += 1;
        bytes += unit.data.len();
        if unit.keyframe {
            keyframes += 1;
            profile = match unit.codec {
                EncodedVideoCodec::VP9 => {
                    vp9_profile(unit.data).map(|p| format!("VP9 profile {p}"))
                }
                EncodedVideoCodec::AV1 => {
                    av1_seq_profile(unit.data).map(|p| format!("AV1 profile {p}"))
                }
                other => Some(format!("{other:?}")),
            };
            size = match unit.codec {
                EncodedVideoCodec::VP9 => vp9_keyframe_size(unit.data),
                EncodedVideoCodec::AV1 => av1_max_frame_size(unit.data),
                _ => Some((frame.buffer.width(), frame.buffer.height())),
            }
            .or(size);
        }
        let elapsed = since.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f64();
            info!(
                "head {head}: {} {}, {:.0} fps, {:.0} kbit/s, {keyframes} keyframe(s)",
                profile.as_deref().unwrap_or("?"),
                size.map_or("?".into(), |(w, h)| format!("{w}x{h}")),
                f64::from(frames) / secs,
                bytes as f64 * 8.0 / 1000.0 / secs,
            );
            (frames, keyframes, bytes) = (0, 0, 0);
            since = Instant::now();
        }
    }
    info!("head {head}: stream ended");
}
