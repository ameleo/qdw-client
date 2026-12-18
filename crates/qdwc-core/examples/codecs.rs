// SPDX-License-Identifier: GPL-3.0-only

//! Lists the video codecs and header extensions this libwebrtc build can receive on the current
//! platform. It is the first thing to check on a new platform or libwebrtc version: a codec
//! missing here is never offered in the SDP answer, whatever the server sends.
//!
//! `cargo run --example codecs` lists what libwebrtc decodes itself. Codec names as arguments
//! (`-- vp9 av1 h265`) hand those codecs to the application still encoded, every profile
//! advertised, and list the result.

use libwebrtc::prelude::MediaType;
use libwebrtc::video_frame::EncodedVideoCodec;

fn main() {
    let passthrough: Vec<EncodedVideoCodec> = std::env::args()
        .skip(1)
        .map(|a| match a.to_ascii_lowercase().as_str() {
            "h264" => EncodedVideoCodec::H264,
            "h265" | "hevc" => EncodedVideoCodec::H265,
            "vp8" => EncodedVideoCodec::VP8,
            "vp9" => EncodedVideoCodec::VP9,
            "av1" => EncodedVideoCodec::AV1,
            other => panic!("unknown codec {other}: h264, h265, vp8, vp9 or av1"),
        })
        .collect();
    // HEVC's 4:4:4 profile is listed too, as where the system decodes it.
    let factory = qdwc_core::peer_connection_factory(&passthrough, &passthrough);
    let caps = factory.get_rtp_receiver_capabilities(MediaType::Video);
    println!("video codecs (pass-through: {passthrough:?}):");
    for c in &caps.codecs {
        println!(
            "  {:<16} {}",
            c.mime_type,
            c.sdp_fmtp_line.as_deref().unwrap_or("")
        );
    }
    println!("header extensions:");
    for e in &caps.header_extensions {
        println!("  {}", e.uri);
    }
    // What it encodes: the cameras go as H.264.
    println!("video codecs sent:");
    for c in &factory.get_rtp_sender_capabilities(MediaType::Video).codecs {
        println!(
            "  {:<16} {}",
            c.mime_type,
            c.sdp_fmtp_line.as_deref().unwrap_or("")
        );
    }
}
