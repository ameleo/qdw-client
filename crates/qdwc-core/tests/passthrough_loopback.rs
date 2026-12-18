// SPDX-License-Identifier: GPL-3.0-only

//! End-to-end check of the pass-through decoder, without a server: two peer connections in one
//! process. The sender encodes with libwebrtc's own encoders (libvpx, libaom); the receiver hands
//! the codec to the application undecoded. Each test checks that the access units arrive encoded,
//! start with a keyframe, and carry the profile we negotiated, read from the bitstream itself.

use std::time::Duration;

use futures::StreamExt;
use libwebrtc::peer_connection::TrackEvent;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::video_frame::EncodedVideoCodec;
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_stream::native::NativeVideoStream;
use qdwc_core::bitstream::{av1_seq_profile, vp9_profile};
use tokio::sync::mpsc;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
/// Access units to collect before declaring success.
const UNITS: usize = 30;

/// Forwards each ICE candidate of `from` to `to`.
fn trickle(from: &PeerConnection, to: &PeerConnection) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    from.on_ice_candidate(Some(Box::new(move |c| {
        let _ = tx.send(c);
    })));
    let to = to.clone();
    tokio::spawn(async move {
        while let Some(c) = rx.recv().await {
            to.add_ice_candidate(c).await.expect("add_ice_candidate");
        }
    });
}

/// A frame whose content changes every frame, so every frame encodes to something.
fn frame(n: u32) -> VideoFrame<BoxVideoBuffer> {
    let v = (n * 7 % 256) as u8;
    let mut b = I420Buffer::new(WIDTH, HEIGHT);
    let (y, u, w) = b.data_mut();
    for (i, p) in y.iter_mut().enumerate() {
        *p = (i as u32 % WIDTH) as u8 ^ v;
    }
    u.fill(128);
    w.fill(v);
    VideoFrame {
        rotation: VideoRotation::VideoRotation0,
        timestamp_us: 0,
        frame_metadata: None,
        buffer: Box::new(b),
    }
}

/// What a loopback run observed.
struct Received {
    /// Codec, keyframe flag and bytes of each access unit, in order.
    units: Vec<(EncodedVideoCodec, bool, Vec<u8>)>,
    /// `SO_RCVBUF` of every UDP socket of the process while video was flowing (Windows only).
    udp_receive_buffers: Vec<i32>,
}

/// Sends frames with the sender limited to the codec whose MIME type is `mime` and
/// whose fmtp line contains `fmtp`, and returns what the pass-through receiver got.
async fn loopback(mime: &str, fmtp: &str) -> Received {
    let send_factory = PeerConnectionFactory::default();
    let recv_factory = qdwc_core::peer_connection_factory(
        &[
            EncodedVideoCodec::VP9,
            EncodedVideoCodec::AV1,
            EncodedVideoCodec::H265,
        ],
        &[],
    );
    let sender = send_factory
        .create_peer_connection(RtcConfiguration::default())
        .expect("sender peer connection");
    let receiver = recv_factory
        .create_peer_connection(RtcConfiguration::default())
        .expect("receiver peer connection");
    trickle(&sender, &receiver);
    trickle(&receiver, &sender);

    let (track_tx, mut track_rx) = mpsc::unbounded_channel();
    receiver.on_track(Some(Box::new(move |ev: TrackEvent| {
        if let MediaStreamTrack::Video(t) = ev.track {
            let _ = track_tx.send(t);
        }
    })));

    let source = NativeVideoSource::new(
        VideoResolution {
            width: WIDTH,
            height: HEIGHT,
        },
        true,
    );
    let track = send_factory.create_video_track("screen", source.clone());
    let transceiver = sender
        .add_transceiver(
            MediaStreamTrack::Video(track),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec!["desktop".into()],
                send_encodings: vec![],
            },
        )
        .expect("add_transceiver");

    let caps = send_factory.get_rtp_sender_capabilities(MediaType::Video);
    let chosen: Vec<_> = caps
        .codecs
        .into_iter()
        .filter(|c| {
            c.mime_type.eq_ignore_ascii_case(mime)
                && c.sdp_fmtp_line.as_deref().unwrap_or("").contains(fmtp)
        })
        .collect();
    assert!(!chosen.is_empty(), "the sender cannot encode {mime} {fmtp}");
    transceiver
        .set_codec_preferences(chosen)
        .expect("set_codec_preferences");

    let offer = sender
        .create_offer(OfferOptions::default())
        .await
        .expect("offer");
    sender
        .set_local_description(offer.clone())
        .await
        .expect("sender local");
    receiver
        .set_remote_description(offer)
        .await
        .expect("receiver remote");
    let answer = receiver
        .create_answer(AnswerOptions::default())
        .await
        .expect("answer");
    receiver
        .set_local_description(answer.clone())
        .await
        .expect("receiver local");
    sender
        .set_remote_description(answer)
        .await
        .expect("sender remote");

    let capture = tokio::spawn(async move {
        let mut n = 0;
        loop {
            source.capture_frame(&frame(n));
            n += 1;
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    });

    let track = tokio::time::timeout(Duration::from_secs(10), track_rx.recv())
        .await
        .expect("no remote track within 10 s")
        .expect("track channel closed");
    let mut stream = NativeVideoStream::new(track);
    let mut units = Vec::new();
    while units.len() < UNITS {
        let frame = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("no frame within 10 s")
            .expect("video stream ended");
        let native = frame
            .buffer
            .as_native()
            .expect("the receiver decoded the frame instead of passing it through");
        let unit = native
            .encoded()
            .expect("native buffer without an access unit");
        units.push((unit.codec, unit.keyframe, unit.data.to_vec()));
    }
    let udp_receive_buffers = udp_receive_buffers();
    capture.abort();
    sender.close();
    receiver.close();
    Received {
        units,
        udp_receive_buffers,
    }
}

/// `SO_RCVBUF` of every UDP socket of this process. Windows has no API to list a process's
/// sockets, but a SOCKET is a handle value: probing the handle range with `getsockopt` finds
/// them, and fails harmlessly (WSAENOTSOCK) on everything else. Only the open handles that may be
/// sockets are asked. Not on GitHub's runners: Winsock takes minutes over them on Windows Server.
#[cfg(windows)]
fn udp_receive_buffers() -> Vec<i32> {
    if on_ci() {
        return Vec::new();
    }
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn getsockopt(
            s: usize,
            level: i32,
            optname: i32,
            optval: *mut i32,
            optlen: *mut i32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetHandleInformation(handle: usize, flags: *mut u32) -> i32;
        fn GetFileType(handle: usize) -> u32;
    }
    /// What `GetFileType` says of sockets, as of pipes.
    const FILE_TYPE_PIPE: u32 = 3;
    let may_be_socket = |handle| {
        let mut flags = 0;
        // SAFETY: `flags` outlives the call; an invalid handle only makes the calls fail.
        unsafe {
            GetHandleInformation(handle, &mut flags) != 0 && GetFileType(handle) == FILE_TYPE_PIPE
        }
    };
    const SOL_SOCKET: i32 = 0xffff;
    const SO_RCVBUF: i32 = 0x1002;
    const SO_TYPE: i32 = 0x1008;
    const SOCK_DGRAM: i32 = 2;
    let option = |handle, name| {
        let (mut value, mut len) = (0i32, 4i32);
        // SAFETY: `value` and `len` outlive the call and `len` is the size of `value`; an
        // invalid handle only makes the call fail.
        let ok = unsafe { getsockopt(handle, SOL_SOCKET, name, &mut value, &mut len) } == 0;
        ok.then_some(value)
    };
    (4..0x1_0000usize)
        .step_by(4)
        .filter(|&h| may_be_socket(h))
        .filter(|&h| option(h, SO_TYPE) == Some(SOCK_DGRAM))
        .filter_map(|h| option(h, SO_RCVBUF))
        .collect()
}

/// Whether the tests run on GitHub's runners, which set `CI`.
fn on_ci() -> bool {
    std::env::var_os("CI").is_some()
}

#[cfg(not(windows))]
fn udp_receive_buffers() -> Vec<i32> {
    Vec::new()
}

#[tokio::test(flavor = "multi_thread")]
async fn vp9_reaches_the_application_encoded() {
    let Received {
        units,
        udp_receive_buffers,
    } = loopback("video/VP9", "profile-id=0").await;
    assert!(units.iter().all(|(c, _, _)| *c == EncodedVideoCodec::VP9));
    assert!(units[0].1, "the first access unit is not a keyframe");
    for (_, _, data) in &units {
        assert_eq!(vp9_profile(data), Some(0), "not VP9 profile 0");
    }
    // The receiver's video socket must have the enlarged buffer: Windows' 64 KB default drops
    // packets silently on bursts.
    if cfg!(windows) && !on_ci() {
        println!("UDP receive buffers of the process: {udp_receive_buffers:?}");
        let largest = udp_receive_buffers.iter().copied().max().unwrap_or(0);
        assert!(
            largest >= qdwc_core::VIDEO_RECEIVE_BUFFER_BYTES as i32,
            "no UDP socket has the video receive buffer: {udp_receive_buffers:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn av1_reaches_the_application_encoded() {
    let units = loopback("video/AV1", "").await.units;
    assert!(units.iter().all(|(c, _, _)| *c == EncodedVideoCodec::AV1));
    assert!(units[0].1, "the first access unit is not a keyframe");
    assert_eq!(
        av1_seq_profile(&units[0].2),
        Some(0),
        "no AV1 Main sequence header"
    );
}
