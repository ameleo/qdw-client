// SPDX-License-Identifier: GPL-3.0-only

//! The client's signalling against a stand-in for qemu-dbus-webrtc: a WebSocket server speaking
//! `qdw.v1` like the real one (wait for Hello, check the codec, offer, take the answer, trickle
//! candidates both ways), with libwebrtc sending AV1 in place of the server's own stack. The
//! client must end up receiving the video still encoded.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::{SinkExt, StreamExt};
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::video_frame::EncodedVideoCodec;
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_stream::native::NativeVideoStream;
use qdw_protocol::Message as _;
use qdw_protocol::v1::{
    ClientMessage, Error as WireError, IceCandidate as WireIce, ServerMessage,
    SessionDescription as WireSdp, client_message, server_message,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

async fn send(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    message: server_message::Message,
) -> Result<()> {
    let bytes = ServerMessage {
        message: Some(message),
    }
    .encode_to_vec();
    ws.send(WsMessage::Binary(bytes.into())).await?;
    Ok(())
}

/// One viewer of the stand-in server, which only sends `codec` (`video/AV1`, ...).
async fn serve_one(listener: TcpListener, codec: &'static str) -> Result<()> {
    let (tcp, _) = listener.accept().await?;
    let mut ws = tokio_tungstenite::accept_async(tcp).await?;

    let first = ws.next().await.context("no hello")??;
    let Some(client_message::Message::Hello(hello)) =
        ClientMessage::decode(first.into_data().as_ref())?.message
    else {
        bail!("the first message is not a hello");
    };
    // Each codec comes with its format parameters, if any, as the server reads them.
    let mime = |c: &String| c.split(';').next().unwrap_or_default().to_string();
    if !hello
        .codecs
        .iter()
        .any(|c| mime(c).eq_ignore_ascii_case(codec))
    {
        let message = format!("this client does not decode {codec}");
        send(
            &mut ws,
            server_message::Message::Error(WireError {
                message: message.clone(),
            }),
        )
        .await?;
        bail!(message);
    }
    if hello
        .codecs
        .iter()
        .any(|c| mime(c).eq_ignore_ascii_case("video/H264"))
    {
        bail!(
            "the client offers H.264, which is dropped: {:?}",
            hello.codecs
        );
    }

    // VP9 in 4:4:4 is announced, as the server needs to send it.
    if codec.eq_ignore_ascii_case("video/VP9")
        && !hello
            .codecs
            .iter()
            .any(|c| c.split(';').any(|p| p.trim() == "profile-id=1"))
    {
        bail!(
            "the client does not announce VP9 profile 1: {:?}",
            hello.codecs
        );
    }

    let factory = PeerConnectionFactory::default();
    let pc = factory
        .create_peer_connection(RtcConfiguration::default())
        .map_err(|e| anyhow!("{e:?}"))?;
    let (ice_tx, mut ice_rx) = mpsc::unbounded_channel();
    pc.on_ice_candidate(Some(Box::new(move |c| {
        let _ = ice_tx.send(c);
    })));

    let source = NativeVideoSource::new(
        VideoResolution {
            width: WIDTH,
            height: HEIGHT,
        },
        true,
    );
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
        .collect();
    transceiver
        .set_codec_preferences(only)
        .map_err(|e| anyhow!("{e:?}"))?;

    let offer = pc
        .create_offer(OfferOptions::default())
        .await
        .map_err(|e| anyhow!("{e:?}"))?;
    pc.set_local_description(offer.clone())
        .await
        .map_err(|e| anyhow!("{e:?}"))?;
    send(
        &mut ws,
        server_message::Message::Offer(WireSdp {
            sdp: offer.to_string(),
            vm_name: "fake".into(),
            ..Default::default()
        }),
    )
    .await?;

    let capture = tokio::spawn(async move {
        let mut n = 0u32;
        loop {
            n = n.wrapping_add(1);
            let mut b = I420Buffer::new(WIDTH, HEIGHT);
            let (y, u, v) = b.data_mut();
            y.iter_mut()
                .enumerate()
                .for_each(|(i, p)| *p = (i as u32 % WIDTH) as u8 ^ n as u8);
            u.fill(128);
            v.fill(n as u8);
            source.capture_frame(&VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: 0,
                frame_metadata: None,
                buffer: b,
            });
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    });

    loop {
        tokio::select! {
            incoming = ws.next() => {
                let Some(Ok(message)) = incoming else { break };
                let WsMessage::Binary(bytes) = message else { continue };
                match ClientMessage::decode(bytes.as_ref())?.message {
                    Some(client_message::Message::Answer(WireSdp { sdp, .. })) => {
                        let answer = SessionDescription::parse(&sdp, SdpType::Answer)
                            .map_err(|e| anyhow!("{e:?}"))?;
                        pc.set_remote_description(answer).await.map_err(|e| anyhow!("{e:?}"))?;
                    }
                    Some(client_message::Message::Ice(ice)) if !ice.candidate.is_empty() => {
                        let c = IceCandidate::parse("", ice.sdp_mline_index as i32, &ice.candidate)
                            .map_err(|e| anyhow!("{e:?}"))?;
                        pc.add_ice_candidate(c).await.map_err(|e| anyhow!("{e:?}"))?;
                    }
                    _ => {}
                }
            }
            Some(c) = ice_rx.recv() => {
                let ice = WireIce {
                    candidate: c.candidate(),
                    sdp_mline_index: c.sdp_mline_index() as u32,
                };
                send(&mut ws, server_message::Message::Ice(ice)).await?;
            }
        }
    }
    capture.abort();
    pc.close();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_client_negotiates_and_receives_av1() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let server = tokio::spawn(serve_one(listener, "video/AV1"));

    let mut session = qdwc_core::signalling::connect(
        &url,
        &[EncodedVideoCodec::AV1, EncodedVideoCodec::VP9],
        &[],
    )
    .await
    .expect("connect");
    let (_, track) = tokio::time::timeout(Duration::from_secs(10), session.tracks.recv())
        .await
        .expect("no video track within 10 s")
        .expect("track channel closed");
    assert_eq!(
        session.offer.borrow().as_ref().map(|o| o.vm_name.as_str()),
        Some("fake"),
        "the VM's name from the offer"
    );
    let mut stream = NativeVideoStream::new(track);
    for i in 0..10 {
        let frame = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("no frame within 10 s")
            .expect("stream ended");
        let unit = frame
            .buffer
            .as_native()
            .and_then(|n| n.encoded())
            .expect("AV1 was decoded instead of passed through");
        assert_eq!(unit.codec, EncodedVideoCodec::AV1);
        if i == 0 {
            assert!(unit.keyframe, "the first frame is not a keyframe");
        }
    }
    drop(session);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_refusal_reaches_the_client() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    // No client decodes this codec.
    let server = tokio::spawn(serve_one(listener, "video/nothing"));

    let mut session = qdwc_core::signalling::connect(&url, &[EncodedVideoCodec::AV1], &[])
        .await
        .expect("connect");
    let ended = tokio::time::timeout(Duration::from_secs(10), &mut session.signalling)
        .await
        .expect("the session did not end")
        .expect("signalling task");
    let error = ended.expect_err("the session ended without the server's error");
    assert!(
        format!("{error:#}").contains("does not decode video/nothing"),
        "{error:#}"
    );
    let _ = server.await;
}
