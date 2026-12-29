#pragma once

#include <atomic>
#include <chrono>
#include <cstdint>
#include <mutex>

// Aggregated NVENC timing counters.
//
// A screenshare encode on this path is three distinct costs that the single
// `encode_ms_per_frame` WebRTC stat lumps together:
//
//   copy   - host->device transfer of the NV12 frame into the encoder input
//            surface (`NvEncoderCuda::CopyToDeviceFrame`, synchronous).
//   submit - MapResources + nvEncEncodePicture.
//   wait   - blocking until the bitstream for that frame is available.
//
// Field logs showed encode_ms pinned near (window / frames) - the signature of
// an encoder thread that is simply never idle - but not WHICH of the three is
// responsible. Copy dominating points at the CPU round trip and argues for a
// GPU-native path; wait dominating points at serialization and argues for
// pipelining (the wrapper is currently constructed with nExtraOutputDelay = 0,
// so there is exactly one input buffer and no overlap at all).
//
// Deliberately counters rather than per-frame logs: this runs at up to 60Hz on
// the hot path, so it accumulates lock-free and is drained on the stats tick.
// Relaxed ordering is right for the diagnostics, where a torn read costs at
// most one skewed sample. The two encode-start stamps are also read for
// capture admission (nvenc_encode_state), so they are release/acquire.
namespace livekit {

// Upper edges, in microseconds, of the bitstream-wait histogram. Means hide
// exactly the shape that matters here: a 30ms average with a 2.8s maximum and
// a flat 30ms are the same number and completely different experiences, and
// only one of them is a viewer watching a frozen screen. Roughly doubling
// edges, dense around the frame periods that decide whether a rate is
// sustainable (16ms, 33ms, 66ms).
// Dense between 12ms and 66ms on purpose. That band holds every frame budget
// the pacing ladder can ask for (16.7ms at 60fps through 66.7ms at 15fps), so
// it is where a percentile has to be sharp to answer whether a configuration
// change actually bought back the budget. A coarser ladder here reported a
// 21ms mean wait as a p50 of "33" simply because 16-33 was one bucket, which
// is a true upper bound and a useless one.
inline constexpr uint32_t kNvencWaitBucketCount = 20;
inline constexpr uint64_t kNvencWaitBucketUpperUs[kNvencWaitBucketCount] = {
    1000,   2000,   4000,   8000,    12000,   16000,   20000,
    25000,  33000,  40000,  50000,   66000,   100000,  125000,
    250000, 500000, 1000000, 2000000, 4000000, 8000000};

struct NvencTimingCounters {
  // Not drained: completion histograms cannot describe a call still blocked.
  std::atomic<uint64_t> active_encode_us{0};
  // Not drained: when the most recent Encode call began, 0 while no NVENC
  // encoder exists. A frame the capturer handed over after this has not
  // reached the encoder yet, which is how a capturer converting on demand
  // knows one is already waiting.
  std::atomic<uint64_t> last_encode_start_us{0};
  // Frames NVENC holds, submitted with no bitstream back yet. Exactly the
  // output delay in steady state; the current depth is not drained.
  std::atomic<uint64_t> pending_depth{0};
  std::atomic<uint64_t> pending_depth_max{0};
  std::atomic<uint64_t> copy_us{0};
  std::atomic<uint64_t> submit_us{0};
  std::atomic<uint64_t> wait_us{0};
  std::atomic<uint64_t> wait_frames{0};
  std::atomic<uint64_t> frames{0};
  // Distribution of the bitstream wait, drained with the sums.
  std::atomic<uint64_t> wait_max_us{0};
  std::atomic<uint64_t> wait_hist[kNvencWaitBucketCount];
  // Longest stretch the encoder produced NO output at all. This is the number
  // that corresponds to what a viewer calls a freeze; it is not recoverable
  // from per-frame timings, because during a stall there are no frames.
  std::atomic<uint64_t> output_gap_max_us{0};
  std::atomic<uint64_t> last_output_us{0};
  // Submit -> bitstream-available, per frame. Distinct from the bitstream
  // wait: with a non-zero output delay the encoder returns a packet for an
  // EARLIER frame, so the wait can fall while the latency each frame actually
  // experiences rises. Pipelining that improves throughput by adding delay is
  // not a win for a live screen share, and only this number can tell them
  // apart.
  std::atomic<uint64_t> latency_us{0};
  std::atomic<uint64_t> latency_max_us{0};
  std::atomic<uint64_t> latency_frames{0};
  // Frame timestamp to bitstream-available, per frame: the time a frame
  // spent queued in WebRTC ahead of Encode plus its time inside NVENC. The
  // timestamp is the source's aligned capture time, and the aligner folds
  // the capturer's mean capture-to-handover lag into its clock offset, so a
  // capturer adds its own mean lag to get capture to output.
  std::atomic<uint64_t> frame_age_us{0};
  std::atomic<uint64_t> frame_age_max_us{0};
  std::atomic<uint64_t> frame_age_frames{0};
  // Actual encoded picture type, classified after the H.264 bitstream is
  // returned. This includes periodic GOP IDRs (which are not marked in the
  // input pic params), so it can answer whether the scheduled keyframes are
  // responsible for the observed wait spikes.
  std::atomic<uint64_t> key_wait_us{0};
  std::atomic<uint64_t> key_wait_max_us{0};
  std::atomic<uint64_t> key_wait_frames{0};
  std::atomic<uint64_t> delta_wait_us{0};
  std::atomic<uint64_t> delta_wait_max_us{0};
  std::atomic<uint64_t> delta_wait_frames{0};
  // What the keyframes looked like. One squeezed keyframe is a visible burst
  // of noise, but vanishes in an average QP over 60 frames.
  std::atomic<uint64_t> key_frames{0};
  std::atomic<uint64_t> key_qp_sum{0};
  std::atomic<uint64_t> key_qp_max{0};
  std::atomic<uint64_t> key_bytes{0};
};

// Extra NVENC output surfaces (`nExtraOutputDelay`). 0 = fully serialized:
// one input buffer, no overlap between the copy for frame N+1 and the encode
// of frame N. Higher values let those overlap at the cost of holding frames
// longer, which is why it is a knob and not a constant: for a live share the
// tradeoff has to be measured on real hardware, not assumed.
//
// Read once when the encoder is created, so a change takes effect on the next
// share rather than mid-stream.
// Encoder effort profile for screen shares, selected per publish so two arms
// can be compared on the same machine and the same game.
//
//   0  quality      P5 + quarter-resolution two-pass  (legacy baseline)
//   1  single-pass  P5, multipass disabled
//   2  fast         P3, multipass disabled (production default)
//   3  fast-gop10   P3, multipass disabled, 10 s periodic GOP
//   4  fast-no-aq   P3, multipass disabled, spatial AQ off
//
// The field measurement this exists to settle: NVENC bitstream waits of 20-25ms
// against a 16.7ms budget at 2560x1350, while QP sat at 14-28. That much QP
// headroom means the encoder was buying quality nobody needed at a frame rate
// the streamer could feel. Both arms trade analysis effort, which is the only
// encoder cost large enough to matter here - the copy is 0.5ms and the submit
// is 0.3ms.
//
// Read once when the encoder is created, so preset and multipass always agree
// and every frame in a measurement window ran under one configuration.
inline std::atomic<uint32_t>& nvenc_screen_profile() {
  static std::atomic<uint32_t> profile{2};
  return profile;
}

// Staff isolation selector read when a native video encoder is created.
// 0 keeps the normal factory order, while 1/2/3 force the existing NVIDIA,
// MFT, or software H.264 path. It is intentionally process-global: Rift has
// one native screen publisher and camera remains in WebView2 today.
// Media Foundation encoder diagnostics.
//
// An AMD field test (RX 6900 XT) ran seven shares across five staff arms and
// every one silently produced OpenH264 software, including the arm that
// explicitly forced MFT. Nothing in the diagnostics said why: the MFT failure
// HRESULTs only went to RTC_LOG, which the desktop log file does not capture.
// These atomics carry the last MFT attempt's outcome to the app's own logs:
// which stage failed, with what HRESULT, and what the factory registration
// actually looked like.
//
// Stages: 0 not attempted, 1 MFStartup failed, 2 hardware enum found nothing
// (production uses the outer software fallback), 3 no MFT at all (legacy),
// 4 ActivateObject failed,
// 5 async unlock failed, 6 SetOutputType failed, 7 SetInputType failed,
// 8 event generator unavailable, 9 begin/start streaming failed,
// 10 initialized, 11 async feed timeout at runtime, 12 ProcessInput failed,
// 13 rate control unavailable or a live bitrate update failed (with flag
// 256: taken and not acted on; rate_asked and rate_reported say what),
// 14 fatal runtime error, 15 sustained no-output stall requesting fallback.
// Init/runtime failures
// make production fall back to software; isolation arms remain fail-closed.
//
// Flags: 1 NVIDIA factory registered, 2 MFT factory registered, 4 active MFT
// is async, 8 active MFT is hardware, 16 software-MFT enum fallback used (legacy),
// 32 CBR was accepted before SetOutputType, 64 CBR readback confirmed it,
// 128 the initial mean bitrate was accepted before SetOutputType, 256 a live
// mean-bitrate update was accepted, 512 mean-bitrate readback matched target,
// 1024 texture input came on for the active MFT, 2048 a texture frame reached
// it, 4096 the screen-share min QP was raised to our floor, 8192 the MFT's own
// min QP was already at or above it (neither: it could not report one),
// 16384 the latest frame-sized CBR buffer (HRD) was accepted, 32768 its
// readback was the size asked (accepted only: the MFT could not report it,
// or kept another size), 65536 the latest bitrate given to the MFT was scaled
// up for frames arriving below the media type's rate, 131072 the rate-control
// mode is peak-constrained VBR (Intel; 32 and 64 then speak of that mode, and
// no buffer is set, so 16384 and 32768 stay clear), 262144 the MFT does not
// act on a live bitrate and each new target reopens the encoder, 524288 it
// does not act on a live buffer resize and keeps the size it holds, 1048576
// the MFT was left running on a hung or removed GPU and software took over.
//
// D3D stages (texture input, see d3d_input_requested below), with what the
// d3d hr field holds: 0 not requested or not a screen share; 1 no hardware
// H.264 MFT on the capturer's adapter, or MFTEnum2 missing (hr: the
// enumeration's HRESULT); 2 the MFT is not D3D11-aware; 3 adapter not found
// or not on the vendor allowlist (hr: the adapter's PCI vendor id); 4 D3D11
// device creation failed; 5 no extended resource sharing or NV12 support;
// 6 DXGI device manager failed; 7 sample allocator failed; 8 the MFT rejected
// the D3D manager; 9 the MFT failed to initialize on the texture attempt;
// 10 texture input on; 11 a texture copy or sample failed at runtime, frames
// go in as uploads; 12 texture input failed at runtime and the classic
// encoder took over, not retried on this adapter until the app restarts.
// Stages 1-9 and 12 mean the classic system-memory encoder is running,
// exactly as before texture input existed.
struct MftDiagCounters {
  std::atomic<uint32_t> stage{0};
  std::atomic<uint32_t> hr{0};
  std::atomic<uint32_t> flags{0};
  std::atomic<uint32_t> d3d_stage{0};
  std::atomic<uint32_t> d3d_hr{0};
  // The latest mean bitrate given to the MFT and what it reported back, in
  // bps, and the same for the frame-sized CBR buffer, in bytes. Reported is 0
  // when the MFT could not say. A stage 13 with flag 256 set is a driver that
  // took the update and reported something else: these say what.
  std::atomic<uint32_t> rate_asked{0};
  std::atomic<uint32_t> rate_reported{0};
  std::atomic<uint32_t> hrd_asked{0};
  std::atomic<uint32_t> hrd_reported{0};
};

inline MftDiagCounters& mft_diag() {
  static MftDiagCounters d;
  return d;
}

inline void mft_diag_stage(uint32_t stage, uint32_t hr) {
  mft_diag().stage.store(stage, std::memory_order_relaxed);
  mft_diag().hr.store(hr, std::memory_order_relaxed);
}

inline void mft_diag_flag(uint32_t bit) {
  mft_diag().flags.fetch_or(bit, std::memory_order_relaxed);
}

inline void mft_d3d_stage(uint32_t stage, uint32_t hr) {
  mft_diag().d3d_stage.store(stage, std::memory_order_relaxed);
  mft_diag().d3d_hr.store(hr, std::memory_order_relaxed);
}

// Texture input, OBS's AMF and NVENC handoff. The capturer renders NV12 into
// D3D11 textures shared with a keyed mutex and says which adapter it can
// share on (its LUID, 0 = none). A screen-share encoder on that same adapter
// (the MFT on AMD, NVENC on NVIDIA) opens them on its own device and copies
// GPU to GPU instead of reading system-memory frames, and says so through
// d3d_input_active. The capturer sends textures only while the two agree;
// everything else stays on the system-memory path.
inline std::atomic<uint64_t>& d3d_input_requested() {
  static std::atomic<uint64_t> luid{0};
  return luid;
}

// Which encoder takes texture frames now, and on which adapter. One lock,
// not two atomics: an encoder released late (its PeerConnection closing
// after the next share started) must not clear a newer encoder's claim.
struct D3DInputClaim {
  std::mutex mutex;
  uint64_t owner = 0;
  uint64_t luid = 0;
};

inline D3DInputClaim& d3d_input_claim() {
  static D3DInputClaim claim;
  return claim;
}

inline uint64_t d3d_input_next_owner() {
  static std::atomic<uint64_t> next{1};
  return next.fetch_add(1, std::memory_order_relaxed);
}

inline void d3d_input_publish(uint64_t owner, uint64_t luid) {
  auto& claim = d3d_input_claim();
  std::lock_guard<std::mutex> lock(claim.mutex);
  claim.owner = owner;
  claim.luid = luid;
}

inline void d3d_input_withdraw(uint64_t owner) {
  auto& claim = d3d_input_claim();
  std::lock_guard<std::mutex> lock(claim.mutex);
  if (claim.owner == owner) {
    claim.owner = 0;
    claim.luid = 0;
  }
}

// Share start: no encoder of the new share has claimed anything yet.
inline void d3d_input_reset() {
  auto& claim = d3d_input_claim();
  std::lock_guard<std::mutex> lock(claim.mutex);
  claim.owner = 0;
  claim.luid = 0;
}

inline uint64_t d3d_input_active_luid() {
  auto& claim = d3d_input_claim();
  std::lock_guard<std::mutex> lock(claim.mutex);
  return claim.luid;
}

// The adapter whose encoder failed with texture input. Texture input
// is not tried there again until the app restarts: a driver that takes the
// D3D manager and then rejects or starves on texture samples would otherwise
// cost every later share a failed start.
inline std::atomic<uint64_t>& d3d_input_failed() {
  static std::atomic<uint64_t> luid{0};
  return luid;
}

// What that failure reported, so later shares' stage 12 carries it too.
inline std::atomic<uint32_t>& d3d_input_failed_hr() {
  static std::atomic<uint32_t> hr{0};
  return hr;
}

// The MFT takes texture input on an allowlist of adapter vendors (AMD; NVENC
// takes NVIDIA's). Tests flip this to exercise the same path on whatever
// hardware MFT the machine has.
inline std::atomic<bool>& d3d_input_any_vendor() {
  static std::atomic<bool> any{false};
  return any;
}

// Tests only: fail the next texture-mode submission, to exercise the
// classic-encoder takeover on hardware whose MFT never fails by itself.
inline std::atomic<bool>& d3d_input_fail_next() {
  static std::atomic<bool> fail{false};
  return fail;
}

// Tests only: treat every MFT as an unknown vendor's (CBR, a cap sized for
// the ceiling), to run the paths for a driver that ignores live updates on
// hardware that has its own.
inline std::atomic<bool>& mft_test_unknown_vendor() {
  static std::atomic<bool> unknown{false};
  return unknown;
}

// Tests only: the classic enumeration starts at this candidate, to reach the
// MFT of an adapter Windows does not list first.
inline std::atomic<uint32_t>& mft_test_first_candidate() {
  static std::atomic<uint32_t> first{0};
  return first;
}

inline std::atomic<uint32_t>& screen_encoder_mode() {
  static std::atomic<uint32_t> mode{0};
  return mode;
}

// Per-share staff opt-ins. Zero is the production path.
inline std::atomic<uint32_t>& screen_experiment_flags() {
  static std::atomic<uint32_t> flags{0};
  return flags;
}

inline std::atomic<uint32_t>& nvenc_output_delay() {
  static std::atomic<uint32_t> delay{0};
  return delay;
}

// Defined inline (C++17) so both the encoder impl and the NvEncoder wrapper
// share one instance without a dedicated translation unit.
inline NvencTimingCounters& nvenc_timing() {
  // Static storage duration, so every counter (including the histogram array)
  // is zero-initialized before any dynamic initialization runs.
  static NvencTimingCounters counters;
  return counters;
}

inline uint64_t nvenc_now_us() {
  return std::chrono::duration_cast<std::chrono::microseconds>(
      std::chrono::steady_clock::now().time_since_epoch()).count();
}

class NvencActiveEncode {
 public:
  NvencActiveEncode() {
    const uint64_t now = nvenc_now_us();
    nvenc_timing().last_encode_start_us.store(now, std::memory_order_release);
    nvenc_timing().active_encode_us.store(now, std::memory_order_release);
  }
  ~NvencActiveEncode() {
    nvenc_timing().active_encode_us.store(0, std::memory_order_release);
  }
};

// Records one bitstream wait: sum, running maximum, and histogram bucket.
inline void nvenc_note_wait(uint64_t wait_us) {
  NvencTimingCounters& c = nvenc_timing();
  c.wait_us.fetch_add(wait_us, std::memory_order_relaxed);
  c.wait_frames.fetch_add(1, std::memory_order_relaxed);

  uint64_t prev_max = c.wait_max_us.load(std::memory_order_relaxed);
  while (wait_us > prev_max &&
         !c.wait_max_us.compare_exchange_weak(prev_max, wait_us,
                                              std::memory_order_relaxed)) {
  }

  uint32_t bucket = kNvencWaitBucketCount - 1;
  for (uint32_t i = 0; i < kNvencWaitBucketCount; ++i) {
    if (wait_us < kNvencWaitBucketUpperUs[i]) {
      bucket = i;
      break;
    }
  }
  c.wait_hist[bucket].fetch_add(1, std::memory_order_relaxed);
}

// Starts a new encoder output timeline. Without this reset, the first output
// of a later share measures all time since the previous share's final output
// and reports stopped time as an NVENC freeze in the new A/B arm.
inline void nvenc_note_encoder_start(uint64_t now_us) {
  nvenc_timing().last_output_us.store(now_us, std::memory_order_relaxed);
}

// Records how long one frame spent inside the encoder, submit to output.
inline void nvenc_note_latency(uint64_t latency_us) {
  NvencTimingCounters& c = nvenc_timing();
  c.latency_us.fetch_add(latency_us, std::memory_order_relaxed);
  c.latency_frames.fetch_add(1, std::memory_order_relaxed);
  uint64_t prev_max = c.latency_max_us.load(std::memory_order_relaxed);
  while (latency_us > prev_max &&
         !c.latency_max_us.compare_exchange_weak(prev_max, latency_us,
                                                 std::memory_order_relaxed)) {
  }
}

inline void nvenc_note_frame_age(uint64_t age_us) {
  NvencTimingCounters& c = nvenc_timing();
  c.frame_age_us.fetch_add(age_us, std::memory_order_relaxed);
  c.frame_age_frames.fetch_add(1, std::memory_order_relaxed);
  uint64_t prev_max = c.frame_age_max_us.load(std::memory_order_relaxed);
  while (age_us > prev_max &&
         !c.frame_age_max_us.compare_exchange_weak(prev_max, age_us,
                                                   std::memory_order_relaxed)) {
  }
}

inline void nvenc_note_pending_depth(uint64_t depth) {
  NvencTimingCounters& c = nvenc_timing();
  c.pending_depth.store(depth, std::memory_order_relaxed);
  uint64_t prev_max = c.pending_depth_max.load(std::memory_order_relaxed);
  while (depth > prev_max &&
         !c.pending_depth_max.compare_exchange_weak(prev_max, depth,
                                                    std::memory_order_relaxed)) {
  }
}

// No NVENC encoder exists any more: nothing is encoding or waiting.
inline void nvenc_note_encoder_released() {
  NvencTimingCounters& c = nvenc_timing();
  c.last_encode_start_us.store(0, std::memory_order_release);
  c.pending_depth.store(0, std::memory_order_relaxed);
}

inline void nvenc_note_frame_type_wait(uint64_t wait_us, bool keyframe) {
  if (wait_us == 0) {
    return;
  }
  NvencTimingCounters& c = nvenc_timing();
  auto& sum = keyframe ? c.key_wait_us : c.delta_wait_us;
  auto& maximum = keyframe ? c.key_wait_max_us : c.delta_wait_max_us;
  auto& frames = keyframe ? c.key_wait_frames : c.delta_wait_frames;
  sum.fetch_add(wait_us, std::memory_order_relaxed);
  frames.fetch_add(1, std::memory_order_relaxed);
  uint64_t previous = maximum.load(std::memory_order_relaxed);
  while (wait_us > previous &&
         !maximum.compare_exchange_weak(previous, wait_us,
                                        std::memory_order_relaxed)) {
  }
}

// `qp` is negative when the bitstream parser found none.
inline void nvenc_note_keyframe(int qp, uint64_t bytes) {
  if (qp < 0) {
    return;
  }
  NvencTimingCounters& c = nvenc_timing();
  const uint64_t value = static_cast<uint64_t>(qp);
  c.key_frames.fetch_add(1, std::memory_order_relaxed);
  c.key_qp_sum.fetch_add(value, std::memory_order_relaxed);
  c.key_bytes.fetch_add(bytes, std::memory_order_relaxed);
  uint64_t previous = c.key_qp_max.load(std::memory_order_relaxed);
  while (value > previous &&
         !c.key_qp_max.compare_exchange_weak(previous, value,
                                             std::memory_order_relaxed)) {
  }
}

// Records that encoded output appeared at `now_us` (steady clock), tracking
// the longest gap between consecutive outputs.
inline void nvenc_note_output(uint64_t now_us) {
  NvencTimingCounters& c = nvenc_timing();
  uint64_t prev = c.last_output_us.exchange(now_us, std::memory_order_relaxed);
  if (prev == 0 || now_us <= prev) {
    return;
  }
  uint64_t gap = now_us - prev;
  uint64_t prev_max = c.output_gap_max_us.load(std::memory_order_relaxed);
  while (gap > prev_max &&
         !c.output_gap_max_us.compare_exchange_weak(prev_max, gap,
                                                    std::memory_order_relaxed)) {
  }
}

}  // namespace livekit
