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

use std::fmt::Debug;

use crate::{
    imp::rtp_sender as imp_rs,
    media_stream_track::MediaStreamTrack,
    rtp_parameters::{DegradationPreference, RtpParameters},
    stats::RtcStats,
    RtcError,
};

#[derive(Clone)]
pub struct RtpSender {
    pub(crate) handle: imp_rs::RtpSender,
}

impl RtpSender {
    pub fn track(&self) -> Option<MediaStreamTrack> {
        self.handle.track()
    }

    pub async fn get_stats(&self) -> Result<Vec<RtcStats>, RtcError> {
        self.handle.get_stats().await
    }

    pub fn set_track(&self, track: Option<MediaStreamTrack>) -> Result<(), RtcError> {
        self.handle.set_track(track)
    }

    pub fn parameters(&self) -> RtpParameters {
        self.handle.parameters()
    }

    pub fn set_parameters(&self, parameters: RtpParameters) -> Result<(), RtcError> {
        self.handle.set_parameters(parameters)
    }

    /// Edit only activity and bitrate on the live sender, preserving the RTP
    /// transaction. The callback receives RID, encoding count, active and
    /// maximum bitrate in bps. A lone encoding may have no RID.
    pub fn update_encoding_limits(
        &self,
        update: impl FnMut(&str, usize, &mut bool, &mut Option<i32>),
    ) -> Result<(), RtcError> {
        self.handle.update_encoding_limits(update)
    }

    /// Sets only the sender's degradation preference, mutating the live native
    /// RtpParameters in place so transaction_id and encodings are preserved.
    /// The generic `set_parameters` path cannot carry those fields, so it
    /// always fails for degradation-preference-only changes.
    pub fn set_degradation_preference(
        &self,
        preference: Option<DegradationPreference>,
    ) -> Result<(), RtcError> {
        self.handle.set_degradation_preference(preference)
    }

    /// Sets only the per-encoding bitrate ceiling, mutating the live native
    /// RtpParameters in place so transaction_id and encodings are preserved.
    /// `None` clears the ceiling and hands the decision back to the bandwidth
    /// estimator. A bitrate-only change does not reset the encoder, so this
    /// can be called repeatedly on a publishing track.
    pub fn set_encoding_max_bitrate(&self, bitrate_bps: Option<i32>) -> Result<(), RtcError> {
        self.handle.set_encoding_max_bitrate(bitrate_bps)
    }
}

impl Debug for RtpSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpReceiver").field("cname", &self.parameters().rtcp.cname).finish()
    }
}
