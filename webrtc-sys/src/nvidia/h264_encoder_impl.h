#ifndef WEBRTC_NVIDIA_H264_ENCODER_IMPL_H_
#define WEBRTC_NVIDIA_H264_ENCODER_IMPL_H_

#include <cuda.h>

#include <atomic>
#include <deque>
#include <memory>
#include <optional>
#include <vector>

#include "NvEncoder/NvEncoder.h"
#include "NvEncoder/NvEncoderCuda.h"

#if defined(_WIN32)
#include <d3d11.h>
#include <wrl/client.h>

#include "livekit/d3d11_texture_buffer.h"
#include "api/task_queue/task_queue_base.h"
#endif

#include "absl/container/inlined_vector.h"
#include "api/transport/rtp/dependency_descriptor.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_codec_constants.h"
#include "api/video_codecs/scalability_mode.h"
#include "api/video_codecs/video_encoder.h"
#include "common_video/h264/h264_bitstream_parser.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/svc/scalable_video_controller.h"
#include "modules/video_coding/utility/quality_scaler.h"

namespace webrtc {

class NvidiaH264EncoderImpl : public VideoEncoder {
  friend struct NvencTestPeer;

 public:
  struct LayerConfig {
    int simulcast_idx = 0;
    int width = -1;
    int height = -1;
    bool sending = true;
    bool key_frame_request = false;
    float max_frame_rate = 0;
    uint32_t target_bps = 0;
    uint32_t max_bps = 0;
    bool frame_dropping_on = false;
    int key_frame_interval = 0;
    int num_temporal_layers = 1;

    void SetStreamState(bool send_stream);
  };

 public:
  NvidiaH264EncoderImpl(const webrtc::Environment& env,
                           CUcontext context,
                           CUmemorytype memory_type,
                           NV_ENC_BUFFER_FORMAT nv_format,
                           const SdpVideoFormat& format);
  ~NvidiaH264EncoderImpl() override;

  int32_t InitEncode(const VideoCodec* codec_settings,
                     const Settings& settings) override;

  int32_t RegisterEncodeCompleteCallback(
      EncodedImageCallback* callback) override;

  int32_t Release() override;

  int32_t Encode(const VideoFrame& frame,
                 const std::vector<VideoFrameType>* frame_types) override;

  void SetRates(const RateControlParameters& rc_parameters) override;

  EncoderInfo GetEncoderInfo() const override;

 private:
  // Metadata of a frame handed to NVENC but not yet returned as a bitstream.
  //
  // With `nExtraOutputDelay > 0` the encoder buffers frames internally, so the
  // packet EncodeFrame hands back belongs to an EARLIER VideoFrame than the
  // one just submitted. Attaching the current frame timestamps to it would
  // corrupt RTP timing, A/V sync and every receiver-side delay estimate, and
  // would do so silently: the stream keeps playing, just wrong. Only the
  // fields the encoded image needs are kept, so a queued frame does not also
  // pin its pixel buffer out of libwebrtc's pool.
  struct PendingFrame {
    uint32_t rtp_timestamp = 0;
    int64_t ntp_time_ms = 0;
    int64_t render_time_ms = 0;
    ::webrtc::VideoRotation rotation = ::webrtc::kVideoRotation_0;
    std::optional<::webrtc::ColorSpace> color_space;
    int64_t submit_us = 0;
    // The frame's own timestamp, webrtc::TimeMicros() domain.
    int64_t frame_us = 0;
    bool forced_idr = false;
  };

  int32_t ProcessEncodedFrame(std::vector<uint8_t>& packet,
                              const PendingFrame& meta);
  // Creates encoder_ on D3D11 (d3d_) or CUDA, configures it from codec_ and
  // configuration_, and initializes it. On failure encoder_ is null.
  bool StartEncoder(bool d3d11);
  int32_t DeliverPackets(std::vector<std::vector<uint8_t>>& packets,
                         uint64_t wait_us);
#if defined(_WIN32)
  int32_t DrainReady();
  void ScheduleDrain();
  // Only the encoder sequence owns a session. Delayed drains hold a weak
  // token, invalidated before Release touches either the driver or callback.
  struct OutputSession {
    TaskQueueBase* queue;
    bool scheduled = false;
    bool retiring = false;
  };
  std::shared_ptr<OutputSession> output_session_;
  std::atomic<bool> async_output_{false};
#endif
  int32_t RuntimeFailure();
  void ConfigureEncodeParams();

#if defined(_WIN32)
  // Texture input (see d3d_input_requested in nvenc_timing.h). NVENC runs on
  // a D3D11 device on the capturer's adapter and copies its shared NV12
  // textures on the GPU, instead of the capturer reading each frame back and
  // CUDA uploading it again. Null on the CUDA path.
  struct D3DInput {
    struct Opened {
      uint64_t id = 0;
      Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
      Microsoft::WRL::ComPtr<IDXGIKeyedMutex> mutex;
    };
    uint64_t luid = 0;
    Microsoft::WRL::ComPtr<ID3D11Device> device;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
    // System-memory frames go in through this: those sent before the
    // capturer sees the claim, and every frame after a texture failure.
    Microsoft::WRL::ComPtr<ID3D11Texture2D> upload;
    // Shared textures opened on `device`, by D3D11TextureBuffer::texture_id().
    std::deque<Opened> opened;
  };
  static std::unique_ptr<D3DInput> OpenD3DInput();
  int32_t CopyTexture(const livekit_ffi::D3D11TextureBuffer& frame,
                      ID3D11Texture2D* target);
  int32_t UploadFrame(const uint8_t* nv12,
                      uint32_t stride,
                      int frame_width,
                      int frame_height,
                      ID3D11Texture2D* target);
  int32_t TextureInputFailed(const char* operation, long hr);
  void WithdrawTextureInput();

  std::unique_ptr<D3DInput> d3d_;
#endif
  // Claim token for livekit::d3d_input_publish/withdraw.
  const uint64_t instance_id_;
  // Read by GetEncoderInfo, which WebRTC may call from another thread.
  std::atomic<bool> texture_input_{false};

 private:
  const webrtc::Environment& env_;
  EncodedImageCallback* encoded_image_callback_ = nullptr;

  std::unique_ptr<NvEncoder> encoder_;
  bool runtime_failed_ = false;
  int64_t busy_since_us_ = 0;
  std::vector<uint8_t> nv12_scratch_;
  // Strictly ordered, strictly bounded: one entry per submitted frame, popped
  // in the same order NVENC returns bitstreams.
  std::deque<PendingFrame> pending_frames_;
  uint32_t output_delay_ = 0;
  uint32_t screen_profile_ = 2;
  int64_t last_screen_idr_us_ = 0;
  CUcontext cu_context_;
  CUmemorytype cu_memory_type_;
  CUarray cu_scaled_array_;
  NV_ENC_BUFFER_FORMAT nv_format_;
  NV_ENC_INITIALIZE_PARAMS nv_initialize_params_;
  NV_ENC_CONFIG nv_encode_config_;
  GUID nv_profile_guid_;
  NV_ENC_LEVEL nv_enc_level_;

  LayerConfig configuration_;
  EncodedImage encoded_image_;
  H264PacketizationMode packetization_mode_;
  VideoCodec codec_;
  void ReportInit();
  void ReportError();
  bool has_reported_init_ = false;
  bool has_reported_error_ = false;
  webrtc::H264BitstreamParser h264_bitstream_parser_;
  const SdpVideoFormat format_;
  H264Profile profile_ = H264Profile::kProfileConstrainedBaseline;
  H264Level level_ = H264Level::kLevel1_b;
};

}  // namespace webrtc

#endif  // WEBRTC_NVIDIA_H264_ENCODER_IMPL_H_
