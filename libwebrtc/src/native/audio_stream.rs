// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    task::{Context, Poll, Waker},
    time::Instant,
};

use cxx::SharedPtr;
use livekit_runtime::Stream;
use parking_lot::Mutex;
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use webrtc_sys::audio_track as sys_at;

use crate::{audio_frame::AudioFrame, audio_track::RtcAudioTrack};

type TimedFrame = (Instant, AudioFrame<'static>);

pub struct NativeAudioStream {
    tap: NativeAudioTap,
    frame_queue: Arc<AudioFrameQueue>,
}

/// A decoded PCM sink for hosts with their own bounded playout queue.
/// Delivery runs on WebRTC's audio thread. The receiver must never wait,
/// panic, call back into WebRTC, or drop the tap from inside the callback.
/// Keep the tap on the control thread. Dropping it detaches the sink.
pub struct NativeAudioTap {
    native_sink: Option<SharedPtr<sys_at::ffi::NativeAudioSink>>,
    audio_track: RtcAudioTrack,
}

impl NativeAudioTap {
    /// Frames carry the sink arrival time. Recycle owned PCM with the supplied
    /// pool after rendering. No SDK queue or async wakeup is involved.
    pub fn new(
        audio_track: RtcAudioTrack,
        sample_rate: i32,
        num_channels: i32,
        pool: Option<AudioBufferPool>,
        receive: impl Fn(Instant, AudioFrame<'static>) + Send + Sync + 'static,
    ) -> Self {
        let observer = AudioTrackObserver { receive, pool };
        let native_sink = sys_at::ffi::new_native_audio_sink(
            Box::new(sys_at::AudioSinkWrapper::new(Arc::new(observer))),
            sample_rate,
            num_channels,
        );
        let audio = unsafe { sys_at::ffi::media_to_audio(audio_track.sys_handle()) };
        audio.add_sink(&native_sink);
        Self { native_sink: Some(native_sink), audio_track }
    }

    fn close(&mut self) {
        if let Some(sink) = self.native_sink.take() {
            let audio = unsafe { sys_at::ffi::media_to_audio(self.audio_track.sys_handle()) };
            audio.remove_sink(&sink);
        }
    }
}

impl Drop for NativeAudioTap {
    fn drop(&mut self) {
        self.close();
    }
}

impl NativeAudioStream {
    pub fn new(
        audio_track: RtcAudioTrack,
        sample_rate: i32,
        num_channels: i32,
        queue_size_frames: Option<usize>,
    ) -> Self {
        Self::with_pool(audio_track, sample_rate, num_channels, queue_size_frames, None)
    }

    pub fn with_pool(
        audio_track: RtcAudioTrack,
        sample_rate: i32,
        num_channels: i32,
        queue_size_frames: Option<usize>,
        pool: Option<AudioBufferPool>,
    ) -> Self {
        let frame_queue = Arc::new(AudioFrameQueue::new(queue_size_frames));
        let queue = frame_queue.clone();
        let tap = NativeAudioTap::new(
            audio_track,
            sample_rate,
            num_channels,
            pool,
            move |at, frame| queue.push((at, frame)),
        );
        Self { tap, frame_queue }
    }

    pub fn track(&self) -> RtcAudioTrack {
        self.tap.audio_track.clone()
    }

    pub async fn next_with_timestamp(&mut self) -> Option<TimedFrame> {
        std::future::poll_fn(|cx| self.frame_queue.poll_recv(cx)).await
    }

    pub fn dropped_frames(&self) -> u64 {
        self.frame_queue.dropped_frames.load(Ordering::Relaxed)
    }

    pub fn close(&mut self) {
        self.tap.close();
        self.frame_queue.close();
    }
}

impl Drop for NativeAudioStream {
    fn drop(&mut self) {
        self.close();
    }
}

impl Stream for NativeAudioStream {
    type Item = AudioFrame<'static>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        self.frame_queue.poll_recv(cx).map(|item| item.map(|(_, frame)| frame))
    }
}

/// Optional bounded storage for decoded PCM. One pool per stream. Both
/// endpoints fall back immediately on contention, without waiting on audio.
#[derive(Clone)]
pub struct AudioBufferPool {
    samples: usize,
    free: Arc<Mutex<Vec<Vec<i16>>>>,
}

impl AudioBufferPool {
    /// Preallocate `count` buffers of `samples` interleaved samples each.
    pub fn new(count: usize, samples: usize) -> Self {
        let buffers = (0..count).map(|_| Vec::with_capacity(samples)).collect();
        Self { samples, free: Arc::new(Mutex::new(buffers)) }
    }

    fn copy(&self, data: &[i16]) -> Vec<i16> {
        if data.len() == self.samples {
            if let Some(mut buf) = self.free.try_lock().and_then(|mut pool| pool.pop()) {
                buf.extend_from_slice(data);
                return buf;
            }
        }
        data.to_vec()
    }

    /// Give back the owned PCM after the application has consumed it.
    pub fn recycle(&self, mut buf: Vec<i16>) {
        if buf.capacity() == self.samples {
            if let Some(mut pool) = self.free.try_lock() {
                if pool.len() < pool.capacity() {
                    buf.clear();
                    pool.push(buf);
                }
            }
        }
    }
}

struct AudioTrackObserver<F> {
    pool: Option<AudioBufferPool>,
    receive: F,
}

impl<F: Fn(Instant, AudioFrame<'static>) + Send + Sync> sys_at::AudioSink for AudioTrackObserver<F> {
    fn on_data(&self, data: &[i16], sample_rate: i32, nb_channels: usize, nb_frames: usize) {
        (self.receive)(
            Instant::now(),
            AudioFrame {
                data: self
                    .pool
                    .as_ref()
                    .map_or_else(|| data.to_vec(), |pool| pool.copy(data))
                    .into(),
                sample_rate: sample_rate as u32,
                num_channels: nb_channels as u32,
                samples_per_channel: nb_frames as u32,
            },
        );
    }
}

struct AudioFrameQueue {
    kind: AudioFrameQueueKind,
    closed: AtomicBool,
    dropped_frames: AtomicU64,
    waker: Mutex<Option<Waker>>,
}

enum AudioFrameQueueKind {
    Bounded(BoundedAudioFrameQueue),
    Unbounded(UnboundedAudioFrameQueue),
}

struct BoundedAudioFrameQueue {
    producer: Mutex<Producer<TimedFrame>>,
    consumer: Mutex<Consumer<TimedFrame>>,
}

struct UnboundedAudioFrameQueue {
    frames: Mutex<VecDeque<TimedFrame>>,
}

impl AudioFrameQueue {
    fn new(capacity: Option<usize>) -> Self {
        let kind = match capacity.filter(|capacity| *capacity > 0) {
            Some(capacity) => {
                let (producer, consumer) = RingBuffer::new(capacity);
                AudioFrameQueueKind::Bounded(BoundedAudioFrameQueue {
                    producer: Mutex::new(producer),
                    consumer: Mutex::new(consumer),
                })
            }
            None => AudioFrameQueueKind::Unbounded(UnboundedAudioFrameQueue {
                frames: Mutex::new(VecDeque::new()),
            }),
        };

        Self {
            kind,
            closed: AtomicBool::new(false),
            dropped_frames: AtomicU64::new(0),
            waker: Mutex::new(None),
        }
    }

    fn push(&self, frame: TimedFrame) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }

        match &self.kind {
            AudioFrameQueueKind::Bounded(queue) => self.push_bounded(queue, frame),
            AudioFrameQueueKind::Unbounded(queue) => {
                queue.frames.lock().push_back(frame);
            }
        }

        self.wake_receiver();
    }

    fn push_bounded(&self, queue: &BoundedAudioFrameQueue, mut frame: TimedFrame) {
        loop {
            let push_result = queue.producer.lock().push(frame);
            match push_result {
                Ok(()) => return,
                Err(PushError::Full(returned_frame)) => {
                    frame = returned_frame;

                    let dropped = queue.consumer.lock().pop().is_ok();

                    if dropped {
                        self.record_drop();
                    }
                }
            }
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake_receiver();

        match &self.kind {
            AudioFrameQueueKind::Bounded(queue) => {
                let mut consumer = queue.consumer.lock();
                while consumer.pop().is_ok() {}
            }
            AudioFrameQueueKind::Unbounded(queue) => {
                queue.frames.lock().clear();
            }
        }
    }

    fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Option<TimedFrame>> {
        if let Some(frame) = self.try_pop() {
            return Poll::Ready(Some(frame));
        }

        if self.closed.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }

        *self.waker.lock() = Some(cx.waker().clone());

        if let Some(frame) = self.try_pop() {
            self.waker.lock().take();
            Poll::Ready(Some(frame))
        } else if self.closed.load(Ordering::Acquire) {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }

    fn try_pop(&self) -> Option<TimedFrame> {
        match &self.kind {
            AudioFrameQueueKind::Bounded(queue) => queue.consumer.lock().pop().ok(),
            AudioFrameQueueKind::Unbounded(queue) => queue.frames.lock().pop_front(),
        }
    }

    fn wake_receiver(&self) {
        let waker = self.waker.lock().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn record_drop(&self) {
        let dropped_frames = self.dropped_frames.fetch_add(1, Ordering::Relaxed) + 1;
        if dropped_frames == 1 || dropped_frames % 100 == 0 {
            log::warn!(
                "native audio stream queue overflow; dropped {} queued frames",
                dropped_frames
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::AudioFrameQueue;
    use crate::audio_frame::AudioFrame;

    #[test]
    fn direct_tap_delivers_owned_timestamped_pcm_without_polling() {
        use super::sys_at::AudioSink;
        let pool = super::AudioBufferPool::new(1, 4);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let observer = super::AudioTrackObserver {
            pool: Some(pool.clone()),
            receive: move |at, frame| tx.try_send((at, frame)).unwrap(),
        };
        let before = std::time::Instant::now();
        observer.on_data(&[1, 2, 3, 4], 48000, 2, 2);
        let (at, frame) = rx.try_recv().unwrap();
        assert!(at >= before && at <= std::time::Instant::now());
        assert_eq!((frame.sample_rate, frame.num_channels, frame.samples_per_channel), (48000, 2, 2));
        assert_eq!(&*frame.data, &[1, 2, 3, 4]);
        let pcm = frame.data.into_owned();
        let ptr = pcm.as_ptr();
        pool.recycle(pcm);
        observer.on_data(&[5; 4], 48000, 2, 2);
        assert_eq!(rx.try_recv().unwrap().1.data.as_ptr(), ptr);
    }

    #[test]
    fn pcm_pool_reuses_only_matching_storage_and_never_waits() {
        let pool = super::AudioBufferPool::new(1, 4);
        let buf = pool.copy(&[1; 4]);
        let ptr = buf.as_ptr();
        pool.recycle(buf);
        pool.recycle(pool.copy(&[2; 5]));
        let reused = pool.copy(&[3; 4]);
        assert_eq!(reused.as_ptr(), ptr);
        assert_eq!(reused, [3; 4]);
        let _busy = pool.free.lock();
        assert_eq!(pool.copy(&[4; 4]), [4; 4]);
        pool.recycle(reused);
    }

    fn test_frame(marker: i16) -> super::TimedFrame {
        (
            super::Instant::now(),
            AudioFrame {
                data: vec![marker].into(),
                sample_rate: 48_000,
                num_channels: 1,
                samples_per_channel: 1,
            },
        )
    }

    fn pop_marker(queue: &AudioFrameQueue) -> Option<i16> {
        queue.try_pop().map(|(_, frame)| frame.data[0])
    }

    #[test]
    fn bounded_queue_preserves_fifo_order_under_capacity() {
        let queue = AudioFrameQueue::new(Some(3));

        queue.push(test_frame(1));
        queue.push(test_frame(2));
        queue.push(test_frame(3));

        assert_eq!(pop_marker(&queue), Some(1));
        assert_eq!(pop_marker(&queue), Some(2));
        assert_eq!(pop_marker(&queue), Some(3));
        assert_eq!(pop_marker(&queue), None);
    }

    #[test]
    fn bounded_queue_drops_oldest_when_full() {
        let queue = AudioFrameQueue::new(Some(2));

        queue.push(test_frame(1));
        let second = test_frame(2);
        let arrival = second.0;
        queue.push(second);
        queue.push(test_frame(3));

        assert_eq!(queue.dropped_frames.load(Ordering::Relaxed), 1);
        let (timestamp, frame) = queue.try_pop().unwrap();
        assert_eq!(timestamp, arrival);
        assert_eq!(frame.data[0], 2);
        assert_eq!(pop_marker(&queue), Some(3));
        assert_eq!(pop_marker(&queue), None);
    }

    #[test]
    fn unbounded_queue_retains_all_frames() {
        let queue = AudioFrameQueue::new(None);

        for marker in 1..=4 {
            queue.push(test_frame(marker));
        }

        for marker in 1..=4 {
            assert_eq!(pop_marker(&queue), Some(marker));
        }
        assert_eq!(pop_marker(&queue), None);
        assert_eq!(queue.dropped_frames.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn close_clears_buffer_and_rejects_future_pushes() {
        let queue = AudioFrameQueue::new(Some(2));

        queue.push(test_frame(1));
        queue.close();
        queue.push(test_frame(2));

        assert_eq!(pop_marker(&queue), None);
    }
}
