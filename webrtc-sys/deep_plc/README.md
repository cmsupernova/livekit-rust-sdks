# Native Opus loss concealment trial

Build `webrtc-sys` with `deep-plc` on desktop. Call
`webrtc_sys::set_opus_deep_plc(enabled)` before connecting a new voice
session. The setting is process-wide and defaults to false. A reused factory
reads the current value for each new receiver. Existing decoders stay intact.
Browser and mobile calls use separate stacks.

The trial applies to negotiated mono Opus at 48 kHz. WebRTC still handles
packet inspection, FEC and frame scheduling. NetEq calls the private Opus
1.6.1 decoder for normal frames and gaps, with decoder complexity 5.
Stereo and other codecs keep their built-in decoders. No sender changes,
extra packets or DRED negotiation are needed.

The build verifies the Xiph release archive with SHA-256. For offline builds
set `LK_OPUS_ARCHIVE` to the original `opus-1.6.1.tar.gz`. Include COPYING with
binary distributions. When changing versions, refresh decoder_sources.txt
and prefix.h together. The former lists the portable decoder's transitive C
sources including Deep PLC. The latter prefixes their external definitions,
including internal tables. Check the resulting archive with nm or dumpbin
for unprefixed codec symbols before linking it alongside libwebrtc.

Run `cargo test -p webrtc-sys --features deep-plc-selftest --test deep_plc -- --nocapture`
to test consecutive calls with the setting off, on and off again. For local speech, set `LK_PLC_TEST_PCM`
to at least two seconds of 48 kHz mono signed 16-bit little-endian speech
and add `--include-ignored` after `--`. The test encodes locally, drops 20 ms
and 40 ms spans in NetEq and compares decoder complexity 0 and 5. A difference
during lost frames verifies activation. Listening tests are still required
to assess quality.
