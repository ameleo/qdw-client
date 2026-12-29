# Third-party crates

| Directory | Upstream | Version | License |
|---|---|---|---|
| `webrtc-sys` | [livekit/rust-sdks](https://github.com/livekit/rust-sdks), crate `webrtc-sys` | 0.3.53 | Apache-2.0 |
| `libwebrtc` | [livekit/rust-sdks](https://github.com/livekit/rust-sdks), crate `libwebrtc` | 0.4.0 | Apache-2.0 |

Both are copied from the published crates and replace them through `[patch.crates-io]` in the
workspace `Cargo.toml`. The Apache License 2.0 text is in [LICENSE-APACHE-2.0](LICENSE-APACHE-2.0).

## Changes from upstream

The first commit that adds a directory holds the crate unmodified, but for the NVIDIA files left
out (see below); every change after it is ours and is listed here. Each upstream file we changed also says so in its licence header ("Modified by
Ameleo"), as section 4(b) of the Apache License asks; the files we added carry our own copyright.

### Pass-through video decoding (`webrtc-sys`, `libwebrtc`)

The receive-side mirror of LiveKit's pre-encoded publishing: libwebrtc keeps the whole receive
path (jitter buffer, NACK, RTX, FEC, frame assembly) but hands every complete access unit of the
selected codecs to the video sinks instead of decoding it, so the application decodes with the
decoder of its choice (hardware, zero-copy, 4:4:4). Codecs left out keep libwebrtc's decoders.

- `webrtc-sys/include/livekit/passthrough_video_decoder.h`, `src/passthrough_video_decoder.cpp`
  (new): `PassthroughVideoDecoder` wraps each access unit in an `EncodedVideoFrameBuffer`;
  `PassthroughVideoDecoderFactory` advertises the profiles of the selected codecs the
  application can show (VP9 0 and 1, AV1 Main and High, H.265 Main, and its Range Extensions only
  with the application's `PassthroughFullChromaBit` flag, H.264 up to High 4:4:4 Predictive, which
  the client itself does not select: only the `codecs` example passes it through) and
  delegates other codecs to LiveKit's factory. The 4:4:4 profiles come first, as a preference.
  VP9 2 and 3 and H.265 Main 10 are left out: their 10-bit pictures cannot be drawn. A keyframe request from the
  application makes the next delta frame fail, so libwebrtc sends a PLI. Each decoder also holds
  libwebrtc's software decoder for its codec: when the application asks for it (a stream its
  hardware cannot decode, such as 4:4:4), the stream goes to that decoder from the next keyframe
  and arrives decoded.
- `webrtc-sys` `EncodedVideoFrameBuffer`: a shared flag and `decode_in_software()`, as for
  keyframe requests.
- `webrtc-sys/build.rs`: compiles the new source.
- `webrtc-sys` `PeerConnectionFactory`: a `passthrough_video_codecs` mask constructor argument,
  the codecs in its low 16 bits and their full-chroma flags 16 bits higher.
- `webrtc-sys` `video_frame_buffer`: `native_buffer_encoded_codec`, `_is_keyframe`, `_data`,
  `native_buffer_request_keyframe` and `native_buffer_decode_in_software`.
- `libwebrtc`: `NativeBuffer::encoded` returning an `EncodedAccessUnit`,
  `NativeBuffer::request_keyframe` and `NativeBuffer::decode_in_software`.

### Transceiver direction and track removal (`webrtc-sys`, `libwebrtc`)

- `RtpTransceiver::set_direction`, over `webrtc-sys`'s existing binding: the client sends its
  cameras on transceivers the server's offer made receive-only, set to send before answering.
- `webrtc-sys` `RtpSender::set_track`: no track (`set_track(None)`) gives libwebrtc `nullptr`
  instead of dereferencing it, which crashed when a camera stopped.

### Log sink severity (`webrtc-sys`, `libwebrtc`)

LiveKit's log sink took every libwebrtc message, verbose included, and the application dropped
them as debug messages it did not read. At the verbose level libwebrtc formats every message
anyway, and dcsctp writes each SCTP packet as hexadecimal text: on a data channel moving 6 MB/s
the network thread spent most of a core on it, which capped the channel.

- `webrtc-sys` `LogSink` and `new_log_sink`: a lowest severity, the sink not registered at all
  with `None`.
- `libwebrtc`: the sink asks for verbose messages only when the `libwebrtc` debug log is read,
  for none otherwise, checked again each time a factory is made. A test makes and drops sinks of
  both severities around factories, and checks what each hears.

### Video receive buffer (`webrtc-sys`, `libwebrtc`)

A desktop frame in motion arrives as a burst of up to a megabyte in a few milliseconds; a socket
buffer that cannot hold it makes Windows drop packets silently. The factory takes the size of the
video RTP receive buffer and sets libwebrtc's `WebRTC-ReceiveBufferSize` field trial with it.

- `webrtc-sys` `PeerConnectionFactory`: a `video_receive_buffer_bytes` constructor argument,
  `ReceiveBufferFieldTrials`, and `create_peer_connection_factory_with_receiver_options`
  (replacing `_with_decoding_options`).
- `libwebrtc`: `ReceiverOptions` (pass-through codecs, those decoded in 4:4:4, receive buffer) and
  `PeerConnectionFactory::with_receiver_options` (replacing `with_decoding_options`).

### Video packet buffer (`webrtc-sys`, `libwebrtc`)

libwebrtc assembles video frames from at most 2048 RTP packets. A keyframe of a detailed desktop
needs more (2.3 MB, about 2100 packets, for 3440x1440 in AV1): libwebrtc clears its buffer and asks
for a keyframe, as large, forever, and the screen stays frozen. The factory takes the size of that
buffer and sets libwebrtc's `WebRTC-PacketBufferMaxSize` field trial with it (a power of 2, or
libwebrtc keeps its default).

- `webrtc-sys` `PeerConnectionFactory`: a `video_packet_buffer_packets` constructor argument and
  `PacketBufferFieldTrials`.
- `libwebrtc`: `ReceiverOptions::video_packet_buffer_packets`.

### NVIDIA codecs removed (`webrtc-sys`)

`src/nvidia`, its loader stubs and their part of `build.rs` are removed: they were built on Linux
with CUDA only, and some of those files are under NVIDIA's EULA, which the GPL does not allow.
