#include "nvidia_encoder_factory.h"

#include <memory>

#include "../screen_h264.h"
#include "cuda_context.h"
#include "h264_encoder_impl.h"
#include "h265_encoder_impl.h"
#include "rtc_base/logging.h"

namespace webrtc {

NvidiaVideoEncoderFactory::NvidiaVideoEncoderFactory() {
  // Constrained Baseline, Level 5.2: max 4096x2304@30fps / 2560x1440@60fps / 240 Mbps.
  // Needed because Rift's Forge tier allows up to 2560x1440 screenshare and 1920x1080
  // camera, which would otherwise be rejected by the Level 3.1 cap in `42e01f`.
  // NVENC autoselects the level from the resolution, frame rate and bitrate.
  supported_formats_.push_back(livekit::ScreenH264Format(false));
  supported_formats_.push_back(livekit::ScreenH264Format(true));

#if !defined(WEBRTC_WIN)
  // Advertise HEVC/H265 with default parameters.
  // Gated off on Windows: build_windows.cmd builds libwebrtc WITHOUT
  // rtc_use_h265, so H265 RTP can't be packetized/negotiated there, and "HEVC"
  // isn't a valid SDP codec name to begin with. Advertising formats that can
  // never be negotiated just pollutes capability queries. The encoder impl is
  // left in place for platforms whose libwebrtc does enable H265.
  supported_formats_.push_back(SdpVideoFormat("H265"));
  // Some stacks use 'HEVC' name.
  supported_formats_.push_back(SdpVideoFormat("HEVC"));
#endif
}

NvidiaVideoEncoderFactory::~NvidiaVideoEncoderFactory() {}

bool NvidiaVideoEncoderFactory::IsSupported() {
#if defined(_WIN32)
  if (livekit::nvenc_wait_failed.load(std::memory_order_acquire))
    return false;
#endif
  if (!livekit_ffi::CudaContext::IsAvailable()) {
    RTC_LOG(LS_WARNING) << "Cuda Context is not available.";
    return false;
  }

  std::cout << "Nvidia Encoder is supported." << std::endl;
  return true;
}

std::unique_ptr<VideoEncoder> NvidiaVideoEncoderFactory::Create(
    const Environment& env,
    const SdpVideoFormat& format) {
#if defined(_WIN32)
  if (livekit::nvenc_wait_failed.load(std::memory_order_acquire))
    return nullptr;
#endif
  if (livekit::IsScreenConstrainedHigh(format) && !livekit::ScreenHighEnabled())
    return nullptr;
  // Check if the requested format is supported.
  for (const auto& supported_format : supported_formats_) {
    if (format.IsSameCodec(supported_format)) {
      auto* cuda = livekit_ffi::CudaContext::GetInstance();
      if (!cuda->Initialize()) {
        RTC_LOG(LS_ERROR) << "Failed to initialize CUDA context.";
        return nullptr;
      }

      // Skip this candidate rather than constructing it with a null context.
      CUcontext context = cuda->GetContext();
      if (!context) {
        RTC_LOG(LS_ERROR) << "CUDA context unavailable; not creating NVENC "
                             "encoder for "
                          << format.name;
        return nullptr;
      }

      if (format.name == "H264") {
        RTC_LOG(LS_INFO) << "Using NVIDIA HW encoder (NVENC) for H264";
        return std::make_unique<NvidiaH264EncoderImpl>(
            env, context, CU_MEMORYTYPE_DEVICE,
            NV_ENC_BUFFER_FORMAT_NV12, format);
      }

      if (format.name == "H265" || format.name == "HEVC") {
        RTC_LOG(LS_INFO) << "Using NVIDIA HW encoder (NVENC) for H265/HEVC";
        return std::make_unique<NvidiaH265EncoderImpl>(
            env, context, CU_MEMORYTYPE_DEVICE,
            NV_ENC_BUFFER_FORMAT_NV12, format);
      }
    }
  }
  return nullptr;
}
std::vector<SdpVideoFormat> NvidiaVideoEncoderFactory::GetSupportedFormats()
    const {
  return supported_formats_;
}

std::vector<SdpVideoFormat> NvidiaVideoEncoderFactory::GetImplementations()
    const {
  return supported_formats_;
}

}  // namespace webrtc
