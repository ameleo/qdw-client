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

#include "livekit/passthrough_video_decoder.h"

#include <optional>
#include <string>
#include <utility>

#include "absl/strings/match.h"
#include "api/video/encoded_image.h"
#include "api/video/video_frame.h"
#include "api/video_codecs/h264_profile_level_id.h"
#include "api/video_codecs/sdp_video_format.h"
#include "media/base/media_constants.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"

namespace livekit {

namespace {

webrtc::SdpVideoFormat H264Format(webrtc::H264Profile profile,
                                  const char* packetization_mode) {
  const std::optional<std::string> profile_level_id =
      webrtc::H264ProfileLevelIdToString(
          webrtc::H264ProfileLevelId(profile, webrtc::H264Level::kLevel5_2));
  return webrtc::SdpVideoFormat(
      webrtc::kH264CodecName,
      {{webrtc::kH264FmtpProfileLevelId, *profile_level_id},
       {webrtc::kH264FmtpLevelAsymmetryAllowed, "1"},
       {webrtc::kH264FmtpPacketizationMode, packetization_mode}});
}

webrtc::SdpVideoFormat H265Format(const char* profile_id) {
  // Level 6.2 is the highest: the answer is clamped to what the offer asks
  // for, and the application decoder is not bound by a level anyway.
  return webrtc::SdpVideoFormat(webrtc::kH265CodecName,
                                {{webrtc::kH265FmtpProfileId, profile_id},
                                 {webrtc::kH265FmtpTierFlag, "0"},
                                 {webrtc::kH265FmtpLevelId, "186"},
                                 {webrtc::kH265FmtpTxMode, "SRST"}});
}

std::optional<EncodedVideoCodec> CodecOf(const webrtc::SdpVideoFormat& format) {
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName))
    return EncodedVideoCodec::kH264;
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH265CodecName))
    return EncodedVideoCodec::kH265;
  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp8CodecName))
    return EncodedVideoCodec::kVP8;
  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp9CodecName))
    return EncodedVideoCodec::kVP9;
  if (absl::EqualsIgnoreCase(format.name, webrtc::kAv1CodecName))
    return EncodedVideoCodec::kAV1;
  return std::nullopt;
}

}  // namespace

PassthroughVideoDecoder::PassthroughVideoDecoder(
    EncodedVideoCodec codec,
    std::unique_ptr<webrtc::VideoDecoder> software)
    : codec_(codec),
      keyframe_request_flag_(std::make_shared<std::atomic<bool>>(false)),
      software_flag_(std::make_shared<std::atomic<bool>>(false)),
      software_(std::move(software)) {}

bool PassthroughVideoDecoder::Configure(const Settings& settings) {
  // Settings::max_render_resolution is a guess (320x180 by default), not the
  // stream's size: the buffer reports 0x0 until a frame carries its size, and
  // the application reads the real one from the bitstream. They are kept for
  // the software decoder.
  settings_ = settings;
  return true;
}

int32_t PassthroughVideoDecoder::Decode(const webrtc::EncodedImage& input_image,
                                        int64_t render_time_ms) {
  if (!callback_)
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  if (!input_image.data() || input_image.size() == 0)
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;

  const bool keyframe =
      input_image._frameType == webrtc::VideoFrameType::kVideoFrameKey;

  // The application cannot decode this stream: libwebrtc's software decoder
  // takes it from the next keyframe, and hands over decoded pictures.
  if (software_ && software_flag_->load(std::memory_order_relaxed)) {
    if (!software_ready_) {
      if (!settings_ || !software_->Configure(*settings_)) {
        RTC_LOG(LS_ERROR) << "Pass-through decoder: no software decoder";
        software_flag_->store(false, std::memory_order_relaxed);
        return WEBRTC_VIDEO_CODEC_ERROR;
      }
      software_->RegisterDecodeCompleteCallback(callback_);
      software_ready_ = true;
      RTC_LOG(LS_INFO) << "Pass-through decoder: software decoding asked by "
                          "the application";
    }
    if (!software_started_) {
      // A refused delta makes libwebrtc ask the sender for a keyframe.
      if (!keyframe)
        return WEBRTC_VIDEO_CODEC_ERROR;
      software_started_ = true;
    }
    return software_->Decode(input_image, render_time_ms);
  }

  // The application failed to decode an earlier frame: refuse this one so
  // libwebrtc asks the sender for a keyframe. A keyframe is what was asked
  // for, so it goes through.
  if (!keyframe &&
      keyframe_request_flag_->exchange(false, std::memory_order_relaxed)) {
    RTC_LOG(LS_INFO) << "Pass-through decoder: keyframe requested by the "
                        "application";
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  if (keyframe)
    keyframe_request_flag_->store(false, std::memory_order_relaxed);

  if (input_image._encodedWidth > 0 && input_image._encodedHeight > 0) {
    width_ = static_cast<int>(input_image._encodedWidth);
    height_ = static_cast<int>(input_image._encodedHeight);
  }

  // The jitter buffer reuses its storage once Decode() returns: the sinks run
  // later, on another thread, so they get their own copy.
  auto payload =
      webrtc::EncodedImageBuffer::Create(input_image.data(), input_image.size());
  auto buffer = webrtc::make_ref_counted<EncodedVideoFrameBuffer>(
      width_, height_, codec_,
      keyframe ? EncodedFrameType::kKey : EncodedFrameType::kDelta,
      std::move(payload), keyframe_request_flag_, nullptr, software_flag_);

  webrtc::VideoFrame::Builder builder;
  builder.set_video_frame_buffer(buffer)
      .set_rtp_timestamp(input_image.RtpTimestamp());
  if (input_image.ColorSpace())
    builder.set_color_space(*input_image.ColorSpace());
  webrtc::VideoFrame frame = builder.build();

  callback_->Decoded(frame, std::nullopt, std::nullopt);
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t PassthroughVideoDecoder::RegisterDecodeCompleteCallback(
    webrtc::DecodedImageCallback* callback) {
  callback_ = callback;
  if (software_ready_)
    software_->RegisterDecodeCompleteCallback(callback);
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t PassthroughVideoDecoder::Release() {
  callback_ = nullptr;
  if (software_ready_) {
    software_->Release();
    software_ready_ = false;
    software_started_ = false;
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

webrtc::VideoDecoder::DecoderInfo PassthroughVideoDecoder::GetDecoderInfo()
    const {
  DecoderInfo info;
  info.implementation_name = ImplementationName();
  // The application decodes in hardware where it can; reporting software
  // would make libwebrtc pick conservative defaults for no reason.
  info.is_hardware_accelerated = true;
  return info;
}

const char* PassthroughVideoDecoder::ImplementationName() const {
  return "Passthrough";
}

PassthroughVideoDecoderFactory::PassthroughVideoDecoderFactory(
    uint32_t codecs,
    std::unique_ptr<webrtc::VideoDecoderFactory> fallback)
    : codecs_(codecs), fallback_(std::move(fallback)) {
  // The 4:4:4 profile of each codec comes first: the answer keeps the order
  // of this list, which states our preference to the sender. The sender still
  // decides. VP9 profiles 2 and 3 (10 and 12 bits) are not offered: their
  // pictures (I010, I410) cannot be drawn by the application.
  if (codecs_ & PassthroughCodecBit(EncodedVideoCodec::kVP9)) {
    passthrough_formats_.push_back(webrtc::SdpVideoFormat::VP9Profile1());
    passthrough_formats_.push_back(webrtc::SdpVideoFormat::VP9Profile0());
  }
  if (codecs_ & PassthroughCodecBit(EncodedVideoCodec::kAV1)) {
    passthrough_formats_.push_back(webrtc::SdpVideoFormat::AV1Profile1());
    passthrough_formats_.push_back(webrtc::SdpVideoFormat::AV1Profile0());
  }
  if (codecs_ & PassthroughCodecBit(EncodedVideoCodec::kVP8))
    passthrough_formats_.push_back(webrtc::SdpVideoFormat::VP8());
  // HEVC Main, and the range extensions (4:4:4) when the application decodes
  // them: libwebrtc has no HEVC decoder to fall back on. Main 10 is left out,
  // its pictures (P010) cannot be drawn by the application.
  if (codecs_ & PassthroughCodecBit(EncodedVideoCodec::kH265)) {
    if (codecs_ & PassthroughFullChromaBit(EncodedVideoCodec::kH265))
      passthrough_formats_.push_back(H265Format("4"));  // Range Extensions
    passthrough_formats_.push_back(H265Format("1"));    // Main
  }
  if (!(codecs_ & PassthroughCodecBit(EncodedVideoCodec::kH264)))
    return;
  for (const char* mode : {"1", "0"}) {
    passthrough_formats_.push_back(
        H264Format(webrtc::H264Profile::kProfilePredictiveHigh444, mode));
    passthrough_formats_.push_back(
        H264Format(webrtc::H264Profile::kProfileHigh, mode));
    passthrough_formats_.push_back(
        H264Format(webrtc::H264Profile::kProfileMain, mode));
    passthrough_formats_.push_back(
        H264Format(webrtc::H264Profile::kProfileConstrainedBaseline, mode));
    passthrough_formats_.push_back(
        H264Format(webrtc::H264Profile::kProfileBaseline, mode));
  }
}

std::optional<EncodedVideoCodec>
PassthroughVideoDecoderFactory::PassthroughCodec(
    const webrtc::SdpVideoFormat& format) const {
  const auto codec = CodecOf(format);
  if (codec && (codecs_ & PassthroughCodecBit(*codec)))
    return codec;
  return std::nullopt;
}

std::vector<webrtc::SdpVideoFormat>
PassthroughVideoDecoderFactory::GetSupportedFormats() const {
  std::vector<webrtc::SdpVideoFormat> formats = passthrough_formats_;
  if (fallback_) {
    for (const auto& format : fallback_->GetSupportedFormats()) {
      if (!PassthroughCodec(format))
        formats.push_back(format);
    }
  }
  return formats;
}

webrtc::VideoDecoderFactory::CodecSupport
PassthroughVideoDecoderFactory::QueryCodecSupport(
    const webrtc::SdpVideoFormat& format,
    bool reference_scaling) const {
  if (const auto codec = PassthroughCodec(format)) {
    // Spatial layers that reference each other (reference scaling) only
    // exist in VP9 and AV1; the pass-through decoder forwards them as is.
    const bool scaling_ok = !reference_scaling ||
                            *codec == EncodedVideoCodec::kVP9 ||
                            *codec == EncodedVideoCodec::kAV1;
    return {/*is_supported=*/scaling_ok &&
                format.IsCodecInList(passthrough_formats_),
            /*is_power_efficient=*/true};
  }
  if (fallback_)
    return fallback_->QueryCodecSupport(format, reference_scaling);
  return {/*is_supported=*/false, /*is_power_efficient=*/false};
}

std::unique_ptr<webrtc::VideoDecoder> PassthroughVideoDecoderFactory::Create(
    const webrtc::Environment& env,
    const webrtc::SdpVideoFormat& format) {
  if (const auto codec = PassthroughCodec(format)) {
    RTC_LOG(LS_INFO) << "Pass-through decoder for " << format.ToString();
    return std::make_unique<PassthroughVideoDecoder>(
        *codec, fallback_ ? fallback_->Create(env, format) : nullptr);
  }
  if (fallback_)
    return fallback_->Create(env, format);
  return nullptr;
}

}  // namespace livekit
