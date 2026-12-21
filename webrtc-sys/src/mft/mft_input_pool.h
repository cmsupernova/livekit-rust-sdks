#pragma once

#include <array>
#include <atomic>
#include <memory>
#include <mutex>
#include <utility>

#include <mfapi.h>
#include <wrl/implements.h>

namespace webrtc {

// A transform can retain either the input sample OR its IMFMediaBuffer.
// Neither ProcessInput returning, an output timestamp, nor even a tracked
// sample alone proves the bytes are free. Give the transform a fresh COM
// lease per submission and recycle only when its last buffer reference dies.
// The underlying MF allocation is never exposed via QueryInterface.
class MftInputPool {
  using Buffer = Microsoft::WRL::ComPtr<IMFMediaBuffer>;
  struct Storage {
    std::mutex mutex;
    std::array<Buffer, 4> idle;
    size_t count = 0;
  };

  class Lease final : public Microsoft::WRL::RuntimeClass<
                          Microsoft::WRL::RuntimeClassFlags<Microsoft::WRL::ClassicCom>,
                          IMFMediaBuffer> {
   public:
    Lease(const std::shared_ptr<Storage>& pool, const Buffer& buffer)
        : pool_(pool), buffer_(buffer) {}

    ~Lease() {
      // Late release after a rebuild or shutdown cannot reach the encoder
      // or recycle into a new resolution. Never pool a still-locked buffer.
      if (locks_.load() != 0)
        return;
      if (auto pool = pool_.lock()) {
        std::lock_guard<std::mutex> lock(pool->mutex);
        if (pool->count < pool->idle.size())
          pool->idle[pool->count++] = std::move(buffer_);
      }
    }

    STDMETHODIMP Lock(BYTE** data, DWORD* capacity, DWORD* length) override {
      const HRESULT hr = buffer_->Lock(data, capacity, length);
      if (SUCCEEDED(hr))
        ++locks_;
      return hr;
    }
    STDMETHODIMP Unlock() override {
      const HRESULT hr = buffer_->Unlock();
      if (SUCCEEDED(hr))
        --locks_;
      return hr;
    }
    STDMETHODIMP GetCurrentLength(DWORD* length) override {
      return buffer_->GetCurrentLength(length);
    }
    STDMETHODIMP SetCurrentLength(DWORD length) override {
      return buffer_->SetCurrentLength(length);
    }
    STDMETHODIMP GetMaxLength(DWORD* length) override {
      return buffer_->GetMaxLength(length);
    }

   private:
    std::weak_ptr<Storage> pool_;
    Buffer buffer_;
    std::atomic<int> locks_{0};
  };

 public:
  explicit MftInputPool(DWORD bytes) : bytes_(bytes) {}

  HRESULT Acquire(IMFMediaBuffer** out) {
    Buffer buffer;
    {
      std::lock_guard<std::mutex> lock(storage_->mutex);
      if (storage_->count)
        buffer = std::move(storage_->idle[--storage_->count]);
    }
    if (buffer && FAILED(buffer->SetCurrentLength(0)))
      buffer.Reset();
    if (!buffer) {
      const HRESULT hr = MFCreateMemoryBuffer(bytes_, buffer.GetAddressOf());
      if (FAILED(hr))
        return hr;
    }
    auto lease = Microsoft::WRL::Make<Lease>(storage_, buffer);
    // Allocation pressure must never make us steal an outstanding buffer.
    *out = lease ? static_cast<IMFMediaBuffer*>(lease.Detach()) : buffer.Detach();
    return S_OK;
  }

 private:
  const DWORD bytes_;
  const std::shared_ptr<Storage> storage_ = std::make_shared<Storage>();
};

}  // namespace webrtc
