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

#include "livekit/rtp_sender.h"
#include "livekit/jsep.h"

#include "rust/cxx.h"
#include "webrtc-sys/src/rtp_sender.rs.h"

namespace livekit_ffi {



RtpSender::RtpSender(
    std::shared_ptr<RtcRuntime> rtc_runtime,
    webrtc::scoped_refptr<webrtc::RtpSenderInterface> sender,
    webrtc::scoped_refptr<webrtc::PeerConnectionInterface> peer_connection)
    : rtc_runtime_(rtc_runtime),
      sender_(std::move(sender)),
      peer_connection_(std::move(peer_connection)) {}

bool RtpSender::set_track(std::shared_ptr<MediaStreamTrack> track) const {
  return sender_->SetTrack(track->rtc_track().get());
}

std::shared_ptr<MediaStreamTrack> RtpSender::track() const {
  return rtc_runtime_->get_or_create_media_stream_track(sender_->track());
}

uint32_t RtpSender::ssrc() const {
  return sender_->ssrc();
}

void RtpSender::get_stats(
    rust::Box<SenderContext> ctx,
    rust::Fn<void(rust::Box<SenderContext>, rust::String)> on_stats) const {
  auto observer =
      webrtc::make_ref_counted<NativeRtcStatsCollector<SenderContext>>(std::move(ctx), on_stats);
  peer_connection_->GetStats(sender_, observer);
}

MediaType RtpSender::media_type() const {
  return static_cast<MediaType>(sender_->media_type());
}

rust::String RtpSender::id() const {
  return sender_->id();
}

rust::Vec<rust::String> RtpSender::stream_ids() const {
  rust::Vec<rust::String> vec;
  for (auto str : sender_->stream_ids())
    vec.push_back(str);

  return vec;
}

void RtpSender::set_streams(const rust::Vec<rust::String>& stream_ids) const {
  std::vector<std::string> std_stream_ids(stream_ids.begin(), stream_ids.end());
  sender_->SetStreams(std_stream_ids);
}

rust::Vec<RtpEncodingParameters> RtpSender::init_send_encodings() const {
  rust::Vec<RtpEncodingParameters> encodings;
  for (auto encoding : sender_->init_send_encodings())
    encodings.push_back(to_rust_rtp_encoding_parameters(encoding));
  return encodings;
}

RtpParameters RtpSender::get_parameters() const {
  return to_rust_rtp_parameters(sender_->GetParameters());
}

void RtpSender::set_parameters(RtpParameters params) const {
  auto error = sender_->SetParameters(to_native_rtp_parameters(params));
  if (!error.ok())
    throw BridgeException(serialize_error(to_error(error)));
}

void RtpSender::set_degradation_preference(bool has_value,
                                           DegradationPreference value) const {
  // Read-modify-write the live native parameters so transaction_id and
  // encodings survive. libwebrtc's SetParameters rejects any RtpParameters
  // whose transaction_id or encodings don't match the last GetParameters, so
  // this must stay entirely on the native object and never round-trip through
  // the lossy FFI RtpParameters struct.
  webrtc::RtpParameters params = sender_->GetParameters();
  if (has_value) {
    params.degradation_preference =
        static_cast<webrtc::DegradationPreference>(value);
  } else {
    params.degradation_preference.reset();
  }
  auto error = sender_->SetParameters(params);
  if (!error.ok())
    throw BridgeException(serialize_error(to_error(error)));
}

void RtpSender::set_encoding_max_bitrate(bool has_value,
                                         int32_t bitrate_bps) const {
  // Same read-modify-write discipline as set_degradation_preference above:
  // native SetParameters rejects any RtpParameters whose transaction_id or
  // encodings don't match the last GetParameters, so the ceiling is edited on
  // the live object and never round-tripped through the lossy FFI struct.
  //
  // This is deliberately a rate change, not a reconfiguration. libwebrtc's
  // RequiresEncoderReset() ignores max_bitrate, so the new ceiling reaches the
  // encoder through SetRates without a re-InitEncode, without dropping the
  // NVENC session, and without renegotiating the peer connection. Callers use
  // it to shed bitrate under load on a live share.
  webrtc::RtpParameters params = sender_->GetParameters();
  for (auto& encoding : params.encodings) {
    if (has_value) {
      encoding.max_bitrate_bps = bitrate_bps;
    } else {
      encoding.max_bitrate_bps.reset();
    }
  }
  auto error = sender_->SetParameters(params);
  if (!error.ok())
    throw BridgeException(serialize_error(to_error(error)));
}

bool RtpSender::set_encoding_limits(
    const rust::Vec<RtpEncodingParameters>& limits) const {
  // Keep negotiated codec, RTX, priority and other native-only parameters
  // intact. A reconnect can replace the sender between sampling and applying.
  auto params = sender_->GetParameters();
  if (params.encodings.size() != limits.size() || limits.empty())
    return false;
  for (size_t i = 0; i < limits.size(); ++i) {
    auto& encoding = params.encodings[i];
    const auto& limit = limits[i];
    if (!limit.has_ssrc || encoding.ssrc != limit.ssrc ||
        encoding.rid != std::string(limit.rid))
      return false;
    encoding.active = limit.active;
    if (limit.has_max_bitrate_bps)
      encoding.max_bitrate_bps = limit.max_bitrate_bps;
    else
      encoding.max_bitrate_bps.reset();
  }
  auto error = sender_->SetParameters(params);
  if (!error.ok())
    throw BridgeException(serialize_error(to_error(error)));
  return true;
}

}  // namespace livekit_ffi
