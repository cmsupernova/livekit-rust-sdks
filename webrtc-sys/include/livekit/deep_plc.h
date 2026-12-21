#pragma once

#include "api/audio_codecs/audio_decoder_factory.h"

namespace livekit_ffi {

// Affects new receivers only. Existing decoders stay intact.
extern "C" void lk_set_opus_deep_plc(bool enabled);
webrtc::scoped_refptr<webrtc::AudioDecoderFactory> CreateVoiceDecoderFactory();

#ifdef LK_DEEP_PLC_SELFTEST
webrtc::scoped_refptr<webrtc::AudioDecoderFactory> CreatePlcTestFactory(int complexity);
#endif

}  // namespace livekit_ffi
