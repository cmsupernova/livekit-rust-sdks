#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>

#include "api/array_view.h"
#include "common_video/h264/h264_common.h"
#include "rtc_base/bitstream_reader.h"

namespace livekit {

// Some drivers accept a profile request but silently select a different
// profile. Validate what will actually go on the wire. Never "fix" a plain
// High SPS by overwriting constraint flags. Check each IDR independently,
// including the parameter sets a transform supplied out of band.
inline bool CheckConstrainedHigh(const uint8_t* data, size_t size,
                                 uint8_t max_level, bool header_only) {
  if (!data || size < 5)
    return false;
  bool sps = false;
  bool idr = false;
  bool slice = false;
  for (const auto& nalu :
       webrtc::H264::FindNaluIndices(webrtc::MakeArrayView(data, size))) {
    if (!nalu.payload_size)
      return false;
    const auto* payload = data + nalu.payload_start_offset;
    if (payload[0] & 0x80)
      return false;
    const auto type = webrtc::H264::ParseNaluType(payload[0]);
    if (type == webrtc::H264::kSps) {
      if (nalu.payload_size < 5 || payload[1] != 0x64 || payload[2] != 0x0c ||
          !payload[3] || payload[3] > max_level)
        return false;
      sps = true;
    } else if (type == webrtc::H264::kSlice || type == webrtc::H264::kIdr) {
      if (header_only || nalu.payload_size < 2)
        return false;
      // Only the first two ue(v) fields are needed; don't copy a whole
      // frame just to check for unexpected B slices.
      const auto prefix = webrtc::H264::ParseRbsp(webrtc::MakeArrayView(
          payload + 1, std::min<size_t>(nalu.payload_size - 1, 16)));
      webrtc::BitstreamReader reader(prefix);
      static_cast<void>(reader.ReadExponentialGolomb());  // first_mb_in_slice
      const uint32_t kind = reader.ReadExponentialGolomb();
      if (!reader.Ok() ||
          (kind != 2 && kind != 7 &&
           (type == webrtc::H264::kIdr || (kind != 0 && kind != 5))))
        return false;  // Only I (or P outside an IDR).
      idr |= type == webrtc::H264::kIdr;
      slice = true;
    } else if (type < 6 || type > 12) {
      // No partitioned, auxiliary or extension slices on this profile.
      return false;
    }
  }
  return header_only ? sps : slice && (!idr || sps);
}

}  // namespace livekit
