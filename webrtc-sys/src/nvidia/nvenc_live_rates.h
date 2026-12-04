#pragma once

#include "nvEncodeAPI.h"

namespace livekit {
constexpr uint32_t ScreenGopSeconds(uint32_t profile) { return profile == 3 ? 10 : 2; }

constexpr bool ScreenIdrDue(int64_t last_us, int64_t now_us, uint32_t profile) {
  return !last_us || now_us - last_us >= int64_t(ScreenGopSeconds(profile)) * 1000000;
}

// Ignore 1-fps measurement wobble (e.g. 59 <-> 60 fps) from WebRTC's input
// rate tracker while passing real ladder or capture steps (>= 2 fps and >= 5%).
constexpr bool LiveFramerateChanged(uint32_t old_fps, uint32_t new_fps) {
  const uint32_t delta =
      new_fps > old_fps ? new_fps - old_fps : old_fps - new_fps;
  const uint32_t threshold =
      (old_fps + 19u) / 20u > 2u ? (old_fps + 19u) / 20u : 2u;
  return delta >= threshold;
}

// nvEncReconfigureEncoder rejects changes to the H.264 GOP structure.
inline void SetLiveNvencRate(NV_ENC_INITIALIZE_PARAMS& init, NV_ENC_CONFIG& config,
                             uint32_t bps, uint32_t fps, uint32_t vbv) {
  config.rcParams.averageBitRate = bps;
  config.rcParams.maxBitRate = bps + bps / 4;  // ignored in CBR
  init.frameRateNum = fps;
  init.frameRateDen = 1;
  config.rcParams.vbvBufferSize = vbv;
  config.rcParams.vbvInitialDelay = vbv;
}
}  // namespace livekit
