#pragma once

#include <cstdint>
#include <cstring>

namespace livekit_ffi {
enum class UploadFormat { NV12, I420, YV12, YUY2 };
struct UploadImage {
  UploadFormat format;
  unsigned width, height, num_planes, data_size;
  const unsigned int* pitches;
  const unsigned int* offsets;
};

// Validate the complete layout before touching it. Drivers can align each
// row independently; WebRTC's I420 input may also be padded or cropped.
inline bool copy_i420_to_image(const UploadImage& image, uint8_t* data,
                               int w, int h, const uint8_t* y, int sy,
                               const uint8_t* u, int su, const uint8_t* v, int sv) {
  if (!data || !y || !u || !v || w <= 0 || h <= 0 ||
      w > image.width || h > image.height) return false;
  const int cw = (w + 1) / 2, ch = (h + 1) / 2;
  if (sy < w || su < cw || sv < cw) return false;
  const auto fits = [&](unsigned i, unsigned bytes, unsigned rows) {
    return i < image.num_planes && image.pitches[i] >= bytes &&
        uint64_t(image.offsets[i]) + uint64_t(rows - 1) * image.pitches[i] +
            bytes <= image.data_size;
  };
  const auto row = [&](unsigned i, int r) {
    return data + image.offsets[i] + size_t(r) * image.pitches[i];
  };
  const auto copy = [&](unsigned plane, const uint8_t* src, int stride, int cols, int rows) {
    for (int r = 0; r < rows; ++r)
      std::memcpy(row(plane, r), src + size_t(r) * stride, cols);
  };
  switch (image.format) {
    case UploadFormat::NV12:
      if (!fits(0, w, h) || !fits(1, cw * 2, ch)) return false;
      copy(0, y, sy, w, h);
      for (int r = 0; r < ch; ++r) {
        auto* dst = row(1, r);
        for (int c = 0; c < cw; ++c) {
          dst[c * 2] = u[size_t(r) * su + c];
          dst[c * 2 + 1] = v[size_t(r) * sv + c];
        }
      }
      return true;
    case UploadFormat::I420:
    case UploadFormat::YV12: {
      if (!fits(0, w, h) || !fits(1, cw, ch) || !fits(2, cw, ch)) return false;
      const unsigned up = image.format == UploadFormat::I420 ? 1 : 2;
      copy(0, y, sy, w, h);
      copy(up, u, su, cw, ch);
      copy(3 - up, v, sv, cw, ch);
      return true;
    }
    case UploadFormat::YUY2:
      if (!fits(0, cw * 4, h)) return false;
      for (int r = 0; r < h; ++r) {
        auto* dst = row(0, r);
        const auto* yy = y + size_t(r) * sy;
        for (int c = 0; c < cw; ++c) {
          dst[c*4] = yy[2*c];
          dst[c*4+1] = u[size_t(r/2) * su + c];
          dst[c*4+2] = yy[2*c+1 < w ? 2*c+1 : 2*c];
          dst[c*4+3] = v[size_t(r/2) * sv + c];
        }
      }
      return true;
    default:
      return false;
  }
}
}  // namespace livekit_ffi
