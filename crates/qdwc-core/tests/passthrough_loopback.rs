// SPDX-License-Identifier: GPL-3.0-only

//! End-to-end check of the pass-through decoder, without a server: two peer connections in one
//! process. The sender encodes with libwebrtc's own encoders (libvpx, libaom); the receiver hands
//! the codec to the application undecoded. Each test checks that the access units arrive encoded,
//! start with a keyframe, and carry the profile we negotiated, read from the bitstream itself.

use std::time::Duration;

use futures::StreamExt;
use libwebrtc::peer_connection::TrackEvent;
use libwebrtc::peer_connection_factory::ReceiverOptions;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::rtp_sender::VideoEncoderBackend;
use libwebrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame};
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_stream::native::NativeVideoStream;
use qdwc_core::bitstream::{av1_max_frame_size, av1_seq_profile, vp9_profile};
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

/// Offers from `sender`, answers from `receiver`.
async fn negotiate(sender: &PeerConnection, receiver: &PeerConnection) {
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

    negotiate(&sender, &receiver).await;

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

/// More than libwebrtc's default packet buffer holds (2048 RTP packets of some 1200 bytes): a
/// keyframe of a detailed 3440x1440 desktop is 2.3 MB in AV1.
const BIG_KEYFRAME_BYTES: usize = 3_000_000;

/// An AV1 keyframe of [`BIG_KEYFRAME_BYTES`]: a sequence header (Main profile, 3440x1440), then a
/// frame OBU whose content nobody reads, since the receiver passes it through undecoded.
fn big_av1_keyframe() -> Vec<u8> {
    let mut bits = Vec::new();
    let mut put = |value: u32, n: u32| bits.extend((0..n).rev().map(|i| value >> i & 1 == 1));
    put(0, 3); // seq_profile
    put(0, 2); // still_picture, reduced_still_picture_header
    put(0, 2); // timing_info_present_flag, initial_display_delay_present_flag
    put(0, 5); // operating_points_cnt_minus_1
    put(0, 12); // operating_point_idc
    put(13, 5); // seq_level_idx: 5.1
    put(0, 1); // seq_tier
    put(11, 4); // frame_width_bits_minus_1
    put(10, 4); // frame_height_bits_minus_1
    put(3439, 12); // max_frame_width_minus_1
    put(1439, 11); // max_frame_height_minus_1
    put(0, 1); // frame_id_numbers_present_flag
    put(0, 3); // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    put(0, 5); // interintra, masked compound, warped motion, dual filter, order hint
    put(1, 1); // seq_choose_screen_content_tools
    put(1, 1); // seq_choose_integer_mv
    put(0, 3); // enable_superres, enable_cdef, enable_restoration
    put(0, 4); // high_bitdepth, mono_chrome, color_description_present_flag, color_range
    put(0, 2); // chroma_sample_position
    put(0, 1); // separate_uv_delta_q
    put(0, 1); // film_grain_params_present
    put(1, 1); // trailing_one_bit
    let header: Vec<u8> = bits
        .chunks(8)
        .map(|c| (0..8).fold(0, |b, i| b << 1 | u8::from(c.get(i) == Some(&true))))
        .collect();

    let leb128 = |mut n: usize| {
        let mut out = Vec::new();
        loop {
            let byte = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    };
    // OBU headers with obu_has_size_field: a sequence header (type 1), a frame (type 6).
    let mut unit = vec![1 << 3 | 0x02];
    unit.extend(leb128(header.len()));
    unit.extend(&header);
    unit.push(6 << 3 | 0x02);
    let frame_len = BIG_KEYFRAME_BYTES - unit.len() - leb128(BIG_KEYFRAME_BYTES).len();
    unit.extend(leb128(frame_len));
    unit.extend((0..frame_len).map(|i| (i * 7 % 251) as u8));
    unit
}

/// Sends [`big_av1_keyframe`] once a second, as a server does when the client asks again, and
/// returns the first access unit `recv_factory`'s receiver hands over within `within`.
async fn big_keyframe_through(
    recv_factory: PeerConnectionFactory,
    within: Duration,
) -> Option<(bool, Vec<u8>)> {
    let send_factory = PeerConnectionFactory::default();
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

    let resolution = VideoResolution {
        width: 3440,
        height: 1440,
    };
    let source = NativeVideoSource::new_encoded(resolution.clone());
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
    transceiver
        .sender()
        .set_video_encoder_backend(VideoEncoderBackend::PreEncoded);
    let av1: Vec<_> = send_factory
        .get_rtp_sender_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| c.mime_type.eq_ignore_ascii_case("video/AV1"))
        .collect();
    assert!(!av1.is_empty(), "the sender cannot send AV1");
    transceiver
        .set_codec_preferences(av1)
        .expect("set_codec_preferences");
    negotiate(&sender, &receiver).await;

    let keyframe = big_av1_keyframe();
    let capture = tokio::spawn(async move {
        loop {
            source.capture_encoded_frame(&EncodedVideoFrame {
                codec: EncodedVideoCodec::AV1,
                payload: &keyframe,
                timestamp_us: 0,
                frame_type: EncodedFrameType::Key,
                resolution: resolution.clone(),
                frame_metadata: None,
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    let track = tokio::time::timeout(Duration::from_secs(10), track_rx.recv())
        .await
        .expect("no remote track within 10 s")
        .expect("track channel closed");
    let mut stream = NativeVideoStream::new(track);
    let unit = tokio::time::timeout(within, stream.next())
        .await
        .ok()
        .map(|frame| {
            let frame = frame.expect("video stream ended");
            let unit = frame
                .buffer
                .as_native()
                .expect("the receiver decoded the frame instead of passing it through")
                .encoded()
                .expect("native buffer without an access unit");
            (unit.keyframe, unit.data.to_vec())
        });
    capture.abort();
    sender.close();
    receiver.close();
    unit
}

#[tokio::test(flavor = "multi_thread")]
async fn a_keyframe_of_more_than_2048_packets_arrives() {
    let factory = qdwc_core::peer_connection_factory(&[EncodedVideoCodec::AV1], &[]);
    let (keyframe, data) = big_keyframe_through(factory, Duration::from_secs(20))
        .await
        .expect("the big keyframe never arrived");
    assert!(keyframe, "the access unit is not a keyframe");
    assert_eq!(data.len(), BIG_KEYFRAME_BYTES);
    assert_eq!(av1_max_frame_size(&data), Some((3440, 1440)));
}

/// What [`qdwc_core::VIDEO_PACKET_BUFFER_PACKETS`] is for: with libwebrtc's own packet buffer the
/// keyframe never arrives. Should libwebrtc raise its default one day, this fails, and the
/// setting can go.
#[tokio::test(flavor = "multi_thread")]
async fn libwebrtc_s_own_packet_buffer_loses_that_keyframe() {
    let factory = PeerConnectionFactory::with_receiver_options(
        true,
        false,
        &ReceiverOptions {
            passthrough_codecs: vec![EncodedVideoCodec::AV1],
            full_chroma_codecs: vec![],
            video_receive_buffer_bytes: Some(qdwc_core::VIDEO_RECEIVE_BUFFER_BYTES),
            video_packet_buffer_packets: None,
        },
    );
    let unit = big_keyframe_through(factory, Duration::from_secs(10)).await;
    assert!(
        unit.is_none(),
        "the big keyframe arrived without the setting"
    );
}
