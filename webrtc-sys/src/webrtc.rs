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

use crate::impl_thread_safety;

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    /// Aggregated NVENC timing, drained on read. All zero when the NVENC
    /// path is not compiled in or has not encoded anything yet.
    #[derive(Debug)]
    pub struct NvencTiming {
        pub copy_us: u64,
        pub submit_us: u64,
        pub wait_us: u64,
        /// Number of calls that actually returned encoded output. Distinct
        /// from submitted `frames` when output-delay pipelining is enabled.
        pub wait_frames: u64,
        pub frames: u64,
        /// Bitstream-wait distribution over the drained window. Percentiles
        /// are reported at the containing histogram bucket edge, clamped to
        /// the true maximum, so they are upper bounds rather than estimates.
        pub wait_p50_us: u64,
        pub wait_p95_us: u64,
        pub wait_max_us: u64,
        /// Longest stretch with no encoded output at all: the freeze a viewer
        /// actually sees, which per-frame timings cannot express.
        pub output_gap_max_us: u64,
        /// Age of an Encode call that has not returned, zero when idle.
        pub active_encode_age_us: u64,
        /// Current no-output age only while Encode is active.
        pub active_output_gap_us: u64,
        /// Submit-to-output residency. `latency_frames` is its own counter
        /// because frames in flight at the drain boundary have no latency yet.
        pub latency_us: u64,
        pub latency_max_us: u64,
        pub latency_frames: u64,
        /// Frame timestamp to output: queued in WebRTC plus held in NVENC.
        /// The timestamp is the source's aligned capture time, which folds
        /// the capturer's mean handover lag into its offset.
        pub frame_age_us: u64,
        pub frame_age_max_us: u64,
        pub frame_age_frames: u64,
        /// Frames NVENC holds with no bitstream back yet: now, and the most
        /// over the window.
        pub pending_depth: u64,
        pub pending_depth_max: u64,
        pub key_wait_us: u64,
        pub key_wait_max_us: u64,
        pub key_wait_frames: u64,
        pub delta_wait_us: u64,
        pub delta_wait_max_us: u64,
        pub delta_wait_frames: u64,
        /// Keyframes sent, with the sum and worst of their QP and their total
        /// size.
        pub key_frames: u64,
        pub key_qp_sum: u64,
        pub key_qp_max: u64,
        pub key_bytes: u64,
        /// Extra NVENC output surfaces currently configured, so a measurement
        /// window records which arm of an A/B produced it.
        pub output_delay: u64,
    }

    /// NVENC's encode state right now, not drained. For a capturer deciding
    /// whether another frame would be used or discarded.
    #[derive(Debug, Clone, Copy)]
    pub struct NvencEncodeState {
        /// Age of an Encode call in progress, 0 when idle.
        pub active_age_us: u64,
        /// Time since the most recent Encode call began. u64::MAX while no
        /// NVENC encoder exists.
        pub since_start_us: u64,
    }

    /// Last MFT encoder attempt: which init stage was reached (or failed),
    /// the failing HRESULT, and factory registration/kind flags. Field
    /// meanings are documented in nvenc_timing.h next to the counters.
    #[derive(Debug, Clone, Copy)]
    pub struct MftDiag {
        pub stage: u32,
        pub hr: u32,
        pub flags: u32,
        /// Texture input setup outcome and its HRESULT (see nvenc_timing.h).
        pub d3d_stage: u32,
        pub d3d_hr: u32,
        /// The latest mean bitrate given to the MFT and what it reported
        /// back (bps), then the frame-sized CBR buffer the same way (bytes).
        /// Reported is 0 when the MFT could not say.
        pub rate_asked: u32,
        pub rate_reported: u32,
        pub hrd_asked: u32,
        pub hrd_reported: u32,
    }

    #[derive(Debug)]
    pub struct MftPhaseTiming {
        pub total_us: u64,
        pub count: u64,
        pub max_us: u64,
    }

    /// Process-global MFT counters, drained per reporting window. A phase's
    /// own count is its denominator, not the number of submitted frames.
    #[derive(Debug)]
    pub struct MftTiming {
        pub input_wait: MftPhaseTiming,
        pub copy: MftPhaseTiming,
        pub submit: MftPhaseTiming,
        pub output_wait: MftPhaseTiming,
        pub output: MftPhaseTiming,
        pub residence: MftPhaseTiming,
        pub output_gap_max_us: u64,
        pub pending: u64,
        pub pending_max: u64,
        pub oldest_pending_age_us: u64,
        pub dropped: u64,
        pub event_driven: bool,
        /// Frames the MFT took as a GPU texture copy this window.
        pub texture_frames: u64,
        /// Frames the MFT took from system memory this window.
        pub memory_frames: u64,
    }

    #[derive(Debug)]
    #[repr(i32)]
    pub enum MediaType {
        Audio,
        Video,
        Data,
        Unsupported,
    }

    #[derive(Debug)]
    #[repr(i32)]
    pub enum Priority {
        VeryLow,
        Low,
        Medium,
        High,
    }

    #[derive(Debug)]
    #[repr(i32)]
    pub enum RtpTransceiverDirection {
        SendRecv,
        SendOnly,
        RecvOnly,
        Inactive,
        Stopped,
    }

    #[derive(Debug)]
    #[repr(i32)]
    pub enum LoggingSeverity {
        Verbose,
        Info,
        Warning,
        Error,
        None,
    }

    unsafe extern "C++" {
        include!("livekit/webrtc.h");

        type LogSink;

        fn create_random_uuid() -> String;
        /// Read and reset the NVENC timing counters. Splits the single
        /// `encode_ms_per_frame` stat into host->device copy, submit and
        /// bitstream wait so the dominant cost is identifiable.
        fn nvenc_timing_take() -> NvencTiming;
        /// Whether NVENC is encoding now and when its last Encode began.
        /// Never drains anything.
        fn nvenc_encode_state() -> NvencEncodeState;
        /// Sets `nExtraOutputDelay` for NVENC encoders created from now on.
        /// Takes effect on the next encoder creation, never mid-stream.
        fn nvenc_set_output_delay(delay: u32);
        /// Selects the NVENC effort profile (0 quality, 1 single-pass, 2 fast,
        /// 3 fast with a 10 s GOP, 4 fast with spatial AQ off) for encoders
        /// created from now on. Takes effect on the next encoder
        /// creation, never mid-stream.
        fn nvenc_set_screen_profile(profile: u32);
        /// Selects the native H.264 factory for a staff isolation run:
        /// 0 auto, 1 NVIDIA, 2 MFT, 3 software, 4 software-camera, 5 event MFT.
        fn screen_set_encoder_mode(mode: u32);
        /// 1 runtime HW retry, 2 Intel NV12, 4 MFT pool, 8 constrained High,
        /// 16 Linux VAAPI decode. Zero resets all experiments.
        fn screen_set_experiment_flags(flags: u32);
        fn screen_experiment_flags() -> u32;
        /// Current MFT encoder diagnostic state (not drained on read).
        fn mft_diag_read() -> MftDiag;
        fn mft_timing_take() -> MftTiming;
        /// Offers texture input: the LUID of the adapter the capturer can
        /// share NV12 textures on, or 0 to withdraw. Read when a screen-share
        /// MFT or NVENC encoder is created, never mid-stream.
        fn screen_set_d3d_input_adapter(luid: u64);
        /// The adapter LUID a live encoder currently takes texture frames on,
        /// or 0. Send `NativeBuffer::from_d3d11_texture` frames only while this
        /// matches the texture's adapter.
        fn screen_d3d_input_adapter() -> u64;
        fn new_log_sink(fnc: fn(String, LoggingSeverity)) -> UniquePtr<LogSink>;
    }
}

impl_thread_safety!(ffi::LogSink, Send + Sync);
