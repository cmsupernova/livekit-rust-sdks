#pragma once

#include "api/audio_codecs/audio_decoder_factory.h"

namespace livekit_ffi {

// Only the native desktop receive trial uses the private decoder.
webrtc::scoped_refptr<webrtc::AudioDecoderFactory> CreateVoiceDecoderFactory();

#ifdef LK_DEEP_PLC_SELFTEST
webrtc::scoped_refptr<webrtc::AudioDecoderFactory> CreatePlcTestFactory(int complexity);
#endif

}  // namespace livekit_ffi
