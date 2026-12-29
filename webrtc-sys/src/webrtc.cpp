/*
 * Copyright 2025 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#include "livekit/webrtc.h"

#include <algorithm>
#include <atomic>
#include <cmath>
#include <iostream>
#include <memory>

#include "livekit/nvenc_timing.h"
#include "livekit/mft_timing.h"
#include "livekit/audio_track.h"
#include "livekit/media_stream_track.h"
#include "livekit/rtp_receiver.h"
#include "livekit/rtp_sender.h"
#include "livekit/video_track.h"
#include "rtc_base/logging.h"
#include "rtc_base/crypto_random.h"
#include "rtc_base/synchronization/mutex.h"

#ifdef WEBRTC_WIN
#include "rtc_base/win32.h"
#endif

namespace livekit_ffi {

static webrtc::Mutex g_mutex{};
// Can't be atomic, we're using a Mutex because we need to wait for the
// execution of the first init
static uint32_t g_release_counter(0);

RtcRuntime::RtcRuntime() {
  RTC_LOG(LS_VERBOSE) << "RtcRuntime()";

  {
    // Not the best way to do it...
    webrtc::MutexLock lock(&g_mutex);
    if (g_release_counter == 0) {
      RTC_CHECK(webrtc::InitializeSSL()) << "Failed to InitializeSSL()";

#ifdef WEBRTC_WIN
      WSADATA data;
      WSAStartup(MAKEWORD(1, 0), &data);
#endif
    }
    g_release_counter++;
  }

  network_thread_ = webrtc::Thread::CreateWithSocketServer();
  network_thread_->SetName("network_thread", &network_thread_);
  network_thread_->Start();
  worker_thread_ = webrtc::Thread::Create();
  worker_thread_->SetName("worker_thread", &worker_thread_);
  worker_thread_->Start();
  signaling_thread_ = webrtc::Thread::Create();
  signaling_thread_->SetName("signaling_thread", &signaling_thread_);
  signaling_thread_->Start();
}

RtcRuntime::~RtcRuntime() {
  RTC_LOG(LS_VERBOSE) << "~RtcRuntime()";

  worker_thread_->Stop();
  signaling_thread_->Stop();
  network_thread_->Stop();

  {
    webrtc::MutexLock lock(&g_mutex);
    g_release_counter--;
    if (g_release_counter == 0) {
      RTC_CHECK(webrtc::CleanupSSL()) << "Failed to CleanupSSL()";

#ifdef WEBRTC_WIN
      WSACleanup();
#endif
    }
  }
}

webrtc::Thread* RtcRuntime::network_thread() const {
  return network_thread_.get();
}

webrtc::Thread* RtcRuntime::worker_thread() const {
  return worker_thread_.get();
}

webrtc::Thread* RtcRuntime::signaling_thread() const {
  return signaling_thread_.get();
}

std::shared_ptr<MediaStreamTrack> RtcRuntime::get_or_create_media_stream_track(
    webrtc::scoped_refptr<webrtc::MediaStreamTrackInterface> rtc_track) {
  webrtc::MutexLock lock(&mutex_);
  for (std::weak_ptr<MediaStreamTrack> weak_existing_track :
       media_stream_tracks_) {
    if (std::shared_ptr<MediaStreamTrack> existing_track =
            weak_existing_track.lock()) {
      if (existing_track->rtc_track() == rtc_track) {
        return existing_track;
      }
    }
  }

  if (rtc_track->kind() == webrtc::MediaStreamTrackInterface::kVideoKind) {
    std::shared_ptr<VideoTrack> video_track =
        std::shared_ptr<VideoTrack>(new VideoTrack(
            shared_from_this(),
            webrtc::scoped_refptr<webrtc::VideoTrackInterface>(
                static_cast<webrtc::VideoTrackInterface*>(rtc_track.get()))));

    media_stream_tracks_.push_back(
        std::static_pointer_cast<MediaStreamTrack>(video_track));
    return video_track;
  } else {
    std::shared_ptr<AudioTrack> audio_track =
        std::shared_ptr<AudioTrack>(new AudioTrack(
            shared_from_this(),
            webrtc::scoped_refptr<webrtc::AudioTrackInterface>(
                static_cast<webrtc::AudioTrackInterface*>(rtc_track.get()))));

    media_stream_tracks_.push_back(
        std::static_pointer_cast<MediaStreamTrack>(audio_track));
    return audio_track;
  }
}

std::shared_ptr<AudioTrack> RtcRuntime::get_or_create_audio_track(
    webrtc::scoped_refptr<webrtc::AudioTrackInterface> track) {
  return std::static_pointer_cast<AudioTrack>(
      get_or_create_media_stream_track(track));
}

std::shared_ptr<VideoTrack> RtcRuntime::get_or_create_video_track(
    webrtc::scoped_refptr<webrtc::VideoTrackInterface> track) {
  return std::static_pointer_cast<VideoTrack>(
      get_or_create_media_stream_track(track));
}

LogSink::LogSink(
    rust::Fn<void(rust::String message, LoggingSeverity severity)> fnc)
    : fnc_(fnc) {
  // Not LS_VERBOSE: at that level dcSCTP hex-dumps every SCTP packet
  // (TextPcapPacketObserver), which costs most of the network thread.
  webrtc::LogMessage::AddLogToStream(this, webrtc::LoggingSeverity::LS_INFO);
}

LogSink::~LogSink() {
  webrtc::LogMessage::RemoveLogToStream(this);
}

void LogSink::OnLogMessage(const std::string& message,
                           webrtc::LoggingSeverity severity) {
  fnc_(rust::String::lossy(message), static_cast<LoggingSeverity>(severity));
}

std::unique_ptr<LogSink> new_log_sink(
    rust::Fn<void(rust::String, LoggingSeverity)> fnc) {
  return std::make_unique<LogSink>(fnc);
}

livekit_ffi::NvencTiming nvenc_timing_take() {
  auto& c = livekit::nvenc_timing();
  livekit_ffi::NvencTiming out{};
  const auto now = livekit::nvenc_now_us();
  const auto active = c.active_encode_us.load(std::memory_order_acquire);
  const auto last_output = c.last_output_us.load(std::memory_order_relaxed);
  // Ignore a call completion/restart racing this snapshot.
  if (active != 0 && active <= now &&
      active == c.active_encode_us.load(std::memory_order_acquire)) {
    out.active_encode_age_us = now - active;
    if (last_output != 0 && last_output <= now) out.active_output_gap_us = now - last_output;
  }
  out.copy_us = c.copy_us.exchange(0, std::memory_order_relaxed);
  out.submit_us = c.submit_us.exchange(0, std::memory_order_relaxed);
  out.wait_us = c.wait_us.exchange(0, std::memory_order_relaxed);
  out.wait_frames = c.wait_frames.exchange(0, std::memory_order_relaxed);
  out.frames = c.frames.exchange(0, std::memory_order_relaxed);
  out.wait_max_us = c.wait_max_us.exchange(0, std::memory_order_relaxed);
  out.output_gap_max_us =
      c.output_gap_max_us.exchange(0, std::memory_order_relaxed);

  uint64_t counts[livekit::kNvencWaitBucketCount];
  uint64_t total = 0;
  for (uint32_t i = 0; i < livekit::kNvencWaitBucketCount; ++i) {
    counts[i] = c.wait_hist[i].exchange(0, std::memory_order_relaxed);
    total += counts[i];
  }
  // Bucket edge containing the requested rank. Reported as an upper bound
  // (never interpolated into a precision the histogram does not have) and
  // clamped to the observed maximum so a sparse window cannot report a
  // percentile above anything that actually happened.
  auto percentile = [&](double p) -> uint64_t {
    if (total == 0) {
      return 0;
    }
    // Nearest-rank percentile uses ceil(N * p). Flooring materially
    // under-reports p95 in the small samples produced by a two-second window
    // (for N=2, floor picked the first observation instead of the second).
    uint64_t rank = static_cast<uint64_t>(
        std::ceil(static_cast<double>(total) * p));
    uint64_t seen = 0;
    for (uint32_t i = 0; i < livekit::kNvencWaitBucketCount; ++i) {
      seen += counts[i];
      if (seen >= rank) {
        uint64_t edge = livekit::kNvencWaitBucketUpperUs[i];
        return out.wait_max_us > 0 && edge > out.wait_max_us ? out.wait_max_us
                                                             : edge;
      }
    }
    return out.wait_max_us;
  };
  out.wait_p50_us = percentile(0.50);
  out.wait_p95_us = percentile(0.95);
  out.latency_us = c.latency_us.exchange(0, std::memory_order_relaxed);
  out.latency_max_us = c.latency_max_us.exchange(0, std::memory_order_relaxed);
  out.latency_frames = c.latency_frames.exchange(0, std::memory_order_relaxed);
  out.frame_age_us = c.frame_age_us.exchange(0, std::memory_order_relaxed);
  out.frame_age_max_us =
      c.frame_age_max_us.exchange(0, std::memory_order_relaxed);
  out.frame_age_frames =
      c.frame_age_frames.exchange(0, std::memory_order_relaxed);
  out.pending_depth = c.pending_depth.load(std::memory_order_relaxed);
  // Restart the window's maximum at the current depth, not zero: frames
  // still held at the boundary are part of the next window too.
  out.pending_depth_max = c.pending_depth_max.exchange(
      out.pending_depth, std::memory_order_relaxed);
  out.key_wait_us = c.key_wait_us.exchange(0, std::memory_order_relaxed);
  out.key_wait_max_us =
      c.key_wait_max_us.exchange(0, std::memory_order_relaxed);
  out.key_wait_frames =
      c.key_wait_frames.exchange(0, std::memory_order_relaxed);
  out.delta_wait_us = c.delta_wait_us.exchange(0, std::memory_order_relaxed);
  out.delta_wait_max_us =
      c.delta_wait_max_us.exchange(0, std::memory_order_relaxed);
  out.delta_wait_frames =
      c.delta_wait_frames.exchange(0, std::memory_order_relaxed);
  out.key_frames = c.key_frames.exchange(0, std::memory_order_relaxed);
  out.key_qp_sum = c.key_qp_sum.exchange(0, std::memory_order_relaxed);
  out.key_qp_max = c.key_qp_max.exchange(0, std::memory_order_relaxed);
  out.key_bytes = c.key_bytes.exchange(0, std::memory_order_relaxed);
  // Not drained: it describes the configuration this window ran under.
  out.output_delay = livekit::nvenc_output_delay().load(std::memory_order_relaxed);
  return out;
}

livekit_ffi::NvencEncodeState nvenc_encode_state() {
  auto& c = livekit::nvenc_timing();
  livekit_ffi::NvencEncodeState out{};
  const auto now = livekit::nvenc_now_us();
  const auto started = c.last_encode_start_us.load(std::memory_order_acquire);
  const auto active = c.active_encode_us.load(std::memory_order_acquire);
  out.since_start_us = started == 0 ? UINT64_MAX
                       : started <= now ? now - started
                                        : 0;
  if (active != 0 && active <= now) out.active_age_us = now - active;
  return out;
}

void nvenc_set_screen_profile(uint32_t profile) {
  // Unknown ids fall back to the shipped default rather than to whatever the
  // last share happened to set: a stale process-global is the one way this
  // could silently mislabel a measurement window.
  livekit::nvenc_screen_profile().store(profile > 4 ? 2 : profile,
                                        std::memory_order_relaxed);
}

livekit_ffi::MftDiag mft_diag_read() {
  auto& d = livekit::mft_diag();
  livekit_ffi::MftDiag out{};
  out.stage = d.stage.load(std::memory_order_relaxed);
  out.hr = d.hr.load(std::memory_order_relaxed);
  out.flags = d.flags.load(std::memory_order_relaxed);
  out.d3d_stage = d.d3d_stage.load(std::memory_order_relaxed);
  out.d3d_hr = d.d3d_hr.load(std::memory_order_relaxed);
  out.rate_asked = d.rate_asked.load(std::memory_order_relaxed);
  out.rate_reported = d.rate_reported.load(std::memory_order_relaxed);
  out.hrd_asked = d.hrd_asked.load(std::memory_order_relaxed);
  out.hrd_reported = d.hrd_reported.load(std::memory_order_relaxed);
  return out;
}

void screen_set_d3d_input_adapter(uint64_t luid) {
  livekit::d3d_input_requested().store(luid, std::memory_order_relaxed);
}

uint64_t screen_d3d_input_adapter() {
  return livekit::d3d_input_active_luid();
}

void screen_set_experiment_flags(uint32_t flags) {
  livekit::screen_experiment_flags().store(flags & 127u, std::memory_order_relaxed);
}

uint32_t screen_experiment_flags() {
  return livekit::screen_experiment_flags().load(std::memory_order_relaxed);
}

void screen_set_encoder_mode(uint32_t mode) {
  livekit::screen_encoder_mode().store(mode > 5 ? 0 : mode,
                                       std::memory_order_relaxed);
  // Every share start passes through here, which makes it the right place
  // to clear the previous MFT attempt. The encoder impl resets its own
  // diagnostics only when an MFT is actually constructed, so after one
  // failed MF arm every later NVENC/software session carried
  // `mft_stage=set-output-failed` in its stats line (seen across 19
  // consecutive healthy sessions in a field log). Registration bits (1, 2)
  // describe the process, not the attempt, and survive.
  auto& d = livekit::mft_diag();
  d.stage.store(0, std::memory_order_relaxed);
  d.hr.store(0, std::memory_order_relaxed);
  d.flags.fetch_and(3u, std::memory_order_relaxed);
  d.rate_asked.store(0, std::memory_order_relaxed);
  d.rate_reported.store(0, std::memory_order_relaxed);
  d.hrd_asked.store(0, std::memory_order_relaxed);
  d.hrd_reported.store(0, std::memory_order_relaxed);
  livekit::mft_d3d_stage(0, 0);
  // A previous share's encoder may still hold a claim while its connection
  // closes; this share's capturer must wait for its own encoder.
  livekit::d3d_input_reset();
  (void)mft_timing_take();
}

livekit_ffi::MftTiming mft_timing_take() {
  auto take_phase = [](livekit::MftPhase& phase) {
    livekit_ffi::MftPhaseTiming out{};
    out.total_us = phase.us.exchange(0, std::memory_order_relaxed);
    out.count = phase.count.exchange(0, std::memory_order_relaxed);
    out.max_us = phase.max_us.exchange(0, std::memory_order_relaxed);
    return out;
  };
  auto& timing = livekit::mft_timing();
  livekit_ffi::MftTiming out{};
  out.input_wait = take_phase(timing.input_wait);
  out.copy = take_phase(timing.copy);
  out.submit = take_phase(timing.submit);
  out.output_wait = take_phase(timing.output_wait);
  out.output = take_phase(timing.output);
  out.residence = take_phase(timing.residence);
  out.output_gap_max_us = timing.output_gap_max_us.exchange(0, std::memory_order_relaxed);
  out.pending = timing.pending.load(std::memory_order_relaxed);
  out.pending_max = timing.pending_max.exchange(out.pending, std::memory_order_relaxed);
  const auto oldest = timing.oldest_pending_us.load(std::memory_order_relaxed);
  const auto now = livekit::mft_now_us();
  out.oldest_pending_age_us = out.pending && oldest && now > oldest ? now - oldest : 0;
  out.dropped = timing.dropped.exchange(0, std::memory_order_relaxed);
  out.event_driven = timing.event_driven.load(std::memory_order_relaxed);
  out.texture_frames = timing.texture_frames.exchange(0, std::memory_order_relaxed);
  out.memory_frames = timing.memory_frames.exchange(0, std::memory_order_relaxed);
  return out;
}

void nvenc_set_output_delay(uint32_t delay) {
  // Bounded here rather than trusting the caller. Beyond a couple of frames
  // the added residency costs a live screen share more than the overlap wins,
  // and an unbounded value would let one bad call queue seconds of stale
  // screen history.
  livekit::nvenc_output_delay().store(delay > 3 ? 3 : delay,
                                      std::memory_order_relaxed);
}

rust::String create_random_uuid() {
  return webrtc::CreateRandomUuid();
}

}  // namespace livekit_ffi
