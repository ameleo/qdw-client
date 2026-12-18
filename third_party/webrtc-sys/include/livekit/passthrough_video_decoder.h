/*
 * Copyright 2026 Ameleo.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#pragma once

#include <atomic>
#include <cstdint>
#include <memory>
#include <optional>
#include <vector>

#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_decoder_factory.h"
#include "livekit/encoded_video_frame_buffer.h"

namespace livekit {

// Receive-side mirror of PassthroughVideoEncoder: libwebrtc still runs the
// whole receive path (jitter buffer, NACK, RTX, FEC, frame assembly), but
// instead of decoding, every complete access unit is handed to the sinks as
// an EncodedVideoFrameBuffer. The application decodes it with the decoder of
// its choice (hardware, zero-copy, any chroma format).
//
// Keyframe requests travel back through the buffer: when the application
// cannot decode a frame it calls request_keyframe() on it, and the next
// Decode() call fails, which makes libwebrtc send a PLI.
class PassthroughVideoDecoder : public webrtc::VideoDecoder {
 public:
  // `software` is libwebrtc's own decoder for the codec, used once the
  // application asks for it (see EncodedVideoFrameBuffer::decode_in_software);
  // null if there is none.
  PassthroughVideoDecoder(EncodedVideoCodec codec,
                          std::unique_ptr<webrtc::VideoDecoder> software);

  bool Configure(const Settings& settings) override;
  int32_t Decode(const webrtc::EncodedImage& input_image,
                 int64_t render_time_ms) override;
  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override;
  int32_t Release() override;
  DecoderInfo GetDecoderInfo() const override;
  const char* ImplementationName() const override;

 private:
  const EncodedVideoCodec codec_;
  webrtc::DecodedImageCallback* callback_ = nullptr;
  std::shared_ptr<std::atomic<bool>> keyframe_request_flag_;
  // Set by the application: decode in software from the next keyframe.
  std::shared_ptr<std::atomic<bool>> software_flag_;
  std::unique_ptr<webrtc::VideoDecoder> software_;
  std::optional<Settings> settings_;
  // The software decoder is configured, then has had its first keyframe.
  bool software_ready_ = false;
  bool software_started_ = false;
  // The encoded size is only signalled on keyframes; delta frames reuse it.
  int width_ = 0;
  int height_ = 0;
};

// Bit of `codecs` in PassthroughVideoDecoderFactory for each codec.
constexpr uint32_t PassthroughCodecBit(EncodedVideoCodec codec) {
  return 1u << static_cast<uint32_t>(codec);
}

// Bit of `codecs` saying the application decodes the 4:4:4 profile of a
// pass-through codec itself: HEVC's range extensions are advertised only then.
constexpr uint32_t PassthroughFullChromaBit(EncodedVideoCodec codec) {
  return 1u << (16 + static_cast<uint32_t>(codec));
}

// Advertises the codecs selected by `codecs` (a PassthroughCodecBit mask, with
// PassthroughFullChromaBit flags) with pass-through decoders, and delegates
// every other codec to `fallback`. The application picks the mask
// from what it can decode in hardware, and leaves the rest to libwebrtc's own
// software decoders.
class PassthroughVideoDecoderFactory : public webrtc::VideoDecoderFactory {
 public:
  PassthroughVideoDecoderFactory(
      uint32_t codecs,
      std::unique_ptr<webrtc::VideoDecoderFactory> fallback);

  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override;
  CodecSupport QueryCodecSupport(const webrtc::SdpVideoFormat& format,
                                 bool reference_scaling) const override;
  std::unique_ptr<webrtc::VideoDecoder> Create(
      const webrtc::Environment& env,
      const webrtc::SdpVideoFormat& format) override;

 private:
  std::optional<EncodedVideoCodec> PassthroughCodec(
      const webrtc::SdpVideoFormat& format) const;

  const uint32_t codecs_;
  std::vector<webrtc::SdpVideoFormat> passthrough_formats_;
  std::unique_ptr<webrtc::VideoDecoderFactory> fallback_;
};

}  // namespace livekit
