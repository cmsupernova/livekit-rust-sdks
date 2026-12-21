#pragma once

#include <memory>

#include "api/video_codecs/video_decoder.h"
#include "livekit/nvenc_timing.h"

namespace livekit_ffi {

inline bool VaapiDecodeEnabled() {
  return (livekit::screen_experiment_flags().load(std::memory_order_relaxed) &
          16u) != 0;
}

std::unique_ptr<webrtc::VideoDecoder> CreateVaapiH264Decoder();

}  // namespace livekit_ffi
