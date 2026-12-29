// SPDX-License-Identifier: GPL-3.0-only

//! Shared client core: everything a session needs that does not depend on the platform. It owns
//! the signalling connection, the WebRTC peer connection, the data channels and the input
//! encoding. It never creates a window nor decodes video: the platform's session host does.
//!
//! See ARCHITECTURE.md for the split between core and session host.

pub mod audio;
pub mod bitstream;
pub mod broker;
pub mod cameras;
pub mod clipboard;
pub mod diagnostics;
pub mod ipp;
pub mod link;
pub mod locale;
pub mod net;
pub mod quality;
pub mod signalling;
pub mod tls;
pub mod usb;

use libwebrtc::peer_connection_factory::{PeerConnectionFactory, ReceiverOptions};
use libwebrtc::video_frame::EncodedVideoCodec;

/// Version of the core, reported to the server in the client capabilities.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Receive buffer of the video RTP sockets. Windows defaults to 64 KB and libwebrtc raises it to
/// 1 MB (measured on its sockets), but a desktop frame in motion is sent as a burst of up to a
/// megabyte in a few milliseconds: a buffer that cannot hold it makes Windows drop packets
/// silently (no counter shows it and RTCP reports no loss) and the picture smears until the next
/// keyframe. 4 MB was enough for 80 Mbit/s bursts in measurements; this is the largest value
/// libwebrtc accepts.
pub const VIDEO_RECEIVE_BUFFER_BYTES: u32 = 10_000_000;

/// Video RTP packets libwebrtc holds while it assembles frames. Its default, 2048, is less than a
/// keyframe of a detailed desktop: 2.3 MB, about 2100 packets, for 3440x1440 in AV1. Such a frame
/// is never assembled, libwebrtc clears its buffer and asks for a keyframe, and the screen stays
/// frozen. libwebrtc takes powers of 2 only.
pub const VIDEO_PACKET_BUFFER_PACKETS: u32 = 8192;

/// Creates the peer connection factory of a session: received video plays as soon as it is
/// decoded, the video sockets get [`VIDEO_RECEIVE_BUFFER_BYTES`], frames are assembled from up to
/// [`VIDEO_PACKET_BUFFER_PACKETS`] RTP packets, and the `passthrough` codecs
/// reach the application still encoded, for its own (hardware) decoders; of these, those in
/// `full_chroma` it decodes in 4:4:4 too (which matters for HEVC, offered in 4:4:4 only then).
///
/// A factory per session, not per process: the sockets, and their buffers, belong to it.
pub fn peer_connection_factory(
    passthrough: &[EncodedVideoCodec],
    full_chroma: &[EncodedVideoCodec],
) -> PeerConnectionFactory {
    PeerConnectionFactory::with_receiver_options(
        true,
        false,
        &ReceiverOptions {
            passthrough_codecs: passthrough.to_vec(),
            full_chroma_codecs: full_chroma.to_vec(),
            video_receive_buffer_bytes: Some(VIDEO_RECEIVE_BUFFER_BYTES),
            video_packet_buffer_packets: Some(VIDEO_PACKET_BUFFER_PACKETS),
        },
    )
}
