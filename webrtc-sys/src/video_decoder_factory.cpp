/*
 * Copyright 2025 LiveKit, Inc.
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

#include "livekit/video_decoder_factory.h"

#include <modules/video_coding/codecs/av1/av1_svc_config.h>
#include "api/environment/environment.h"
#include "api/video_codecs/av1_profile.h"
#include "api/video_codecs/sdp_video_format.h"
#include "livekit/objc_video_factory.h"
#include "media/base/media_constants.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/codecs/vp8/include/vp8.h"
#include "modules/video_coding/codecs/vp9/include/vp9.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"

#if defined(RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY)
#include "modules/video_coding/codecs/av1/dav1d_decoder.h"  // nogncheck
#endif

#ifdef WEBRTC_ANDROID
#include "livekit/android.h"
#endif

#if defined(USE_NVIDIA_VIDEO_CODEC)
#include "nvidia/nvidia_decoder_factory.h"
#endif

#if defined(LIVEKIT_LINUX_VAAPI_DECODER)
#include "vaapi/h264_decoder.h"
#endif

namespace livekit_ffi {

namespace {

std::unique_ptr<webrtc::VideoDecoder> CreateSoftwareDecoder(
    const webrtc::Environment& env, const webrtc::SdpVideoFormat& format) {
  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp8CodecName))
    return webrtc::CreateVp8Decoder(env);
  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp9CodecName))
    return webrtc::VP9Decoder::Create();
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName))
    return webrtc::H264Decoder::Create();
#if defined(RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY)
  if (absl::EqualsIgnoreCase(format.name, webrtc::kAv1CodecName))
    return webrtc::CreateDav1dDecoder();
#endif
  return nullptr;
}

class FallbackVideoDecoder final : public webrtc::VideoDecoder {
 public:
  FallbackVideoDecoder(std::unique_ptr<webrtc::VideoDecoder> hw,
                       std::unique_ptr<webrtc::VideoDecoder> sw)
      : hw_(std::move(hw)), sw_(std::move(sw)), active_(hw_.get()) {}

  bool Configure(const Settings& settings) override {
    settings_ = settings;
    if (hw_ && hw_->Configure(settings)) {
      active_ = hw_.get();
      if (callback_) {
        active_->RegisterDecodeCompleteCallback(callback_);
      }
      return true;
    }
    RTC_LOG(LS_WARNING)
        << "Hardware VideoDecoder Configure failed; falling back to software";
    return ActivateSoftware();
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return active_ ? active_->RegisterDecodeCompleteCallback(callback)
                   : WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Decode(const webrtc::EncodedImage& input_image,
                 bool missing_frames,
                 int64_t render_time_ms) override {
    if (!active_) {
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    }
    const int32_t ret =
        active_->Decode(input_image, missing_frames, render_time_ms);
    if (active_ == hw_.get() &&
        (ret == WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE ||
         ret == WEBRTC_VIDEO_CODEC_UNINITIALIZED) &&
        ActivateSoftware()) {
      if (input_image._frameType == webrtc::VideoFrameType::kVideoFrameKey) {
        return active_->Decode(input_image, missing_frames, render_time_ms);
      }
      // Ask WebRTC for a fresh keyframe now that software decode is active.
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    return ret;
  }

  int32_t Release() override {
    int32_t ret = WEBRTC_VIDEO_CODEC_OK;
    if (hw_) {
      ret = hw_->Release();
    }
    if (sw_) {
      const int32_t sw_ret = sw_->Release();
      if (ret == WEBRTC_VIDEO_CODEC_OK) {
        ret = sw_ret;
      }
    }
    return ret;
  }

  DecoderInfo GetDecoderInfo() const override {
    if (active_) {
      return active_->GetDecoderInfo();
    }
    return hw_ ? hw_->GetDecoderInfo() : sw_->GetDecoderInfo();
  }

 private:
  bool ActivateSoftware() {
    if (!sw_) {
      return false;
    }
    if (hw_) {
      hw_->Release();
      hw_.reset();
    }
    if (!sw_->Configure(settings_)) {
      active_ = nullptr;
      return false;
    }
    if (callback_) {
      sw_->RegisterDecodeCompleteCallback(callback_);
    }
    active_ = sw_.get();
    return true;
  }

  std::unique_ptr<webrtc::VideoDecoder> hw_;
  std::unique_ptr<webrtc::VideoDecoder> sw_;
  webrtc::VideoDecoder* active_ = nullptr;
  webrtc::DecodedImageCallback* callback_ = nullptr;
  Settings settings_;
};

std::unique_ptr<webrtc::VideoDecoder> WrapWithSoftwareFallback(
    const webrtc::Environment& env,
    const webrtc::SdpVideoFormat& format,
    std::unique_ptr<webrtc::VideoDecoder> hw) {
  if (!hw) {
    return nullptr;
  }
  auto sw = CreateSoftwareDecoder(env, format);
  if (!sw) {
    return hw;
  }
  return std::make_unique<FallbackVideoDecoder>(std::move(hw), std::move(sw));
}

}  // namespace

VideoDecoderFactory::VideoDecoderFactory() {
#ifdef __APPLE__
  factories_.push_back(livekit_ffi::CreateObjCVideoDecoderFactory());
#endif

#ifdef WEBRTC_ANDROID
  factories_.push_back(CreateAndroidVideoDecoderFactory());
#endif

#if defined(USE_NVIDIA_VIDEO_CODEC)
  if (webrtc::NvidiaVideoDecoderFactory::IsSupported()) {
    factories_.push_back(std::make_unique<webrtc::NvidiaVideoDecoderFactory>());
  }
#endif
}

std::vector<webrtc::SdpVideoFormat> VideoDecoderFactory::GetSupportedFormats()
    const {
  std::vector<webrtc::SdpVideoFormat> formats;

  for (const auto& factory : factories_) {
    auto supported_formats = factory->GetSupportedFormats();
    formats.insert(formats.end(), supported_formats.begin(),
                   supported_formats.end());
  }

  formats.push_back(webrtc::SdpVideoFormat(webrtc::kVp8CodecName));
  for (const webrtc::SdpVideoFormat& format :
       webrtc::SupportedVP9DecoderCodecs())
    formats.push_back(format);
  for (const webrtc::SdpVideoFormat& h264_format :
       webrtc::SupportedH264DecoderCodecs())
    formats.push_back(h264_format);

  formats.push_back(webrtc::SdpVideoFormat(
      webrtc::SdpVideoFormat::AV1Profile0(),
      webrtc::LibaomAv1EncoderSupportedScalabilityModes()));
  return formats;
}

VideoDecoderFactory::CodecSupport VideoDecoderFactory::QueryCodecSupport(
    const webrtc::SdpVideoFormat& format,
    bool reference_scaling) const {
  if (reference_scaling) {
    webrtc::VideoCodecType codec =
        webrtc::PayloadStringToCodecType(format.name);
    if (codec != webrtc::kVideoCodecVP9 && codec != webrtc::kVideoCodecAV1) {
      return {/*is_supported=*/false, /*is_power_efficient=*/false};
    }
  }

  CodecSupport codec_support;
  codec_support.is_supported = format.IsCodecInList(GetSupportedFormats());
  return codec_support;
}

std::unique_ptr<webrtc::VideoDecoder> VideoDecoderFactory::Create(
    const webrtc::Environment& env, const webrtc::SdpVideoFormat& format) {
  for (const auto& factory : factories_) {
    for (const auto& supported_format : factory->GetSupportedFormats()) {
      if (supported_format.IsSameCodec(format)) {
        if (auto hw = factory->Create(env, format)) {
          return WrapWithSoftwareFallback(env, format, std::move(hw));
        }
      }
    }
  }

  // IsSameCodec treats H.264 packetization-modes as distinct codecs, so when
  // the SFU sends mode=0 but the platform factory only advertises mode=1 the
  // strict match above fails. Retry with the factory's packetization-mode so
  // only that parameter is relaxed while the profile-level-id check is kept.
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName)) {
    for (const auto& factory : factories_) {
      for (const auto& sf : factory->GetSupportedFormats()) {
        if (!absl::EqualsIgnoreCase(sf.name, webrtc::kH264CodecName))
          continue;
        auto adjusted = format;
        auto it = sf.parameters.find("packetization-mode");
        if (it != sf.parameters.end())
          adjusted.parameters["packetization-mode"] = it->second;
        else
          adjusted.parameters.erase("packetization-mode");
        if (sf.IsSameCodec(adjusted)) {
          if (auto hw = factory->Create(env, adjusted)) {
            return WrapWithSoftwareFallback(env, format, std::move(hw));
          }
        }
      }
    }
  }

  if (auto sw = CreateSoftwareDecoder(env, format)) {
#if defined(LIVEKIT_LINUX_VAAPI_DECODER)
    // Preserve platform decoder priority and never try VAAPI without a
    // software decoder ready to replay a keyframe on failure.
    if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName) &&
        VaapiDecodeEnabled()) {
      if (auto hw = CreateVaapiH264Decoder()) {
        return std::make_unique<FallbackVideoDecoder>(std::move(hw),
                                                      std::move(sw));
      }
    }
#endif
    return sw;
  }

  RTC_LOG(LS_ERROR) << "No VideoDecoder found for " << format.name;
  return nullptr;
}

}  // namespace livekit_ffi
