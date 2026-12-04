// CPU-only: validate exact pixels, U/V order and untouched padding without a VA driver.
#include "../src/vaapi/vaapi_i420_upload.h"
#include <array>
#include <cassert>

int main() {
  using namespace livekit_ffi;
  const uint8_t y[] = {1,2,3,0, 4,5,6,0, 7,8,9,0};
  const uint8_t u[] = {10,11,0, 12,13,0};
  const uint8_t v[] = {20,21,0,0, 22,23,0,0};
  unsigned pitches[] = {10,6,5}, offsets[] = {2,36,52};
  for (auto format : {UploadFormat::NV12, UploadFormat::I420,
                      UploadFormat::YV12, UploadFormat::YUY2}) {
    std::array<uint8_t, 68> out, expected;
    out.fill(0xee);
    expected = out;
    UploadImage image{format,3,3,3,unsigned(out.size()),pitches,offsets};
    for (int r = 0; r < 3; ++r) {
      uint8_t* dst = expected.data() + 2 + r * 10;
      if (format == UploadFormat::YUY2) {
        for (int c = 0; c < 2; ++c) {
          dst[c*4] = y[r*4+c*2]; dst[c*4+2] = y[r*4+(c ? 2 : 1)];
          dst[c*4+1] = u[(r/2)*3+c]; dst[c*4+3] = v[(r/2)*4+c];
        }
      } else {
        std::memcpy(dst, y + r*4, 3);
      }
    }
    if (format != UploadFormat::YUY2) {
      for (int r = 0; r < 2; ++r) for (int c = 0; c < 2; ++c) {
        if (format == UploadFormat::NV12) {
          expected[36+r*6+c*2] = u[r*3+c]; expected[37+r*6+c*2] = v[r*4+c];
        } else {
          expected[36+r*6+c] = format == UploadFormat::I420 ? u[r*3+c] : v[r*4+c];
          expected[52+r*5+c] = format == UploadFormat::I420 ? v[r*4+c] : u[r*3+c];
        }
      }
    }
    assert(copy_i420_to_image(image,out.data(),3,3,y,4,u,3,v,4));
    assert(out == expected);
    out.fill(0xee); expected = out;
    image.data_size = 12;
    assert(!copy_i420_to_image(image,out.data(),3,3,y,4,u,3,v,4));
    assert(out == expected);
  }
}
