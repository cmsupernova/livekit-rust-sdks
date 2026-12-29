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
  constexpr int64_t s = 1000000;
  {
    // A clean link: at once, then every 10 s. Ordinary loss changes nothing.
    livekit::ScreenIdrTimer t;
    t.OnKeyRequest(s);  // the encoder's own first frame
    assert(t.Due(s, 2));
    t.OnIdr(s);
    assert(!t.Due(3 * s, 2) && !t.Due(11 * s - 1, 2) && t.Due(11 * s, 2));
    t.OnLossRate(0.02f, 2 * s);
    assert(!t.Due(4 * s, 2) && !t.Due(4 * s, 3));

    // Real loss: every 2 s, until 30 s after the report that ends it.
    t.OnLossRate(0.066f, 4 * s);
    assert(t.Due(4 * s, 2) && !t.Due(4 * s, 3));
    t.OnIdr(4 * s);
    assert(!t.Due(6 * s - 1, 2) && t.Due(6 * s, 2));
    t.OnIdr(90 * s);  // no newer report: still losing
    assert(t.Due(92 * s, 2));
    t.OnLossRate(0.0f, 100 * s);
    t.OnIdr(127 * s);
    assert(t.Due(129 * s, 2));
    t.OnIdr(129 * s);
    assert(!t.Due(131 * s, 2) && t.Due(139 * s, 2));

    // A new encoder session starts with an IDR and remembers the link.
    t.OnLossRate(0.2f, 140 * s);
    t.Restart();
    assert(t.Due(140 * s, 2));
    t.OnKeyRequest(140 * s);
    t.OnIdr(140 * s);
    assert(t.Due(142 * s, 2));
  }
  {
    // A viewer that lost the picture on its own downlink.
    livekit::ScreenIdrTimer t;
    t.OnIdr(s);
    t.OnKeyRequest(5 * s);
    t.OnIdr(5 * s);
    assert(!t.Due(7 * s - 1, 2) && t.Due(7 * s, 2));
    assert(!t.Due(7 * s, 3));
    t.OnIdr(34 * s);
    assert(!t.Due(36 * s, 2) && t.Due(44 * s, 2));
  }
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
