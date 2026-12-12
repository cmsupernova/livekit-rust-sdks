// Standalone Windows hardware test. Requires a real NVIDIA encoder and
// the same CUDA and WebRTC libraries as webrtc-sys. No capture or network.
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <thread>

#include "api/environment/environment_factory.h"
#include "api/video/nv12_buffer.h"
#include "api/video_codecs/video_encoder_software_fallback_wrapper.h"
#include "livekit/nvenc_timing.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "../src/nvidia/nvidia_encoder_factory.h"
#include "../src/nvidia/h264_encoder_impl.h"

#define REQUIRE(expr) do { if (!(expr)) { \
  std::fprintf(stderr, "Failed line %d: %s\n", __LINE__, #expr); \
  std::exit(1); } } while (false)

namespace webrtc {
// Replace only the next submit in a real, initialized session. There is
// no fault injection branch or process-global test knob in the encoder.
struct NvencTestPeer {
  static void RefuseNext(VideoEncoder& encoder, NVENCSTATUS status) {
    auto& hw = static_cast<NvidiaH264EncoderImpl&>(encoder);
    submit = &hw.encoder_->m_nvenc.nvEncEncodePicture;
    original = *submit;
    refusal = status;
    *submit = Refuse;
  }
  static bool Async(VideoEncoder& encoder) {
    return static_cast<NvidiaH264EncoderImpl&>(encoder)
        .encoder_->m_initializeParams.enableEncodeAsync != 0;
  }
  static void AgeBusyPeriod(VideoEncoder& encoder) {
    auto& hw = static_cast<NvidiaH264EncoderImpl&>(encoder);
    REQUIRE(hw.busy_since_us_);
    hw.busy_since_us_ -= 4000000;
  }

  static NVENCSTATUS NVENCAPI Refuse(void*, NV_ENC_PIC_PARAMS*) {
    *submit = original;
    return refusal;
  }
  static inline PNVENCENCODEPICTURE* submit;
  static inline PNVENCENCODEPICTURE original;
  static inline NVENCSTATUS refusal;
};
}  // namespace webrtc

namespace {
using namespace webrtc;

class Sink : public EncodedImageCallback {
 public:
  Result OnEncodedImage(const EncodedImage& image, const CodecSpecificInfo*) override {
    REQUIRE(image.size() > 0);
    REQUIRE(image.RtpTimestamp() == expected_timestamp);
    if (!first) {
      first = image.GetEncodedData();
      original.assign(image.begin(), image.end());
    }
    ++frames;
    key = image._frameType == VideoFrameType::kVideoFrameKey;
    return Result(Result::OK);
  }
  scoped_refptr<EncodedImageBufferInterface> first;
  std::vector<uint8_t> original;
  uint32_t expected_timestamp = 0;
  int frames = 0;
  bool key = false;
};

scoped_refptr<VideoFrameBuffer> CheckQueuedTexture(uint64_t luid) {
  using Microsoft::WRL::ComPtr;
  auto adapter = livekit_ffi::FindAdapterByLuid(luid);
  ComPtr<ID3D11Device> device;
  ComPtr<ID3D11DeviceContext> context;
  REQUIRE(SUCCEEDED(D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr, 0,
      nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &context)));
  D3D11_TEXTURE2D_DESC td{};
  td.Width = 1920;
  td.Height = 1080;
  td.MipLevels = td.ArraySize = td.SampleDesc.Count = 1;
  td.Format = DXGI_FORMAT_NV12;
  td.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
  td.MiscFlags = D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;
  ComPtr<ID3D11Texture2D> texture;
  REQUIRE(SUCCEEDED(device->CreateTexture2D(&td, nullptr, &texture)));
  ComPtr<IDXGIKeyedMutex> mutex;
  REQUIRE(SUCCEEDED(texture.As(&mutex)));
  // Other producers do not install a lease marker.
  REQUIRE(livekit_ffi::D3D11TextureBuffer::Create(
      texture.Get(), nullptr, 1, luid, td.Width, td.Height));
  // Use the producer's wire format, not a pointer into the producer.
  constexpr GUID lease = {0x33ad49d6, 0xd023, 0x49be,
      {0xa9, 0x61, 0x34, 0x9b, 0xc3, 0xfa, 0x6a, 0x87}};
  UINT held = 0;
  REQUIRE(SUCCEEDED(texture->SetPrivateData(lease, sizeof(held), &held)));
  auto write = [&](uint8_t value) {
    UINT size = sizeof(held);
    REQUIRE(SUCCEEDED(texture->GetPrivateData(lease, &size, &held)));
    if (held) return false;
    REQUIRE(mutex->AcquireSync(0, 1000) == S_OK);
    std::vector<uint8_t> data(td.Width * td.Height * 3 / 2, value);
    context->UpdateSubresource(texture.Get(), 0, nullptr, data.data(), td.Width, 0);
    REQUIRE(mutex->ReleaseSync(0) == S_OK);
    context->Flush();
    return true;
  };
  REQUIRE(write(47));
  auto queued = livekit_ffi::D3D11TextureBuffer::Create(
      texture.Get(), nullptr, 1, luid, td.Width, td.Height);
  REQUIRE(queued);
  auto retained = queued;
  queued = nullptr;
  REQUIRE(!write(141));
  auto delayed = retained->ToI420();
  REQUIRE(delayed);
  std::printf("Delayed read: %u, original: 47\n", unsigned(delayed->DataY()[0]));
  REQUIRE(delayed->DataY()[0] == 47);
  retained = nullptr;
  REQUIRE(write(141));
  return livekit_ffi::D3D11TextureBuffer::Create(
      texture.Get(), nullptr, 1, luid, td.Width, td.Height);
}

void Exercise(uint64_t luid, bool timeout = false) {
  livekit::d3d_input_requested().store(luid);
  const auto env = CreateEnvironment();
  NvidiaVideoEncoderFactory factory;
  Sink sink;
  auto encoder = factory.Create(env, factory.GetSupportedFormats().front());
  REQUIRE(encoder);
  auto* hardware = encoder.get();
  if (timeout) {
    encoder = CreateVideoEncoderSoftwareFallbackWrapper(
        env, CreateH264Encoder(env), std::move(encoder), false);
  }
  VideoCodec codec{};
  codec.codecType = kVideoCodecH264;
  codec.width = 1920;
  codec.height = 1080;
  codec.maxFramerate = 60;
  codec.startBitrate = 16000;
  codec.minBitrate = 300;
  codec.maxBitrate = 16000;
  codec.mode = VideoCodecMode::kScreensharing;
  *codec.H264() = VideoEncoder::GetDefaultH264Settings();
  VideoEncoder::Settings settings(VideoEncoder::Capabilities(false), 4, 1200);
  REQUIRE(encoder->RegisterEncodeCompleteCallback(&sink) == WEBRTC_VIDEO_CODEC_OK);
  REQUIRE(encoder->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
  REQUIRE(livekit::d3d_input_active_luid() == luid);
  scoped_refptr<VideoFrameBuffer> native;
  if (luid) {
    native = CheckQueuedTexture(luid);
    REQUIRE(native);
  }
  auto rate = [&](uint32_t bps, int fps) {
    VideoBitrateAllocation allocation;
    REQUIRE(allocation.SetBitrate(0, 0, bps));
    encoder->SetRates(VideoEncoder::RateControlParameters(allocation, fps));
  };
  auto submit = [&](int i, VideoFrameType type) {
    // Alternate native layout and different pitches to exercise scratch reuse.
    auto pixels = NV12Buffer::Create(codec.width, codec.height, codec.width,
                                     codec.width + (i % 2) * 32);
    std::memset(pixels->MutableDataY(), 40 + i, pixels->StrideY() * codec.height);
    std::memset(pixels->MutableDataUV(), 128, pixels->StrideUV() * codec.height / 2);
    sink.expected_timestamp = 90000 + 1500 * i;
    scoped_refptr<VideoFrameBuffer> input = pixels;
    if (native && i % 4 == 0) input = native;
    auto frame = VideoFrame::Builder().set_video_frame_buffer(input)
        .set_timestamp_us(1000000 + 16667 * i)
        .set_rtp_timestamp(sink.expected_timestamp).build();
    const std::vector<VideoFrameType> types{type};
    return encoder->Encode(frame, &types);
  };
  for (int i = 0; i < 16; ++i) {
    if (i == 4) {
      rate(0, 60);
      REQUIRE(submit(i, VideoFrameType::kVideoFrameKey) == WEBRTC_VIDEO_CODEC_NO_OUTPUT);
      rate(4000000, 30);
      REQUIRE(submit(i, VideoFrameType::kEmptyFrame) == WEBRTC_VIDEO_CODEC_NO_OUTPUT);
    }
    if (i == 8) rate(16000000, 60);
    REQUIRE(submit(i, VideoFrameType::kVideoFrameDelta) == WEBRTC_VIDEO_CODEC_OK);
    REQUIRE(sink.frames == i + 1);
    if (i == 0 || i == 4) REQUIRE(sink.key);
  }
  if (timeout) {
    REQUIRE(NvencTestPeer::Async(*hardware));
    // Simulate a driver accepting a picture but never signaling completion.
    // No GPU hang or driver reset is needed. Run last: NVENC is quarantined.
    NvencTestPeer::RefuseNext(*hardware, NV_ENC_SUCCESS);
    const auto start = std::chrono::steady_clock::now();
    REQUIRE(submit(16, VideoFrameType::kVideoFrameKey) == WEBRTC_VIDEO_CODEC_OK);
    const auto elapsed = std::chrono::steady_clock::now() - start;
    REQUIRE(elapsed >= std::chrono::seconds(3) && elapsed < std::chrono::seconds(6));
    REQUIRE(!encoder->GetEncoderInfo().is_hardware_accelerated);
    REQUIRE(livekit::d3d_input_active_luid() == 0);
    REQUIRE(sink.frames == 17 && sink.key);
    REQUIRE(submit(18, VideoFrameType::kVideoFrameDelta) == WEBRTC_VIDEO_CODEC_OK);
    REQUIRE(sink.frames == 18);
    REQUIRE(encoder->Release() == WEBRTC_VIDEO_CODEC_OK);
    std::printf("Timeout: WebRTC resumed in software in %lld ms\n",
        static_cast<long long>(std::chrono::duration_cast<std::chrono::milliseconds>(elapsed).count()));
    return;
  }
  NvencTestPeer::RefuseNext(*encoder, NV_ENC_ERR_ENCODER_BUSY);
  REQUIRE(submit(16, VideoFrameType::kVideoFrameKey) == WEBRTC_VIDEO_CODEC_NO_OUTPUT);
  REQUIRE(sink.frames == 16);
  REQUIRE(submit(17, VideoFrameType::kVideoFrameDelta) == WEBRTC_VIDEO_CODEC_OK);
  REQUIRE(sink.frames == 17 && sink.key);
  if (luid) {
    NvencTestPeer::RefuseNext(*encoder, NV_ENC_ERR_ENCODER_BUSY);
    REQUIRE(submit(18, VideoFrameType::kVideoFrameDelta) == WEBRTC_VIDEO_CODEC_NO_OUTPUT);
    NvencTestPeer::AgeBusyPeriod(*encoder);
    NvencTestPeer::RefuseNext(*encoder, NV_ENC_ERR_ENCODER_BUSY);
  } else {
    NvencTestPeer::RefuseNext(*encoder, NV_ENC_ERR_GENERIC);
  }
  REQUIRE(submit(19, VideoFrameType::kVideoFrameDelta) == WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE);
  REQUIRE(livekit::d3d_input_active_luid() == 0);
  REQUIRE(submit(20, VideoFrameType::kVideoFrameDelta) == WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE);
  REQUIRE(sink.frames == 17);
  REQUIRE(encoder->Release() == WEBRTC_VIDEO_CODEC_OK);
  REQUIRE(encoder->Release() == WEBRTC_VIDEO_CODEC_OK);
  REQUIRE(livekit::d3d_input_active_luid() == 0);
  REQUIRE(sink.first->size() == sink.original.size());
  REQUIRE(!std::memcmp(sink.first->data(), sink.original.data(), sink.original.size()));
  std::printf("%s: %d frames, resume IDR, retained packet, busy retry and fallback OK\n",
              luid ? "D3D11" : "CUDA", sink.frames);
}
}  // namespace

int main() {
  auto* cuda = livekit_ffi::CudaContext::GetInstance();
  REQUIRE(cuda->Initialize());
  const auto context = cuda->GetContext();
  REQUIRE(context);
  std::thread second([&] {
    REQUIRE(cuda->Initialize());
    REQUIRE(cuda->GetContext() == context);
  });
  second.join();
  REQUIRE(cuda->GetContext() == context);
  Exercise(0);
  uint64_t luid = 0;
  unsigned int mask = 0;
  REQUIRE(cuDeviceGetLuid(reinterpret_cast<char*>(&luid), &mask, 0) == CUDA_SUCCESS);
  REQUIRE(luid);
  Exercise(luid);
  Exercise(luid, true);
}
