#pragma once

#include "nvEncodeAPI.h"

namespace livekit {
// When a screen share sends its next scheduled IDR.
//
// The one-frame VBV gives an IDR about two frames of bitrate whatever it
// needs, so on a low estimate each one shows as a burst of noise that the
// P-frames after it clear up: at 720p30 and 2.3 Mbps, 11 dB under its
// neighbours and most of a second to recover. Every 2 s that reads as a
// picture going staticy. It is worth it only on a link that loses data, where
// the next IDR ends a freeze sooner than the viewer's own request does (see
// ConfigureEncodeParams). So: every 10 s, and every 2 s from the moment loss
// shows until 30 s after it stops.
class ScreenIdrTimer {
 public:
  // Before resends, from the receiver's reports. Resends repair the odd lost
  // packet, and ordinary links show 1-2% now and then.
  static constexpr float kLossRate = 0.05f;
  static constexpr int64_t kLossHoldUs = 30000000;

  void OnLossRate(float rate, int64_t now_us) {
    // The report that ends a lossy spell starts the hold.
    if (losing_ || rate >= kLossRate)
      loss_us_ = now_us;
    losing_ = rate >= kLossRate;
  }

  // A viewer asked for a keyframe: it lost data past repair, possibly on its
  // own downlink, which our loss rate does not cover. (Or it just joined.)
  // The first frame of an encoder is also asked for and says nothing.
  void OnKeyRequest(int64_t now_us) {
    if (last_idr_us_)
      loss_us_ = now_us;
  }

  bool Due(int64_t now_us, uint32_t profile) const {
    const bool lossy =
        losing_ || (loss_us_ && now_us - loss_us_ < kLossHoldUs);
    // Profile 3 is the fixed 10 s arm of the staff comparison.
    const int64_t interval_us = lossy && profile != 3 ? 2000000 : 10000000;
    return !last_idr_us_ || now_us - last_idr_us_ >= interval_us;
  }

  void OnIdr(int64_t now_us) { last_idr_us_ = now_us; }
  // A new encoder session. What is known about the link still holds.
  void Restart() { last_idr_us_ = 0; }

 private:
  int64_t last_idr_us_ = 0;
  int64_t loss_us_ = 0;
  bool losing_ = false;
};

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
