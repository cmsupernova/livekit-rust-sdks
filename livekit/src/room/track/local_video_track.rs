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

use std::{fmt::Debug, sync::Arc};

use libwebrtc::{prelude::*, stats::RtcStats};
use livekit_protocol as proto;
use parking_lot::Mutex;

use super::TrackInner;
use crate::{options, prelude::*, rtc_engine::lk_runtime::LkRuntime};

#[derive(Clone)]
pub struct LocalVideoTrack {
    inner: Arc<TrackInner>,
    source: RtcVideoSource,
    // All clones must serialize sender GetParameters/SetParameters transactions.
    // Some(limit) also records the opt-in low layer's original ceiling.
    sender_limits: Arc<Mutex<Option<u64>>>,
}

impl Debug for LocalVideoTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalVideoTrack")
            .field("sid", &self.sid())
            .field("name", &self.name())
            .field("source", &self.source())
            .finish()
    }
}

impl LocalVideoTrack {
    pub fn new(name: String, rtc_track: RtcVideoTrack, source: RtcVideoSource) -> Self {
        Self {
            inner: Arc::new(super::new_inner(
                "TR_unknown".to_owned().try_into().unwrap(),
                name,
                TrackKind::Video,
                MediaStreamTrack::Video(rtc_track),
            )),
            source,
            sender_limits: Default::default(),
        }
    }

    pub fn create_video_track(name: &str, source: RtcVideoSource) -> LocalVideoTrack {
        let rtc_track = match source.clone() {
            #[cfg(not(target_arch = "wasm32"))]
            RtcVideoSource::Native(native_source) => {
                use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
                LkRuntime::instance()
                    .pc_factory()
                    .create_video_track(&libwebrtc::native::create_random_uuid(), native_source)
            }
            _ => panic!("unsupported video source"),
        };

        Self::new(name.to_string(), rtc_track, source)
    }

    pub fn sid(&self) -> TrackSid {
        self.inner.info.read().sid.clone()
    }

    pub fn name(&self) -> String {
        self.inner.info.read().name.clone()
    }

    pub fn kind(&self) -> TrackKind {
        self.inner.info.read().kind
    }

    pub fn source(&self) -> TrackSource {
        self.inner.info.read().source
    }

    pub fn stream_state(&self) -> StreamState {
        self.inner.info.read().stream_state
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.rtc_track.enabled()
    }

    pub fn enable(&self) {
        self.inner.rtc_track.set_enabled(true);
    }

    pub fn disable(&self) {
        self.inner.rtc_track.set_enabled(false);
    }

    pub fn is_muted(&self) -> bool {
        self.inner.info.read().muted
    }

    pub fn mute(&self) {
        super::set_muted(&self.inner, &Track::LocalVideo(self.clone()), true);
    }

    pub fn unmute(&self) {
        super::set_muted(&self.inner, &Track::LocalVideo(self.clone()), false);
    }

    pub fn rtc_track(&self) -> RtcVideoTrack {
        if let MediaStreamTrack::Video(video) = self.inner.rtc_track.clone() {
            return video;
        }
        unreachable!();
    }

    pub fn is_remote(&self) -> bool {
        false
    }

    pub fn rtc_source(&self) -> RtcVideoSource {
        self.source.clone()
    }

    pub async fn get_stats(&self) -> RoomResult<Vec<RtcStats>> {
        super::local_track::get_stats(&self.inner).await
    }

    pub(crate) fn on_muted(&self, f: impl Fn(Track) + Send + 'static) {
        self.inner.events.lock().muted.replace(Box::new(f));
    }

    pub(crate) fn on_unmuted(&self, f: impl Fn(Track) + Send + 'static) {
        self.inner.events.lock().unmuted.replace(Box::new(f));
    }

    /// Lowers or restores this track's encoder bitrate ceiling on the live
    /// sender. Unlike republishing with new `TrackPublishOptions`, this keeps
    /// the NVENC session, the SSRC and the negotiated SDP intact: libwebrtc
    /// routes a bitrate-only change through `SetRates`. `None` restores
    /// estimator control.
    ///
    /// Returns `InvalidState` if the track is not currently published.
    pub fn set_max_bitrate(&self, bitrate_bps: Option<u32>) -> Result<(), RtcError> {
        let limits = self.sender_limits.lock();
        let sender = self.sender()?;
        let total = bitrate_bps.map(|bps| bps.min(i32::MAX as u32) as i32);
        let Some(low_cap) = *limits else {
            return sender.set_encoding_max_bitrate(total);
        };
        // A live cap is for the whole share, not for each RID independently.
        let low = total
            .map_or(low_cap, |bps| low_cap.min(options::screenshare::low_layer_bitrate(bps as u64)))
            as i32;
        sender.update_encoding_limits(|rid, count, _, limit| {
            *limit = match (count, rid) {
                (2, "q") => Some(low),
                (2, "h") => total.map(|bps| bps - low),
                _ => total,
            };
        })
    }

    fn sender(&self) -> Result<RtpSender, RtcError> {
        self.transceiver().map(|t| t.sender()).ok_or_else(|| RtcError {
            error_type: RtcErrorType::InvalidState,
            message: "track is not published".to_owned(),
        })
    }

    pub(crate) fn set_screen_low_cap(&self, cap: Option<u64>) {
        *self.sender_limits.lock() = cap;
    }

    /// Returns true only if every negotiated encoding was successfully paused.
    /// An absent quality is unknown, not a request to turn off the layer.
    pub(crate) fn set_subscribed_qualities(
        &self,
        [low, medium, high]: [Option<bool>; 3],
    ) -> Result<bool, RtcError> {
        let _guard = self.sender_limits.lock();
        let mut paused = true;
        self.sender()?.update_encoding_limits(|rid, count, active, _| {
            *active = if count == 1 {
                // libwebrtc strips single RIDs. Any demand needs this sender,
                // even when the SFU requests LOW for a single HIGH publication.
                high != Some(false) || low == Some(true) || medium == Some(true)
            } else {
                match options::video_quality_for_rid(rid) {
                    Some(proto::VideoQuality::Low) => low.unwrap_or(true),
                    Some(proto::VideoQuality::Medium) => {
                        medium.unwrap_or(true) || (count == 2 && high == Some(true))
                    }
                    Some(proto::VideoQuality::High) => high.unwrap_or(true),
                    _ => true,
                }
            };
            paused &= !*active;
        })?;
        Ok(paused)
    }

    pub(crate) fn transceiver(&self) -> Option<RtpTransceiver> {
        self.inner.info.read().transceiver.clone()
    }

    pub(crate) fn set_transceiver(&self, transceiver: Option<RtpTransceiver>) {
        let mut limits = self.sender_limits.lock();
        if transceiver.is_none() {
            *limits = None;
        }
        self.inner.info.write().transceiver = transceiver;
    }

    pub(crate) fn update_info(&self, info: proto::TrackInfo) {
        super::update_info(&self.inner, &Track::LocalVideo(self.clone()), info);
    }
}
