#include "h264_decoder.h"

#include "rtc_base/logging.h"

// Chromium's bundled FFmpeg has CONFIG_H264_VAAPI_HWACCEL=0. Only use
// public system headers, never a locally reconstructed AVCodecContext.
#if __has_include(<libavcodec/version.h>) && \
    __has_include(<libavutil/version.h>) &&  \
    __has_include(<libavcodec/avcodec.h>) && \
    __has_include(<libavutil/hwcontext.h>) && \
    __has_include(<libavutil/avconfig.h>)
#include <libavcodec/version.h>
#include <libavutil/version.h>
#endif

// FFmpeg 4.4 through 8. Build without the experiment on unknown ABIs.
#if defined(LIBAVCODEC_VERSION_MAJOR) && LIBAVCODEC_VERSION_MAJOR >= 58 && \
    LIBAVCODEC_VERSION_MAJOR <= 62 &&                                    \
    (LIBAVCODEC_VERSION_MAJOR > 58 || LIBAVCODEC_VERSION_MINOR >= 134) && \
    LIBAVUTIL_VERSION_MAJOR + 2 == LIBAVCODEC_VERSION_MAJOR

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
}

#include <dlfcn.h>

#include <climits>
#include <cstring>
#include <fstream>
#include <optional>
#include <string>

#include "common_video/include/video_frame_buffer_pool.h"
#include "libyuv/convert.h"
#include "modules/video_coding/include/video_error_codes.h"

namespace livekit_ffi {
namespace {

// Resolve avutil from avcodec's dependency tree, not a separately chosen
// libavutil or the copy statically linked into WebRTC.
class FFmpeg final {
 public:
  FFmpeg() = default;
  FFmpeg(const FFmpeg&) = delete;
  FFmpeg& operator=(const FFmpeg&) = delete;
  ~FFmpeg() {
    if (library_) {
      dlclose(library_);
    }
  }

#define LK_DECODE_API(X)       \
  X(avcodec_version)           \
  X(avutil_version)            \
  X(avcodec_find_decoder)      \
  X(avcodec_get_hw_config)     \
  X(avcodec_alloc_context3)    \
  X(avcodec_free_context)      \
  X(avcodec_open2)             \
  X(avcodec_send_packet)       \
  X(avcodec_receive_frame)     \
  X(av_packet_alloc)           \
  X(av_packet_free)            \
  X(av_packet_unref)           \
  X(av_new_packet)             \
  X(av_frame_alloc)            \
  X(av_frame_free)             \
  X(av_frame_unref)            \
  X(av_hwdevice_ctx_create)    \
  X(av_hwframe_transfer_data)

#define DECLARE(name) decltype(&::name) name = nullptr;
  LK_DECODE_API(DECLARE)
#undef DECLARE

  bool Load() {
    const auto soname =
        "libavcodec.so." + std::to_string(LIBAVCODEC_VERSION_MAJOR);
    int flags = RTLD_LOCAL | RTLD_NOW;
#ifdef RTLD_DEEPBIND
    // Prefer FFmpeg's own dependencies over any exported Chromium symbols
    // or lazy libva trampolines. Sanitizers do not support deep binding.
    if (dlsym(RTLD_DEFAULT, "__asan_init") ||
        dlsym(RTLD_DEFAULT, "__tsan_init") ||
        dlsym(RTLD_DEFAULT, "__msan_init")) {
      return false;
    }
    flags |= RTLD_DEEPBIND;
#endif
    library_ = dlopen(soname.c_str(), flags);
    if (!library_) {
      return false;
    }
#define LOAD(name)                                                   \
    name = reinterpret_cast<decltype(name)>(dlsym(library_, #name)); \
    if (!name) return false;
    LK_DECODE_API(LOAD)
#undef LOAD
#undef LK_DECODE_API

    // Same major, no older than the headers. Check before using any fields.
    const unsigned codec = avcodec_version();
    const unsigned util = avutil_version();
    return AV_VERSION_MAJOR(codec) == LIBAVCODEC_VERSION_MAJOR &&
           AV_VERSION_MAJOR(util) == LIBAVUTIL_VERSION_MAJOR &&
           codec >= LIBAVCODEC_VERSION_INT && util >= LIBAVUTIL_VERSION_INT;
  }

 private:
  void* library_ = nullptr;
};

bool OpenRenderNode(const FFmpeg& api, AVCodecContext* context) {
  // Do not let FFmpeg pick an arbitrary display or NVIDIA translation layer.
  for (int i = 128; i < 192; ++i) {
    const auto node = "renderD" + std::to_string(i);
    std::ifstream file("/sys/class/drm/" + node + "/device/vendor");
    unsigned vendor;
    if (!(file >> std::hex >> vendor) ||
        (vendor != 0x8086 && vendor != 0x1002)) {
      continue;
    }
    const auto path = "/dev/dri/" + node;
    if (api.av_hwdevice_ctx_create(&context->hw_device_ctx,
                                   AV_HWDEVICE_TYPE_VAAPI, path.c_str(),
                                   nullptr, 0) == 0) {
      return true;
    }
  }
  return false;
}

AVPixelFormat SelectVaapi(AVCodecContext*, const AVPixelFormat* formats) {
  for (; *formats != AV_PIX_FMT_NONE; ++formats) {
    if (*formats == AV_PIX_FMT_VAAPI) {
      return *formats;
    }
  }
  // Never silently run a second software decoder under a hardware label.
  return AV_PIX_FMT_NONE;
}

class VaapiH264Decoder final : public webrtc::VideoDecoder {
 public:
  ~VaapiH264Decoder() override { Release(); }

  bool Load() {
    if (!api_.Load()) {
      return false;
    }
    codec_ = api_.avcodec_find_decoder(AV_CODEC_ID_H264);
    if (!codec_) {
      return false;
    }
    for (int i = 0; const auto* hw = api_.avcodec_get_hw_config(codec_, i);
         ++i) {
      if (hw->device_type == AV_HWDEVICE_TYPE_VAAPI &&
          hw->pix_fmt == AV_PIX_FMT_VAAPI &&
          (hw->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) {
        return true;
      }
    }
    return false;
  }

  bool Configure(const Settings& settings) override {
    Release();
    if (!VaapiDecodeEnabled() ||
        settings.codec_type() != webrtc::kVideoCodecH264) {
      return false;
    }
    context_ = api_.avcodec_alloc_context3(codec_);
    if (!context_ || !OpenRenderNode(api_, context_)) {
      return false;
    }
    context_->get_format = SelectVaapi;
    context_->thread_count = 1;
    context_->max_pixels = 4096 * 4096;
    packet_ = api_.av_packet_alloc();
    surface_ = api_.av_frame_alloc();
    download_ = api_.av_frame_alloc();
    return packet_ && surface_ && download_ &&
           api_.avcodec_open2(context_, codec_, nullptr) == 0;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Decode(const webrtc::EncodedImage& image,
                 bool /*missing_frames*/,
                 int64_t /*render_time_ms*/) override {
    if (!context_ || !callback_) {
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    }
    if (!VaapiDecodeEnabled()) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    if (!image.data() || !image.size() ||
        image.size() > INT_MAX - AV_INPUT_BUFFER_PADDING_SIZE) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    // av_new_packet provides the zero padding required by FFmpeg bit readers.
    if (api_.av_new_packet(packet_, static_cast<int>(image.size())) < 0) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    std::memcpy(packet_->data, image.data(), image.size());
    packet_->pts = image.RtpTimestamp();
    const int sent = api_.avcodec_send_packet(context_, packet_);
    api_.av_packet_unref(packet_);

    // Limit this arm to low-delay streams: one complete access unit and
    // its matching picture per call. Fall back on buffering/reordering too,
    // rather than tagging an earlier frame with the current RTP metadata.
    const int received =
        sent < 0 ? sent : api_.avcodec_receive_frame(context_, surface_);
    if (received < 0 ||
        surface_->pts != image.RtpTimestamp() ||
        surface_->format != AV_PIX_FMT_VAAPI || !surface_->hw_frames_ctx ||
        (surface_->flags & AV_FRAME_FLAG_CORRUPT) ||
        surface_->width <= 0 || surface_->width > 4096 ||
        surface_->height <= 0 || surface_->height > 4096 ||
        surface_->crop_top || surface_->crop_left ||
        api_.av_hwframe_transfer_data(download_, surface_, 0) < 0) {
      RTC_LOG(LS_WARNING) << "VAAPI H264 decode or download failed; "
                             "switching to software. Codec result: "
                          << received;
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }

    auto buffer = CopyToI420();
    webrtc::ColorSpace color;
    color.set_primaries_from_uint8(surface_->color_primaries);
    color.set_transfer_from_uint8(surface_->color_trc);
    color.set_matrix_from_uint8(surface_->colorspace);
    color.set_range_from_uint8(surface_->color_range);
    api_.av_frame_unref(download_);
    api_.av_frame_unref(surface_);
    if (!buffer) {
      RTC_LOG(LS_WARNING) << "VAAPI H264 conversion failed; switching to software";
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    auto frame = webrtc::VideoFrame::Builder()
                     .set_video_frame_buffer(buffer)
                     .set_rtp_timestamp(image.RtpTimestamp())
                     .set_color_space(image.ColorSpace() ? image.ColorSpace()
                                                         : &color)
                     .build();
    callback_->Decoded(frame, std::nullopt, std::nullopt);
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    if (download_) api_.av_frame_free(&download_);
    if (surface_) api_.av_frame_free(&surface_);
    if (packet_) api_.av_packet_free(&packet_);
    if (context_) api_.avcodec_free_context(&context_);
    pool_.Release();
    return WEBRTC_VIDEO_CODEC_OK;
  }

  DecoderInfo GetDecoderInfo() const override {
    return {"FFmpeg VAAPI H264 Decoder", true};
  }

 private:
  webrtc::scoped_refptr<webrtc::I420Buffer> CopyToI420() {
    const int width = surface_->width;
    const int height = surface_->height;
    const int chroma_width = (width + 1) / 2;
    const bool nv12 = download_->format == AV_PIX_FMT_NV12;
    const auto& data = download_->data;
    const auto& stride = download_->linesize;
    if (download_->width != width || download_->height != height ||
        !data[0] || !data[1] || stride[0] < width ||
        stride[1] < (nv12 ? 2 * chroma_width : chroma_width) ||
        (!nv12 && (download_->format != AV_PIX_FMT_YUV420P ||
                   !data[2] || stride[2] < chroma_width))) {
      return nullptr;
    }
    auto out = pool_.CreateI420Buffer(width, height);
    if (!out) {
      return nullptr;
    }
    const int result = nv12
        ? libyuv::NV12ToI420(data[0], stride[0], data[1], stride[1],
                             out->MutableDataY(), out->StrideY(),
                             out->MutableDataU(), out->StrideU(),
                             out->MutableDataV(), out->StrideV(), width, height)
        : libyuv::I420Copy(data[0], stride[0], data[1], stride[1],
                           data[2], stride[2], out->MutableDataY(),
                           out->StrideY(), out->MutableDataU(), out->StrideU(),
                           out->MutableDataV(), out->StrideV(), width, height);
    if (result != 0) {
      return nullptr;
    }
    return out;
  }

  FFmpeg api_;
  const AVCodec* codec_ = nullptr;
  AVCodecContext* context_ = nullptr;
  AVPacket* packet_ = nullptr;
  AVFrame* surface_ = nullptr;
  AVFrame* download_ = nullptr;
  webrtc::DecodedImageCallback* callback_ = nullptr;
  webrtc::VideoFrameBufferPool pool_{false, 16};
};

}  // namespace

std::unique_ptr<webrtc::VideoDecoder> CreateVaapiH264Decoder() {
  auto decoder = std::make_unique<VaapiH264Decoder>();
  if (!decoder->Load()) {
    RTC_LOG(LS_WARNING) << "No compatible FFmpeg H264 VAAPI decoder";
    return nullptr;
  }
  return decoder;
}

}  // namespace livekit_ffi

#else

namespace livekit_ffi {

std::unique_ptr<webrtc::VideoDecoder> CreateVaapiH264Decoder() {
  RTC_LOG(LS_WARNING) << "Built without compatible FFmpeg VAAPI headers";
  return nullptr;
}

}  // namespace livekit_ffi

#endif
