#pragma once

#include <cstdint>

#include "api/video_codecs/h264_profile_level_id.h"
#include "api/video_codecs/sdp_video_format.h"
#include "livekit/nvenc_timing.h"

namespace livekit {

// Capability discovery may run before a share has chosen its experiment.
// Always list Baseline first. Match by profile and packetization mode, not
// the exact level: the peer can negotiate a different level.
//
// LiveKit server registers H.264 High as profile-level-id=640032 (profile_idc
// 0x64, profile_iop 0x00) and Pion matches the first two bytes strictly, so
// offering 640c34 never negotiated. Offer 640034 (High, Level 5.2,
// level-asymmetry-allowed=1) while still configuring our hardware encoders for
// Constrained High (progressive, 0 B-frames) and validating the bitstream.
inline constexpr uint8_t kScreenHighMaxLevel =
    static_cast<uint8_t>(webrtc::H264Level::kLevel5_2);

inline webrtc::SdpVideoFormat ScreenH264Format(bool constrained_high) {
  return webrtc::SdpVideoFormat(
      "H264", {{"profile-level-id", constrained_high ? "640034" : "42e034"},
               {"level-asymmetry-allowed", "1"},
               {"packetization-mode", "1"}});
}

inline bool IsScreenHighProfile(webrtc::H264Profile profile) {
  return profile == webrtc::H264Profile::kProfileConstrainedHigh ||
         profile == webrtc::H264Profile::kProfileHigh;
}

inline bool IsScreenConstrainedHigh(const webrtc::SdpVideoFormat& format) {
  return ScreenH264Format(true).IsSameCodec(format);
}

inline bool ScreenHighEnabled() {
  return (screen_experiment_flags().load(std::memory_order_relaxed) & 8u) != 0;
}

#if defined(_WIN32)
// A hung NVIDIA driver must not be re-entered through the NVENC MFT shim.
inline std::atomic<bool> nvenc_wait_failed{false};
#endif

}  // namespace livekit
