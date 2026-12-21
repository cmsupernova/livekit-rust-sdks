// Compiled only for deep-plc-selftest. Encode with WebRTC's unmodified Opus
// and exercise the same decoder factory and NetEq that receive real RTP.
#include "livekit/deep_plc.h"

#include <algorithm>
#include <array>
#include <cstdio>
#include <memory>
#include <vector>

#include "api/audio/audio_frame.h"
#include "api/audio_codecs/builtin_audio_decoder_factory.h"
#include "api/environment/environment_factory.h"
#include "api/neteq/default_neteq_factory.h"
#include "api/rtp_headers.h"
#include <opus.h>

namespace livekit_ffi {
namespace {
using Factory = webrtc::scoped_refptr<webrtc::AudioDecoderFactory>;
using Packet = std::vector<uint8_t>;
constexpr int kPacket = 960;
const webrtc::SdpAudioFormat kMono("opus", 48000, 2);

struct Run {
  std::vector<int16_t> pcm;
  int plc_blocks = 0;
};

bool Replay(const webrtc::Environment& env, Factory factory,
            const std::vector<Packet>& packets, Run& result) {
  webrtc::NetEq::Config config;
  config.for_test_no_time_stretching = true;
  auto neteq = webrtc::DefaultNetEqFactory().Create(env, config, factory);
  if (!neteq->RegisterPayloadType(111, kMono)) return false;
  webrtc::RTPHeader header;
  header.payloadType = 111;
  header.ssrc = 42;
  for (size_t i = 0; i < packets.size(); ++i) {
    header.timestamp = 48000 + i * kPacket;
    header.sequenceNumber = 1 + i;
    // One 20 ms loss and one 40 ms burst every two seconds.
    if (i % 100 != 35 && i % 100 != 70 && i % 100 != 71 &&
        neteq->InsertPacket(header, packets[i]) != 0) return false;
    for (int j = 0; j < 2; ++j) {
      webrtc::AudioFrame frame;
      if (neteq->GetAudio(&frame) != 0 || frame.samples_per_channel_ != 480 ||
          frame.num_channels_ != 1) return false;
      result.pcm.insert(result.pcm.end(), frame.data(), frame.data() + 480);
      if (frame.speech_type_ == webrtc::AudioFrame::kCodecPLC) ++result.plc_blocks;
    }
  }
  return true;
}
}  // namespace

extern "C" int lk_deep_plc_selftest(const int16_t* input, size_t count) {
  const auto env = webrtc::CreateEnvironment();
  auto factory = CreatePlcTestFactory(5);
  const webrtc::SdpAudioFormat stereo("opus", 48000, 2, {{"stereo", "1"}});
  auto music = factory->Create(env, stereo, std::nullopt);
  auto pcmu = factory->Create(env, {"PCMU", 8000, 1}, std::nullopt);
  if (!music || music->Channels() != 2 || !pcmu || pcmu->SampleRateHz() != 8000)
    return 1;
  auto decoder = factory->Create(env, kMono, std::nullopt);
  if (!decoder || decoder->Channels() != 1) return 2;

  int error = 0;
  std::unique_ptr<OpusEncoder, decltype(&opus_encoder_destroy)> encoder(
      opus_encoder_create(48000, 1, OPUS_APPLICATION_VOIP, &error), opus_encoder_destroy);
  if (!encoder || opus_encoder_ctl(encoder.get(), OPUS_SET_BITRATE(64000))) return 3;
  std::vector<Packet> packets;
  auto encode = [&](const int16_t* pcm) {
    Packet packet(1500);
    int n = opus_encode(encoder.get(), pcm, kPacket, packet.data(), 1500);
    packet.resize(std::max(0, n));
    return packet;
  };
  for (size_t i = 0; i + kPacket <= count; i += kPacket) {
    auto packet = encode(input + i);
    if (packet.empty()) return 4;
    packets.push_back(std::move(packet));
  }
  if (packets.size() < 100) return 5;
  Run classic, neural;
  if (!Replay(env, CreatePlcTestFactory(0), packets, classic) ||
      !Replay(env, factory, packets, neural)) return 6;
  const size_t first_loss = 35 * kPacket;
  if (!std::equal(classic.pcm.begin(), classic.pcm.begin() + first_loss, neural.pcm.begin()))
    return 7;
  if (neural.plc_blocks == 0 || neural.plc_blocks != classic.plc_blocks) return 8;
  bool changed_loss = false;
  for (size_t i = 0; i < packets.size(); ++i) {
    if (i % 100 != 35 && i % 100 != 70 && i % 100 != 71) continue;
    const auto start = i * kPacket;
    if (!std::equal(classic.pcm.begin() + start, classic.pcm.begin() + start + kPacket,
                    neural.pcm.begin() + start)) changed_loss = true;
  }
  if (!changed_loss) return 9;
  // Production reuses the peer connection factory across consecutive calls.
  const auto production = CreateVoiceDecoderFactory();
  Run before, enabled, after, builtin;
  if (!Replay(env, webrtc::CreateBuiltinAudioDecoderFactory(), packets, builtin) ||
      !Replay(env, production, packets, before) || before.pcm != builtin.pcm) return 20;
  lk_set_opus_deep_plc(true);
  const bool ok = Replay(env, production, packets, enabled);
  lk_set_opus_deep_plc(false);
  if (!ok || enabled.pcm != neural.pcm) return 21;
  if (!Replay(env, production, packets, after) || after.pcm != builtin.pcm) return 22;
  std::fprintf(stderr, "Deep PLC: %zu packets, %i codec PLC blocks, first difference at %zu samples\n",
               packets.size(), neural.plc_blocks,
               static_cast<size_t>(std::mismatch(neural.pcm.begin(), neural.pcm.end(),
                                                 classic.pcm.begin()).first - neural.pcm.begin()));

  std::array<int16_t, kPacket> pcm{};
  auto decode = [&](const Packet& p) {
    auto frames = decoder->ParsePayload(webrtc::Buffer(p.data(), p.size()), 48000);
    return frames.back().frame->Decode(pcm);
  };
  webrtc::BufferT<int16_t> plc;
  plc.AppendData(int16_t{42});
  if (!decode(packets.front())) return 10;
  decoder->GeneratePlc(240, &plc);
  if (plc.size() != 481 || plc[0] != 42) return 11;
  decoder->Reset();
  decoder->GeneratePlc(480, &plc);
  if (plc.size() != 481) return 12;
  const auto dtx = decode({0xf8});
  if (!dtx || dtx->speech_type != webrtc::AudioDecoder::kComfortNoise) return 13;
  decoder->GeneratePlc(480, &plc);
  if (plc.size() != 481) return 14;
  webrtc::AudioDecoder::SpeechType type;
  if (decoder->Decode(nullptr, 0, 48000, sizeof(pcm), pcm.data(), &type) <= 0 ||
      type != webrtc::AudioDecoder::kComfortNoise) return 19;

  // Force SILK in-band FEC. Decode the redundant frame before its primary.
  if (opus_encoder_ctl(encoder.get(), OPUS_SET_BITRATE(18000)) ||
      opus_encoder_ctl(encoder.get(), OPUS_SET_INBAND_FEC(1)) ||
      opus_encoder_ctl(encoder.get(), OPUS_SET_PACKET_LOSS_PERC(20))) return 15;
  for (size_t i = 0; i + kPacket <= count; i += kPacket) {
    auto p = encode(input + i);
    if (p.empty()) return 16;
    auto frames = decoder->ParsePayload(webrtc::Buffer(p.data(), p.size()), 48000);
    if (frames.size() != 2) continue;
    if (frames[0].timestamp != 48000 - kPacket || frames[0].priority != 1 ||
        frames[1].priority != 0 || !frames[0].frame->Decode(pcm) ||
        !frames[1].frame->Decode(pcm)) return 17;
    return 0;
  }
  return 18;
}
}  // namespace livekit_ffi
