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

use cxx::SharedPtr;
use tokio::sync::oneshot;
use webrtc_sys::{rtc_error as sys_err, rtp_parameters as sys_rp, rtp_sender as sys_rs};

use super::media_stream_track::new_media_stream_track;
use crate::{
    media_stream_track::MediaStreamTrack,
    rtp_parameters::{DegradationPreference, RtpParameters},
    stats::RtcStats,
    RtcError, RtcErrorType,
};

#[derive(Clone)]
pub struct RtpSender {
    pub(crate) sys_handle: SharedPtr<sys_rs::ffi::RtpSender>,
}

impl RtpSender {
    pub fn track(&self) -> Option<MediaStreamTrack> {
        let track_handle = self.sys_handle.track();
        if track_handle.is_null() {
            return None;
        }

        Some(new_media_stream_track(track_handle))
    }

    pub async fn get_stats(&self) -> Result<Vec<RtcStats>, RtcError> {
        let (tx, rx) = oneshot::channel::<String>();
        let ctx = Box::new(sys_rs::SenderContext(Box::new(tx)));

        self.sys_handle.get_stats(ctx, |ctx, stats| {
            // Do not parse (or panic) on libwebrtc's C++ callback thread.
            if let Ok(tx) = ctx.0.downcast::<oneshot::Sender<String>>() {
                let _ = tx.send(stats);
            }
        });

        let stats = rx.await.map_err(|_| RtcError {
            error_type: RtcErrorType::Internal,
            message: "get_stats cancelled".to_owned(),
        })?;
        crate::stats::parse_report(&stats)
    }

    pub fn set_track(&self, track: Option<MediaStreamTrack>) -> Result<(), RtcError> {
        if !self.sys_handle.set_track(track.map_or(SharedPtr::null(), |t| t.sys_handle())) {
            return Err(RtcError {
                error_type: RtcErrorType::InvalidState,
                message: "Failed to set track".to_string(),
            });
        }

        Ok(())
    }

    pub fn parameters(&self) -> RtpParameters {
        self.sys_handle.get_parameters().into()
    }

    pub fn set_parameters(&self, parameters: RtpParameters) -> Result<(), RtcError> {
        self.sys_handle
            .set_parameters(parameters.into())
            .map_err(|e| unsafe { sys_err::ffi::RtcError::from(e.what()).into() })
    }

    pub fn update_encoding_limits(
        &self,
        mut update: impl FnMut(&str, usize, &mut bool, &mut Option<i32>),
    ) -> Result<(), RtcError> {
        // Read the negotiated encodings, then apply only their limits to
        // native parameters. A full bridge round-trip loses native fields.
        let mut params = self.sys_handle.get_parameters();
        let count = params.encodings.len();
        if count == 0 || params.encodings.iter().any(|e| !e.has_ssrc) {
            return Err(RtcError {
                error_type: RtcErrorType::InvalidState,
                message: "sender has no negotiated encodings".into(),
            });
        }
        let mut changed = false;
        for encoding in &mut params.encodings {
            let old_active = encoding.active;
            let old_limit = encoding.has_max_bitrate_bps.then_some(encoding.max_bitrate_bps);
            let mut limit = old_limit;
            update(&encoding.rid, count, &mut encoding.active, &mut limit);
            if encoding.active != old_active || limit != old_limit {
                changed = true;
                encoding.has_max_bitrate_bps = limit.is_some();
                encoding.max_bitrate_bps = limit.unwrap_or_default();
            }
        }
        if changed && !self.sys_handle.set_encoding_limits(&params.encodings)
            .map_err(|e| unsafe { RtcError::from(sys_err::ffi::RtcError::from(e.what())) })?
        {
            return Err(RtcError {
                error_type: RtcErrorType::InvalidState,
                message: "sender encodings changed during update".into(),
            });
        }
        Ok(())
    }

    pub fn set_degradation_preference(
        &self,
        preference: Option<DegradationPreference>,
    ) -> Result<(), RtcError> {
        self.sys_handle
            .set_degradation_preference(
                preference.is_some(),
                preference.map(Into::into).unwrap_or(sys_rp::ffi::DegradationPreference::Balanced),
            )
            .map_err(|e| unsafe { sys_err::ffi::RtcError::from(e.what()).into() })
    }

    pub fn set_encoding_max_bitrate(&self, bitrate_bps: Option<i32>) -> Result<(), RtcError> {
        self.sys_handle
            .set_encoding_max_bitrate(bitrate_bps.is_some(), bitrate_bps.unwrap_or(0))
            .map_err(|e| unsafe { sys_err::ffi::RtcError::from(e.what()).into() })
    }
}
