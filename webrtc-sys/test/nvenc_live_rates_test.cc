#include "../src/nvidia/nvenc_live_rates.h"
#include <cassert>

int main() {
  NV_ENC_CONFIG config{};
  NV_ENC_INITIALIZE_PARAMS init{};
  init.encodeConfig = &config;
  config.gopLength = config.encodeCodecConfig.h264Config.idrPeriod = 120;
  config.frameIntervalP = 1;
  auto step = [&](uint32_t bps, uint32_t fps) {
    livekit::SetLiveNvencRate(init, config, bps, fps, bps / fps);
    assert(init.encodeConfig == &config && init.frameRateNum == fps && init.frameRateDen == 1);
    assert(config.rcParams.averageBitRate == bps && config.rcParams.vbvBufferSize == bps / fps);
    assert(config.gopLength == 120 && config.encodeCodecConfig.h264Config.idrPeriod == 120);
    assert(config.frameIntervalP == 1);
  };
  step(16000000, 60); step(3000000, 30); step(16000000, 60);
  assert(livekit::ScreenIdrDue(0, 123, 2));
  assert(!livekit::ScreenIdrDue(100, 2000099, 2));
  assert(livekit::ScreenIdrDue(100, 2000100, 2));
  assert(!livekit::ScreenIdrDue(100, 2000100, 3));
  assert(livekit::ScreenIdrDue(100, 10000100, 3));
  assert(!livekit::LiveFramerateChanged(60, 60));
  assert(!livekit::LiveFramerateChanged(60, 59));
  assert(!livekit::LiveFramerateChanged(60, 58));
  assert(livekit::LiveFramerateChanged(60, 57));
  assert(livekit::LiveFramerateChanged(60, 45));
  assert(livekit::LiveFramerateChanged(60, 30));
  assert(!livekit::LiveFramerateChanged(30, 29));
  assert(livekit::LiveFramerateChanged(30, 28));
  assert(livekit::LiveFramerateChanged(30, 15));
  assert(livekit::LiveFramerateChanged(15, 5));
}
