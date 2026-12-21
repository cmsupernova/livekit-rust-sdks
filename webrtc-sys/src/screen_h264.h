#pragma once

#include "api/video_codecs/sdp_video_format.h"
#include "livekit/nvenc_timing.h"

namespace livekit {

// Capability discovery may run before a share has chosen its experiment.
// Always list Baseline first. Match by profile and packetization mode, not
// the exact level: the peer can negotiate a different level.
inline webrtc::SdpVideoFormat ScreenH264Format(bool constrained_high) {
  return webrtc::SdpVideoFormat(
      "H264", {{"profile-level-id", constrained_high ? "640c34" : "42e034"},
               {"level-asymmetry-allowed", "1"},
               {"packetization-mode", "1"}});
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
