#include "livekit/deep_plc.h"

#include <atomic>
#include <cstdint>
#include <optional>
#include <memory>
#include <utility>

#include "absl/strings/match.h"
#include "api/audio_codecs/builtin_audio_decoder_factory.h"
#include "api/make_ref_counted.h"
#include "modules/audio_coding/codecs/opus/audio_coder_opus_common.h"

// Include the private API last. WebRTC's OpusDecInst must never cross this ABI.
#include "../deep_plc/prefix.h"
#include <opus.h>

namespace livekit_ffi {
namespace {
using webrtc::AudioDecoder;
using DecoderPtr = std::unique_ptr<OpusDecoder, decltype(&opus_decoder_destroy)>;
// LiveKit can reuse the factory across calls. Sample the setting when a
// receiver is created and keep its decoder and history for its lifetime.
std::atomic<bool> deep_plc_enabled{false};
constexpr int kRate = 48000;
constexpr int kTenMs = kRate / 100;
constexpr int kMaxSamples = 12 * kTenMs;

class VoiceDecoder final : public AudioDecoder {
 public:
  VoiceDecoder(std::unique_ptr<AudioDecoder> parser, DecoderPtr decoder)
      : parser_(std::move(parser)), decoder_(std::move(decoder)) {}

  int SampleRateHz() const override { return kRate; }
  size_t Channels() const override { return 1; }

  // Keep WebRTC's packet validation, FEC duration and frame priorities. Both
  // frames must decode into the same Opus state that generates concealment.
  int PacketDuration(const uint8_t* data, size_t size) const override {
    return parser_->PacketDuration(data, size);
  }
  int PacketDurationRedundant(const uint8_t* data, size_t size) const override {
    return parser_->PacketDurationRedundant(data, size);
  }
  bool PacketHasFec(const uint8_t* data, size_t size) const override {
    return parser_->PacketHasFec(data, size);
  }
  std::vector<ParseResult> ParsePayload(webrtc::Buffer&& payload,
                                        uint32_t timestamp) override {
    std::vector<ParseResult> frames;
    if (PacketHasFec(payload.data(), payload.size())) {
      int duration = PacketDurationRedundant(payload.data(), payload.size());
      if (duration > 0) {
        frames.emplace_back(timestamp - duration, 1,
            std::make_unique<webrtc::OpusFrame>(
                this, webrtc::Buffer(payload.data(), payload.size()), false));
      }
    }
    frames.emplace_back(timestamp, 0,
        std::make_unique<webrtc::OpusFrame>(this, std::move(payload), true));
    return frames;
  }

  void Reset() override {
    parser_->Reset();
    opus_decoder_ctl(decoder_.get(), OPUS_RESET_STATE);
    speech_ = false;
  }

  void GeneratePlc(size_t requested, webrtc::BufferT<int16_t>* audio) override {
    // NetEq can request less than a frame. Generate integral 10 ms blocks
    // and leave NetEq's fallback intact before speech, on DTX or on error.
    if (!speech_ || !requested || requested > kMaxSamples) return;
    const int count = ((requested + kTenMs - 1) / kTenMs) * kTenMs;
    audio->AppendData(count, [&](auto out) -> size_t {
      int n = opus_decode(decoder_.get(), nullptr, 0, out.data(), count, 0);
      return n == count ? count : 0;
    });
  }

 protected:
  int DecodeInternal(const uint8_t* data, size_t size, int rate,
                     int16_t* out, SpeechType* type) override {
    return DecodePacket(data, size, rate, out, type, false);
  }

  int DecodeRedundantInternal(const uint8_t* data, size_t size, int rate,
                              int16_t* out, SpeechType* type) override {
    return DecodePacket(data, size, rate, out, type, PacketHasFec(data, size));
  }

 private:
  int DecodePacket(const uint8_t* data, size_t size, int rate,
                   int16_t* out, SpeechType* type, bool fec) {
    if (rate != kRate || (!data && size) || size > INT32_MAX) return -1;
    // NetEq requests successive comfort-noise blocks with empty input
    // between the sparse one- or two-byte Opus DTX packets.
    int duration = fec ? PacketDurationRedundant(data, size) : PacketDuration(data, size);
    if (duration <= 0 || duration > kMaxSamples) return -1;
    int n = opus_decode(decoder_.get(), size ? data : nullptr, static_cast<int>(size), out,
                        duration, fec ? 1 : 0);
    if (n < 0) return -1;
    if (size) speech_ = size > 2;
    *type = speech_ ? kSpeech : kComfortNoise;
    return n;
  }

  const std::unique_ptr<AudioDecoder> parser_;
  const DecoderPtr decoder_;
  bool speech_ = false;
};

class VoiceDecoderFactory : public webrtc::AudioDecoderFactory {
 public:
  explicit VoiceDecoderFactory(std::optional<int> test_complexity = std::nullopt)
      : test_complexity_(test_complexity) {}

  std::vector<webrtc::AudioCodecSpec> GetSupportedDecoders() override {
    return builtin_->GetSupportedDecoders();
  }
  bool IsSupportedDecoder(const webrtc::SdpAudioFormat& format) override {
    return builtin_->IsSupportedDecoder(format);
  }

  std::unique_ptr<AudioDecoder> Create(
      const webrtc::Environment& env, const webrtc::SdpAudioFormat& format,
      std::optional<webrtc::AudioCodecPairId> pair) override {
    auto builtin = builtin_->Create(env, format, pair);
    if (!test_complexity_ && !deep_plc_enabled.load(std::memory_order_relaxed)) {
      return builtin;
    }
    // SDP opus/48000/2 often negotiates mono. Check the actual decoder.
    if (!builtin || !absl::EqualsIgnoreCase(format.name, "opus") ||
        builtin->Channels() != 1 || builtin->SampleRateHz() != kRate) {
      return builtin;
    }
    int error = OPUS_OK;
    DecoderPtr decoder(opus_decoder_create(kRate, 1, &error), opus_decoder_destroy);
    if (!decoder || error != OPUS_OK ||
        opus_decoder_ctl(decoder.get(), OPUS_SET_COMPLEXITY(test_complexity_.value_or(5))) != OPUS_OK) {
      return builtin;
    }
    return std::make_unique<VoiceDecoder>(std::move(builtin), std::move(decoder));
  }

 private:
  const std::optional<int> test_complexity_;
  const webrtc::scoped_refptr<webrtc::AudioDecoderFactory> builtin_ =
      webrtc::CreateBuiltinAudioDecoderFactory();
};
}  // namespace

extern "C" void lk_set_opus_deep_plc(bool enabled) {
  deep_plc_enabled.store(enabled, std::memory_order_relaxed);
}

webrtc::scoped_refptr<webrtc::AudioDecoderFactory> CreateVoiceDecoderFactory() {
  return webrtc::make_ref_counted<VoiceDecoderFactory>();
}

#ifdef LK_DEEP_PLC_SELFTEST
webrtc::scoped_refptr<webrtc::AudioDecoderFactory> CreatePlcTestFactory(int complexity) {
  return webrtc::make_ref_counted<VoiceDecoderFactory>(complexity);
}
#endif
}  // namespace livekit_ffi
