#include "h264_encoder_impl.h"
#include "../screen_h264.h"
#include "../screen_h264_bitstream.h"

#include <algorithm>
#include <cmath>
#include <limits>
#include <string>

#include "absl/strings/match.h"
#include "absl/types/optional.h"
#include "api/video/video_codec_constants.h"
#include "api/video_codecs/scalability_mode.h"
#include "common_video/libyuv/include/webrtc_libyuv.h"
#include "common_video/h264/h264_common.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "modules/video_coding/svc/create_scalability_structure.h"
#include "modules/video_coding/utility/simulcast_rate_allocator.h"
#include "modules/video_coding/utility/simulcast_utility.h"
#include "rtc_base/checks.h"
#include "rtc_base/logging.h"
#include "rtc_base/time_utils.h"
#include "system_wrappers/include/metrics.h"
#include "third_party/libyuv/include/libyuv/convert.h"
#include "third_party/libyuv/include/libyuv/scale.h"

namespace webrtc {

// Used by histograms. Values of entries should not be changed.
enum H264EncoderImplEvent {
  kH264EncoderEventInit = 0,
  kH264EncoderEventError = 1,
  kH264EncoderEventMax = 16,
};

VAAPIH264EncoderWrapper::VAAPIH264EncoderWrapper(const webrtc::Environment& env,
                                                 const SdpVideoFormat& format)
    : env_(env),
      encoder_(new livekit_ffi::VaapiH264EncoderWrapper()),
      packetization_mode_(
          H264EncoderSettings::Parse(format).packetization_mode),
      format_(format) {
  // profile-level-id is optional in an H.264 fmtp (RFC 6184 defaults it to
  // Baseline), and at() threw std::out_of_range out of this constructor. When
  // absent, keep the Constrained Baseline default, which GetVAProfile() maps
  // the same way as Baseline.
  const auto profile_level_it = format_.parameters.find("profile-level-id");
  if (profile_level_it != format_.parameters.end()) {
    std::optional<webrtc::H264ProfileLevelId> profile_level_id =
        webrtc::ParseH264ProfileLevelId(profile_level_it->second.c_str());
    if (profile_level_id.has_value()) {
      profile_ = profile_level_id->profile;
      level_ = profile_level_id->level;
    }
  }
}

VAProfile VAAPIH264EncoderWrapper::GetVAProfile() const {
  switch (profile_) {
    case H264Profile::kProfileConstrainedBaseline:
    case H264Profile::kProfileBaseline:
      return VAProfileH264ConstrainedBaseline;

    case H264Profile::kProfileMain:
      return VAProfileH264Main;

    case H264Profile::kProfileConstrainedHigh:
    case H264Profile::kProfileHigh:
      return VAProfileH264High;
  }
  return VAProfileNone;
}

VAAPIH264EncoderWrapper::~VAAPIH264EncoderWrapper() {
  Release();
}

void VAAPIH264EncoderWrapper::ReportInit() {
  if (has_reported_init_)
    return;
  RTC_HISTOGRAM_ENUMERATION("WebRTC.Video.H264EncoderImpl.Event",
                            kH264EncoderEventInit, kH264EncoderEventMax);
  has_reported_init_ = true;
}

void VAAPIH264EncoderWrapper::ReportError() {
  if (has_reported_error_)
    return;
  RTC_HISTOGRAM_ENUMERATION("WebRTC.Video.H264EncoderImpl.Event",
                            kH264EncoderEventError, kH264EncoderEventMax);
  has_reported_error_ = true;
}

int32_t VAAPIH264EncoderWrapper::InitEncode(
    const VideoCodec* inst,
    const VideoEncoder::Settings& settings) {
  if (!inst || inst->codecType != kVideoCodecH264 ||
      (livekit::IsScreenHighProfile(profile_) &&
       (inst->mode != VideoCodecMode::kScreensharing ||
        !livekit::ScreenHighEnabled()))) {
    ReportError();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }
  if (inst->maxFramerate == 0) {
    ReportError();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }
  if (inst->width < 1 || inst->height < 1) {
    ReportError();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  int32_t release_ret = Release();
  if (release_ret != WEBRTC_VIDEO_CODEC_OK) {
    ReportError();
    return release_ret;
  }

  codec_ = *inst;

  // Code expects simulcastStream resolutions to be correct, make sure they are
  // filled even when there are no simulcast layers.
  if (codec_.numberOfSimulcastStreams == 0) {
    codec_.simulcastStream[0].width = codec_.width;
    codec_.simulcastStream[0].height = codec_.height;
  }

  // Initialize encoded image. Default buffer size: size of unencoded data.
  const size_t new_capacity =
      CalcBufferSize(VideoType::kI420, codec_.width, codec_.height);
  encoded_image_.SetEncodedData(EncodedImageBuffer::Create(new_capacity));
  encoded_image_._encodedWidth = codec_.width;
  encoded_image_._encodedHeight = codec_.height;
  encoded_image_.set_size(0);

  configuration_.sending = false;
  configuration_.frame_dropping_on = codec_.GetFrameDropEnabled();
  configuration_.key_frame_interval = codec_.H264()->keyFrameInterval;

  configuration_.width = codec_.width;
  configuration_.height = codec_.height;

  configuration_.max_frame_rate = codec_.maxFramerate;
  configuration_.target_bps = codec_.startBitrate * 1000;
  configuration_.max_bps = codec_.maxBitrate * 1000;
  last_screen_idr_us_ = 0;

  if (!encoder_->IsInitialized()) {
    const bool screenshare = codec_.mode == VideoCodecMode::kScreensharing;
    // Match NVENC/MFT: 2-second loss-recovery bound and QP 18 floor on screen
    // shares so static screens do not spend the entire CBR budget at QP 0-5.
    int keyFrameInterval = screenshare ? 60 : 150;
    if (codec_.maxFramerate > 0) {
      keyFrameInterval =
          static_cast<int>(codec_.maxFramerate) * (screenshare ? 2 : 5);
    }
    const int minimal_qp = screenshare ? 18 : 0;
    auto va_profile = GetVAProfile();
    if (va_profile == VAProfileNone) {
      RTC_LOG(LS_ERROR) << "Unsupported H264 profile: "
                        << static_cast<int>(profile_);
      ReportError();
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    if (!encoder_->Initialize(codec_.width, codec_.height,
                              codec_.startBitrate * 1000, keyFrameInterval,
                              keyFrameInterval, 1, codec_.maxFramerate,
                              va_profile, VA_RC_CBR, minimal_qp)) {
      RTC_LOG(LS_ERROR) << "Failed to initialize VAAPI H264 encoder";
      ReportError();
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
  }

  SimulcastRateAllocator init_allocator(env_, codec_);
  VideoBitrateAllocation allocation =
      init_allocator.Allocate(VideoBitrateAllocationParameters(
          DataRate::KilobitsPerSec(codec_.startBitrate), codec_.maxFramerate));
  SetRates(RateControlParameters(allocation, codec_.maxFramerate));
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t VAAPIH264EncoderWrapper::RegisterEncodeCompleteCallback(
    EncodedImageCallback* callback) {
  encoded_image_callback_ = callback;
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t VAAPIH264EncoderWrapper::Release() {
  if (encoder_->IsInitialized()) {
    encoder_->Destroy();
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t VAAPIH264EncoderWrapper::Encode(
    const VideoFrame& input_frame,
    const std::vector<VideoFrameType>* frame_types) {
  if (!encoder_ || !encoder_->IsInitialized()) {
    ReportError();
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (!encoded_image_callback_) {
    RTC_LOG(LS_WARNING)
        << "InitEncode() has been called, but a callback function "
           "has not been set with RegisterEncodeCompleteCallback()";
    ReportError();
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }

  const bool has_frame_type = frame_types != nullptr && !frame_types->empty();
  if (has_frame_type && (*frame_types)[0] == VideoFrameType::kVideoFrameKey) {
    configuration_.key_frame_request = true;
  }

  if (!configuration_.sending) {
    return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
  }

  if (has_frame_type && (*frame_types)[0] == VideoFrameType::kEmptyFrame) {
    return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
  }

  webrtc::scoped_refptr<I420BufferInterface> frame_buffer =
      input_frame.video_frame_buffer()->ToI420();
  if (!frame_buffer) {
    RTC_LOG(LS_ERROR) << "Failed to convert "
                      << VideoFrameBufferTypeToString(
                             input_frame.video_frame_buffer()->type())
                      << " image to I420. Can't encode frame.";
    return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
  }
  RTC_CHECK(frame_buffer->type() == VideoFrameBuffer::Type::kI420 ||
            frame_buffer->type() == VideoFrameBuffer::Type::kI420A);

  RTC_DCHECK_EQ(configuration_.width, frame_buffer->width());
  RTC_DCHECK_EQ(configuration_.height, frame_buffer->height());

  const bool screenshare = codec_.mode == VideoCodecMode::kScreensharing;
  const int64_t now_us = webrtc::TimeMicros();
  const bool screen_idr_due =
      screenshare &&
      (last_screen_idr_us_ == 0 || now_us - last_screen_idr_us_ >= 2000000);
  const bool send_key_frame = configuration_.key_frame_request || screen_idr_due;
  if (send_key_frame) {
    configuration_.key_frame_request = false;
  }

  std::vector<uint8_t> output;
  if (!encoder_->Encode(frame_buffer->DataY(), frame_buffer->StrideY(),
                        frame_buffer->DataU(), frame_buffer->StrideU(),
                        frame_buffer->DataV(), frame_buffer->StrideV(),
                        send_key_frame, output) || output.empty()) {
    RTC_LOG(LS_ERROR) << "Failed to encode frame.";
    configuration_.key_frame_request = true;
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  if (livekit::IsScreenHighProfile(profile_) &&
      !livekit::CheckConstrainedHigh(output.data(), output.size(),
                                     livekit::ScreenHighMaxLevel(level_), false)) {
    RTC_LOG(LS_ERROR) << "VAAPI driver did not honor negotiated Constrained High";
    Release();  // Do not deliver dependent frames after a rejected IDR.
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  encoded_image_.SetEncodedData(
      EncodedImageBuffer::Create(output.data(), output.size()));
  encoded_image_.set_size(output.size());

  h264_bitstream_parser_.ParseBitstream(encoded_image_);

  encoded_image_.qp_ = h264_bitstream_parser_.GetLastSliceQp().value_or(-1);

  encoded_image_._encodedWidth = configuration_.width;
  encoded_image_._encodedHeight = configuration_.height;
  encoded_image_.SetRtpTimestamp(input_frame.rtp_timestamp());
  encoded_image_.SetSimulcastIndex(0);
  encoded_image_.ntp_time_ms_ = input_frame.ntp_time_ms();
  encoded_image_.capture_time_ms_ = input_frame.render_time_ms();
  encoded_image_.rotation_ = input_frame.rotation();
  encoded_image_.content_type_ = screenshare
                                     ? VideoContentType::SCREENSHARE
                                     : VideoContentType::UNSPECIFIED;
  encoded_image_.timing_.flags = VideoSendTiming::kInvalid;
  encoded_image_.SetColorSpace(input_frame.color_space());
  // A scheduled IDR is a keyframe even when WebRTC did not request one.
  const auto nalus = H264::FindNaluIndices(MakeArrayView(output.data(), output.size()));
  const bool idr = std::any_of(nalus.begin(), nalus.end(), [&](const auto& n) {
    return n.payload_size && H264::ParseNaluType(output[n.payload_start_offset]) == H264::kIdr;
  });
  if (screenshare && idr) {
    last_screen_idr_us_ = now_us;
  }
  encoded_image_._frameType = idr ? VideoFrameType::kVideoFrameKey
                                             : VideoFrameType::kVideoFrameDelta;
  CodecSpecificInfo codec_specific;
  codec_specific.codecType = kVideoCodecH264;
  codec_specific.codecSpecific.H264.packetization_mode = packetization_mode_;
  codec_specific.codecSpecific.H264.temporal_idx = kNoTemporalIdx;
  codec_specific.codecSpecific.H264.base_layer_sync = false;
  codec_specific.codecSpecific.H264.idr_frame = idr;
  encoded_image_callback_->OnEncodedImage(encoded_image_, &codec_specific);

  return WEBRTC_VIDEO_CODEC_OK;
}

VideoEncoder::EncoderInfo VAAPIH264EncoderWrapper::GetEncoderInfo() const {
  EncoderInfo info;
  info.supports_native_handle = false;
  info.implementation_name = "VAAPI H264 Encoder";
  info.scaling_settings = VideoEncoder::ScalingSettings::kOff;
  info.is_hardware_accelerated = true;
  info.supports_simulcast = false;
  info.requested_resolution_alignment = 2;
  info.preferred_pixel_formats = {VideoFrameBuffer::Type::kI420};
  return info;
}

void VAAPIH264EncoderWrapper::SetRates(
    const RateControlParameters& parameters) {
  if (!encoder_) {
    RTC_LOG(LS_WARNING) << "SetRates() while uninitialized.";
    return;
  }

  if (!std::isfinite(parameters.framerate_fps) ||
      parameters.framerate_fps < 1.0 ||
      parameters.framerate_fps >
          static_cast<double>(std::numeric_limits<int>::max())) {
    RTC_LOG(LS_WARNING) << "Invalid frame rate: " << parameters.framerate_fps;
    return;
  }

  if (parameters.bitrate.get_sum_bps() == 0) {
    configuration_.SetStreamState(false);
    return;
  }

  const uint32_t new_fps = static_cast<uint32_t>(parameters.framerate_fps);
  const uint32_t old_fps =
      static_cast<uint32_t>(std::max(1.0f, configuration_.max_frame_rate));
  const uint32_t fps_delta = new_fps > old_fps ? new_fps - old_fps : old_fps - new_fps;
  const bool fps_moved = fps_delta >= std::max<uint32_t>(2u, (old_fps + 19u) / 20u);
  if (fps_moved) {
    codec_.maxFramerate = new_fps;
    configuration_.max_frame_rate = parameters.framerate_fps;
  }

  configuration_.target_bps = parameters.bitrate.GetSpatialLayerSum(0);
  codec_.maxBitrate = configuration_.target_bps / 1000;

  if (configuration_.target_bps) {
    configuration_.SetStreamState(true);
    // Update max_frame_rate/target_bitrate for vaapi encoder.
    encoder_->UpdateRates(static_cast<int>(configuration_.max_frame_rate),
                          configuration_.target_bps);
  } else {
    configuration_.SetStreamState(false);
  }
}

void VAAPIH264EncoderWrapper::LayerConfig::SetStreamState(bool send_stream) {
  if (send_stream && !sending) {
    // Need a key frame if we have not sent this stream before.
    key_frame_request = true;
  }
  sending = send_stream;
}

}  // namespace webrtc
