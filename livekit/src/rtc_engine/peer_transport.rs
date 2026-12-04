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
    fmt::{Debug, Formatter},
    sync::Arc,
};

use libwebrtc::prelude::*;
use livekit_protocol as proto;
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;

use super::EngineResult;

pub type OnOfferCreated = Box<dyn FnMut(SessionDescription) + Send + Sync>;

struct TransportInner {
    pending_candidates: Vec<IceCandidate>,
    renegotiate: bool,
    restarting_ice: bool,
    single_pc_mode: bool,
    // Publish-side target bitrate (bps) for offer munging
    max_send_bitrate_bps: Option<u64>,
}

pub struct PeerTransport {
    signal_target: proto::SignalTarget,
    peer_connection: PeerConnection,
    on_offer_handler: Mutex<Option<OnOfferCreated>>,
    inner: Arc<AsyncMutex<TransportInner>>,
}

impl Debug for PeerTransport {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        f.debug_struct("PeerTransport").field("target", &self.signal_target).finish()
    }
}

impl PeerTransport {
    pub fn new(
        peer_connection: PeerConnection,
        signal_target: proto::SignalTarget,
        single_pc_mode: bool,
    ) -> Self {
        Self {
            signal_target,
            peer_connection,
            on_offer_handler: Mutex::new(None),
            inner: Arc::new(AsyncMutex::new(TransportInner {
                pending_candidates: Vec::default(),
                renegotiate: false,
                restarting_ice: false,
                single_pc_mode,
                max_send_bitrate_bps: None,
            })),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.peer_connection.connection_state() == PeerConnectionState::Connected
    }

    pub fn peer_connection(&self) -> PeerConnection {
        self.peer_connection.clone()
    }

    pub fn signal_target(&self) -> proto::SignalTarget {
        self.signal_target
    }

    pub fn on_offer(&self, handler: Option<OnOfferCreated>) {
        *self.on_offer_handler.lock() = handler;
    }

    pub fn close(&self) {
        self.peer_connection.close();
    }

    pub async fn add_ice_candidate(&self, ice_candidate: IceCandidate) -> EngineResult<()> {
        let mut inner = self.inner.lock().await;

        if self.peer_connection.current_remote_description().is_some() && !inner.restarting_ice {
            drop(inner);
            self.peer_connection.add_ice_candidate(ice_candidate).await?;

            return Ok(());
        }

        inner.pending_candidates.push(ice_candidate);
        Ok(())
    }

    pub async fn set_remote_description(
        &self,
        remote_description: SessionDescription,
    ) -> EngineResult<()> {
        let mut inner = self.inner.lock().await;

        self.peer_connection.set_remote_description(remote_description).await?;

        for ic in inner.pending_candidates.drain(..) {
            self.peer_connection.add_ice_candidate(ic).await?;
        }

        inner.restarting_ice = false;

        if inner.renegotiate {
            inner.renegotiate = false;
            // create_and_send_offer acquires this same non-reentrant mutex (#1252).
            drop(inner);
            self.create_and_send_offer(OfferOptions::default()).await?;
        }

        Ok(())
    }

    pub async fn create_anwser(
        &self,
        offer: SessionDescription,
        options: AnswerOptions,
    ) -> EngineResult<SessionDescription> {
        let offer_sdp = offer.to_string();
        self.set_remote_description(offer).await?;
        let answer = self.peer_connection().create_answer(options).await?;
        let mut munged = Self::munge_opus_nack_for_answer(&answer.to_string(), &offer_sdp);
        let base = munged.as_deref().map(str::to_owned).unwrap_or_else(|| answer.to_string());
        if let Some(with_stereo) = Self::munge_opus_stereo_for_answer(&base, &offer_sdp) {
            munged = Some(with_stereo);
        }
        let answer = munged
            .and_then(|sdp| Self::parse_munged(&sdp, answer.sdp_type()))
            .unwrap_or(answer);
        self.peer_connection().set_local_description(answer.clone()).await?;

        Ok(answer)
    }

    pub async fn set_max_send_bitrate_bps(&self, bps: Option<u64>) {
        let mut inner = self.inner.lock().await;
        inner.max_send_bitrate_bps = bps;
    }

    fn compute_start_bitrate_kbps(ultimate_bps: Option<u64>) -> Option<u32> {
        let ultimate_kbps = (ultimate_bps? / 1000) as u32;
        if ultimate_kbps == 0 {
            return None;
        }
        // JS / Flutter uses ~70% of ultimate; 100% is also reasonable per feedback.
        let start_kbps = (ultimate_kbps as f64 * 0.7).round() as u32;

        // A low start-bitrate hint is more likely to hurt than help for VP9/AV1.
        // If the max is too low, don't inject a start-bitrate hint at all.
        if ultimate_kbps < 300 {
            return None;
        }

        Some(start_kbps.min(ultimate_kbps))
    }

    /// Munge SDP to change a=inactive to a=recvonly for RTP media m-lines in single PC mode.
    /// This is needed because WebRTC can generate inactive direction even when transceivers
    /// were configured as recvonly.
    ///
    /// We intentionally limit this to RTP m-sections, so non-RTP sections (for example
    /// data-channel `m=application` sections) are not rewritten.
    fn munge_inactive_to_recvonly_for_media(sdp: &str) -> String {
        // Detect what line ending the original SDP uses
        let uses_crlf = sdp.contains("\r\n");
        let eol = if uses_crlf { "\r\n" } else { "\n" };

        let lines: Vec<&str> =
            if uses_crlf { sdp.split("\r\n").collect() } else { sdp.split('\n').collect() };

        let mut out: Vec<String> = Vec::with_capacity(lines.len());
        let mut in_rtp_media_section = false;

        for line in lines {
            let l = line.trim();

            // Track whether the current m-section is RTP-based.
            if l.starts_with("m=") {
                // Example RTP m-line:
                //   m=audio 9 UDP/TLS/RTP/SAVPF 111
                // Example data channel m-line:
                //   m=application 9 UDP/DTLS/SCTP webrtc-datachannel
                in_rtp_media_section = l.contains("RTP/");
            }

            // Change inactive to recvonly for RTP media m-sections.
            if in_rtp_media_section && l == "a=inactive" {
                out.push("a=recvonly".to_string());
            } else {
                out.push(line.to_string());
            }
        }

        let mut munged = out.join(eol);
        if !munged.ends_with(eol) {
            munged.push_str(eol);
        }
        munged
    }

    /// Parses munged SDP, logging and returning `None` if libwebrtc rejects it.
    fn parse_munged(munged: &str, sdp_type: SdpType) -> Option<SessionDescription> {
        SessionDescription::parse(munged, sdp_type)
            .inspect_err(|e| log::warn!("Failed to parse munged SDP, using original: {e}"))
            .ok()
    }

    /// Adds Opus NACK to each audio section where `wants_nack` holds, since libwebrtc offers
    /// only `transport-cc`. Returns `None` if there is nothing to add.
    fn munge_opus_nack(sdp: &str, wants_nack: impl Fn(SdpSection) -> bool) -> Option<String> {
        let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
        let lines: Vec<&str> = sdp.split_inclusive('\n').collect();
        let mut munged = String::with_capacity(sdp.len());
        let mut changed = false;

        for section in SdpSection::split(&lines) {
            let add_nack = section.is_audio() && wants_nack(section);
            for line in section.lines {
                munged.push_str(line);
                let Some(pt) = opus_pt(line) else { continue };
                if !add_nack || section.has_nack(pt) {
                    continue;
                }
                if !line.ends_with('\n') {
                    munged.push_str(eol);
                }
                munged.extend(["a=rtcp-fb:", pt, " nack", eol]);
                changed = true;
            }
        }

        changed.then_some(munged)
    }

    /// Adds Opus NACK to every audio section of a single PC offer, whatever its direction.
    ///
    /// The server takes audio feedback from the first audio section of the first offer only.
    /// That section can be the client's own `sendonly` mic, so every section needs NACK.
    fn munge_opus_nack_for_offer(sdp: &str) -> Option<String> {
        Self::munge_opus_nack(sdp, |_| true)
    }

    /// Adds Opus NACK to each audio section of a dual PC answer whose counterpart in `offer`
    /// (matched by mid) has it. libwebrtc drops it from the answer otherwise, so subscribed
    /// audio got no retransmission even where the server offered it: the server asks for NACK
    /// on audio without RED (livekit/livekit#3889), and E2EE publishes without RED.
    fn munge_opus_nack_for_answer(answer: &str, offer: &str) -> Option<String> {
        let offer_lines: Vec<&str> = offer.split_inclusive('\n').collect();
        let nack_mids: Vec<&str> = SdpSection::split(&offer_lines)
            .filter(|section| {
                section.is_audio() && section.opus_pts().any(|pt| section.has_nack(pt))
            })
            .filter_map(SdpSection::mid)
            .collect();

        Self::munge_opus_nack(answer, |section| {
            section.mid().is_some_and(|mid| nack_mids.contains(&mid))
        })
    }

    /// Mirrors `stereo=1` onto Opus `a=fmtp` lines in a dual PC answer when the corresponding
    /// audio m-section in `offer` (matched by mid) advertises `stereo=1`.
    fn munge_opus_stereo_for_answer(answer: &str, offer: &str) -> Option<String> {
        let offer_lines: Vec<&str> = offer.split_inclusive('\n').collect();
        let stereo_mids: Vec<&str> = SdpSection::split(&offer_lines)
            .filter(|section| {
                section.is_audio() && section.opus_pts().any(|pt| section.has_stereo(pt))
            })
            .filter_map(SdpSection::mid)
            .collect();
        if stereo_mids.is_empty() {
            return None;
        }

        let lines: Vec<&str> = answer.split_inclusive('\n').collect();
        let mut munged = String::with_capacity(answer.len() + 32);
        let mut changed = false;

        for section in SdpSection::split(&lines) {
            let add_stereo = section.is_audio()
                && section.mid().is_some_and(|mid| stereo_mids.contains(&mid));
            let pts: Vec<&str> = if add_stereo { section.opus_pts().collect() } else { Vec::new() };
            for line in section.lines {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                let suffix = &line[trimmed.len()..];
                let matched_pt = pts.iter().copied().find(|pt| {
                    trimmed
                        .strip_prefix("a=fmtp:")
                        .and_then(|rest| rest.strip_prefix(pt))
                        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
                });
                if matched_pt.is_some()
                    && !trimmed.split([';', ' ', '\t']).any(|tok| tok.starts_with("stereo="))
                {
                    munged.push_str(trimmed);
                    munged.push_str(";stereo=1");
                    munged.push_str(suffix);
                    changed = true;
                } else {
                    munged.push_str(line);
                }
            }
        }

        changed.then_some(munged)
    }

    /// Munge SDP to add stereo=1 to opus audio fmtp lines for single PC mode
    /// As per the doc: "In single peer connection mode, the receiver sends the offer,
    /// hence does not know if the sender will send stereo. Therefore, stereo=1 is not set
    /// in the offer. Always set stereo=1 in the offer - This method works."
    fn munge_stereo_for_audio(sdp: &str) -> String {
        // Detect what line ending the original SDP uses
        let uses_crlf = sdp.contains("\r\n");
        let eol = if uses_crlf { "\r\n" } else { "\n" };

        // Split preserving the intended line ending style
        let lines: Vec<&str> =
            if uses_crlf { sdp.split("\r\n").collect() } else { sdp.split('\n').collect() };

        // Find opus payload type (usually 111, but be flexible)
        let mut opus_pts: Vec<&str> = Vec::new();
        for line in &lines {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("a=rtpmap:") {
                let mut it = rest.split_whitespace();
                let pt = it.next().unwrap_or("");
                let codec = it.next().unwrap_or("");
                // Match opus/48000/2 (stereo opus)
                if codec.starts_with("opus/48000") && !pt.is_empty() {
                    opus_pts.push(pt);
                }
            }
        }

        if opus_pts.is_empty() {
            return sdp.to_string();
        }

        // Rewrite fmtp lines to add stereo=1 if not present
        let mut out: Vec<String> = Vec::with_capacity(lines.len());
        for line in lines {
            let mut rewritten = line.to_string();

            for pt in &opus_pts {
                let prefix = format!("a=fmtp:{pt} ");
                if rewritten.starts_with(&prefix) {
                    // Check if stereo= already exists
                    if !rewritten.contains("stereo=") {
                        // Append stereo=1
                        rewritten.push_str(";stereo=1");
                    }
                    break;
                }
            }

            out.push(rewritten);
        }

        // Re-join using same EOL
        let mut munged = out.join(eol);
        if !munged.ends_with(eol) {
            munged.push_str(eol);
        }
        munged
    }

    fn munge_x_google_start_bitrate(sdp: &str, start_bitrate_kbps: u32) -> String {
        // Detect what line ending the original SDP uses
        let uses_crlf = sdp.contains("\r\n");
        let eol = if uses_crlf { "\r\n" } else { "\n" };

        // Split preserving the intended line ending style
        let lines: Vec<&str> =
            if uses_crlf { sdp.split("\r\n").collect() } else { sdp.split('\n').collect() };

        // 1) Find VP9/AV1 payload types
        let mut target_pts: Vec<&str> = Vec::new();
        for line in &lines {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("a=rtpmap:") {
                let mut it = rest.split_whitespace();
                let pt = it.next().unwrap_or("");
                let codec = it.next().unwrap_or("");
                if (codec.starts_with("VP9/90000") || codec.starts_with("AV1/90000"))
                    && !pt.is_empty()
                {
                    target_pts.push(pt);
                }
            }
        }
        if target_pts.is_empty() {
            return sdp.to_string();
        }

        // 2) Rewrite fmtp lines (minimal mutation)
        let mut out: Vec<String> = Vec::with_capacity(lines.len());
        for line in lines {
            let mut rewritten = line.to_string();

            for pt in &target_pts {
                let prefix = format!("a=fmtp:{pt} ");
                if rewritten.starts_with(&prefix) {
                    // Replace if present; append if not present
                    if let Some(pos) = rewritten.find("x-google-start-bitrate=") {
                        // replace existing value up to next ';' or end
                        let after = &rewritten[pos..];
                        let end =
                            after.find(';').map(|i| pos + i).unwrap_or_else(|| rewritten.len());
                        rewritten.replace_range(
                            pos..end,
                            &format!("x-google-start-bitrate={start_bitrate_kbps}"),
                        );
                    } else {
                        rewritten
                            .push_str(&format!(";x-google-start-bitrate={start_bitrate_kbps}"));
                    }
                    break;
                }
            }

            out.push(rewritten);
        }

        // Re-join using same EOL, and ensure trailing EOL (some parsers are picky)
        let mut munged = out.join(eol);
        if !munged.ends_with(eol) {
            munged.push_str(eol);
        }
        munged
    }

    pub async fn create_and_send_offer(&self, options: OfferOptions) -> EngineResult<()> {
        let mut inner = self.inner.lock().await;
        if options.ice_restart {
            inner.restarting_ice = true;
        }

        if self.peer_connection.signaling_state() == SignalingState::HaveLocalOffer {
            let remote_sdp = self.peer_connection.current_remote_description();
            if options.ice_restart && remote_sdp.is_some() {
                let remote_sdp = remote_sdp.unwrap();

                // Cancel the old renegotiation (Basically say the server rejected the previous
                // offer) So we can resend a new offer just after this
                self.peer_connection.set_remote_description(remote_sdp).await?;
            } else {
                inner.renegotiate = true;
                return Ok(());
            }
        } else if self.peer_connection.signaling_state() == SignalingState::Closed {
            log::warn!("peer connection is closed, cannot create offer");
            return Ok(());
        }

        let mut offer = self.peer_connection.create_offer(options).await?;
        let mut sdp = offer.to_string();

        if inner.single_pc_mode {
            // Fix inactive media m-lines to recvonly for single PC mode.
            // WebRTC can generate a=inactive even when transceivers are recvonly.
            let recvonly_munged = Self::munge_inactive_to_recvonly_for_media(&sdp);
            if recvonly_munged != sdp {
                match SessionDescription::parse(&recvonly_munged, offer.sdp_type()) {
                    Ok(parsed) => {
                        offer = parsed;
                        sdp = recvonly_munged;
                    }
                    Err(e) => {
                        log::warn!("Failed to parse recvonly-munged SDP: {e}");
                    }
                }
            }

            // Apply stereo and Opus NACK munging for single PC mode
            let stereo = Self::munge_stereo_for_audio(&sdp);
            let munged = Self::munge_opus_nack_for_offer(&stereo).unwrap_or(stereo);
            if munged != sdp {
                if let Some(parsed) = Self::parse_munged(&munged, offer.sdp_type()) {
                    offer = parsed;
                    sdp = munged;
                }
            }
        }

        let is_vp9 = sdp.contains(" VP9/90000");
        let is_av1 = sdp.contains(" AV1/90000");
        if is_vp9 || is_av1 {
            if let Some(start_kbps) = Self::compute_start_bitrate_kbps(inner.max_send_bitrate_bps) {
                log::info!(
                    "Applying x-google-start-bitrate={} kbps (ultimate_bps={:?})",
                    start_kbps,
                    inner.max_send_bitrate_bps
                );

                let munged = Self::munge_x_google_start_bitrate(&sdp, start_kbps);
                if munged != sdp {
                    log::info!("SDP munged successfully (VP9/AV1)");
                    match SessionDescription::parse(&munged, offer.sdp_type()) {
                        Ok(parsed) => offer = parsed,
                        Err(e) => log::warn!(
                            "Failed to parse munged SDP, falling back to original offer: {e}"
                        ),
                    }
                } else {
                    log::debug!("SDP munging produced no changes");
                }
            }
        }

        self.peer_connection.set_local_description(offer.clone()).await?;

        if let Some(handler) = self.on_offer_handler.lock().as_mut() {
            handler(offer);
        }

        Ok(())
    }
}

/// A section of an SDP, the session part or one m-section, as lines with their line endings.
/// `'s` borrows the lines and `'a` the SDP text.
#[derive(Clone, Copy)]
struct SdpSection<'s, 'a> {
    lines: &'s [&'a str],
}

impl<'s, 'a> SdpSection<'s, 'a> {
    /// Splits SDP lines into the session section followed by one section per `m=` line.
    fn split(lines: &'s [&'a str]) -> impl Iterator<Item = Self> {
        lines.chunk_by(|_, next| !next.starts_with("m=")).map(|lines| Self { lines })
    }

    /// The values of the `a=` lines, without the `a=` prefix and the line ending.
    fn attributes(self) -> impl Iterator<Item = &'a str> + use<'s, 'a> {
        self.lines.iter().filter_map(|line| line.trim_end().strip_prefix("a="))
    }

    /// Whether this is an audio m-section.
    fn is_audio(self) -> bool {
        self.lines.first().is_some_and(|line| line.starts_with("m=audio "))
    }

    /// The value of the `a=mid` line.
    fn mid(self) -> Option<&'a str> {
        self.attributes().find_map(|attribute| attribute.strip_prefix("mid:"))
    }

    /// The Opus payload types, from the `a=rtpmap` lines.
    fn opus_pts(self) -> impl Iterator<Item = &'a str> + use<'s, 'a> {
        self.lines.iter().copied().filter_map(opus_pt)
    }

    /// Whether payload type `pt` has plain `nack` feedback, directly or through the `*`
    /// wildcard. `nack pli` is a different feedback type and does not count.
    fn has_nack(self, pt: &str) -> bool {
        self.attributes().filter_map(|attribute| attribute.strip_prefix("rtcp-fb:")).any(
            |feedback| {
                let mut fields = feedback.split_whitespace();
                matches!(fields.next(), Some(fb_pt) if fb_pt == pt || fb_pt == "*")
                    && fields.next() == Some("nack")
                    && fields.next().is_none()
            },
        )
    }

    /// Whether Opus payload type `pt` has `stereo=1` on its `a=fmtp` line.
    fn has_stereo(self, pt: &str) -> bool {
        self.attributes().filter_map(|attribute| attribute.strip_prefix("fmtp:")).any(|fmtp| {
            let Some(params) = fmtp.strip_prefix(pt) else { return false };
            params.starts_with(char::is_whitespace)
                && params.trim_start().split(';').any(|kv| kv.trim() == "stereo=1")
        })
    }
}

/// Returns the payload type of an `a=rtpmap` line for Opus, matching the name in any case.
fn opus_pt(line: &str) -> Option<&str> {
    let mut fields = line.trim_end().strip_prefix("a=rtpmap:")?.split_whitespace();
    let pt = fields.next()?;
    fields.next()?.split('/').next()?.eq_ignore_ascii_case("opus").then_some(pt)
}

#[cfg(test)]
mod tests {
    use super::PeerTransport;

    // Upstream #1252: queue a second offer while the first answer is in flight.
    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn renegotiation_does_not_deadlock() {
        use libwebrtc::prelude::*;
        use std::{
            sync::{Arc, Mutex},
            time::Duration,
        };

        let factory = PeerConnectionFactory::default();
        let config = RtcConfiguration {
            ice_servers: vec![],
            continual_gathering_policy: ContinualGatheringPolicy::GatherOnce,
            ice_transport_type: IceTransportsType::All,
        };
        let alice = factory.create_peer_connection(config.clone()).unwrap();
        let bob = factory.create_peer_connection(config).unwrap();
        let _dc = alice.create_data_channel("renegotiation", DataChannelInit::default()).unwrap();
        let transport =
            PeerTransport::new(alice.clone(), livekit_protocol::SignalTarget::Publisher, true);
        let offers = Arc::new(Mutex::new(Vec::new()));
        let emitted = offers.clone();
        transport.on_offer(Some(Box::new(move |offer| emitted.lock().unwrap().push(offer))));

        transport.create_and_send_offer(OfferOptions::default()).await.unwrap();
        assert_eq!(alice.signaling_state(), SignalingState::HaveLocalOffer);
        let offer = offers.lock().unwrap()[0].clone();
        bob.set_remote_description(offer).await.unwrap();
        let answer = bob.create_answer(AnswerOptions::default()).await.unwrap();
        bob.set_local_description(answer.clone()).await.unwrap();
        transport.create_and_send_offer(OfferOptions::default()).await.unwrap();
        assert_eq!(offers.lock().unwrap().len(), 1);
        tokio::time::timeout(Duration::from_secs(10), transport.set_remote_description(answer))
            .await
            .expect("deferred renegotiation deadlocked")
            .unwrap();
        assert_eq!(offers.lock().unwrap().len(), 2);
        assert_eq!(alice.signaling_state(), SignalingState::HaveLocalOffer);
        alice.close();
        bob.close();
    }

    #[test]
    fn no_vp9_or_av1_is_noop() {
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\n\
a=rtpmap:96 VP8/90000\n\
a=fmtp:96 some=param\n";
        let out = PeerTransport::munge_x_google_start_bitrate(sdp, 3200);
        assert_eq!(out, sdp, "should not change SDP if no VP9/AV1 present");
    }

    #[test]
    fn vp9_with_fmtp_appends_start_bitrate_and_preserves_lf_and_trailing_eol() {
        // LF-only SDP, ends with \n already
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=video 9 UDP/TLS/RTP/SAVPF 98\n\
a=rtpmap:98 VP9/90000\n\
a=fmtp:98 profile-id=0\n";
        let out = PeerTransport::munge_x_google_start_bitrate(sdp, 3200);

        assert!(out.contains("a=fmtp:98 profile-id=0;x-google-start-bitrate=3200\n"));
        assert!(!out.contains("\r\n"), "should preserve LF-only line endings");
        assert!(out.ends_with('\n'), "should end with a trailing LF");
    }

    #[test]
    fn av1_with_fmtp_replaces_existing_start_bitrate_value() {
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=video 9 UDP/TLS/RTP/SAVPF 104\n\
a=rtpmap:104 AV1/90000\n\
a=fmtp:104 x-google-start-bitrate=1000;foo=bar\n";
        let out = PeerTransport::munge_x_google_start_bitrate(sdp, 2500);
        assert!(
            out.contains("a=fmtp:104 x-google-start-bitrate=2500;foo=bar\n"),
            "should replace existing x-google-start-bitrate value and keep other params"
        );
        assert!(!out.contains("x-google-start-bitrate=1000"), "old bitrate value should be gone");
    }

    #[test]
    fn vp9_without_fmtp_line_is_noop() {
        // VP9 rtpmap exists, but no fmtp: function intentionally does not insert a new fmtp line.
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=video 9 UDP/TLS/RTP/SAVPF 98\n\
a=rtpmap:98 VP9/90000\n";
        let out = PeerTransport::munge_x_google_start_bitrate(sdp, 3200);
        assert_eq!(
            out, sdp,
            "should not modify SDP if there is no fmtp line for the VP9/AV1 payload type"
        );
    }

    #[test]
    fn preserves_crlf_and_adds_trailing_crlf_if_missing() {
        // CRLF SDP without trailing CRLF at the end (common edge)
        let sdp = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 98\r\n\
a=rtpmap:98 VP9/90000\r\n\
a=fmtp:98 profile-id=0"; // <- no final \r\n
        let out = PeerTransport::munge_x_google_start_bitrate(sdp, 3200);
        assert!(out.contains("a=fmtp:98 profile-id=0;x-google-start-bitrate=3200\r\n"));
        assert!(out.contains("\r\n"), "should keep CRLF line endings");
        assert!(out.ends_with("\r\n"), "should ensure trailing CRLF");
        assert!(!out.contains("\n") || out.contains("\r\n"), "should not introduce lone LF");
    }

    #[test]
    fn multiple_pts_vp9_and_av1_only_mutate_matching_fmtp_lines() {
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 98 104\n\
a=rtpmap:96 VP8/90000\n\
a=rtpmap:98 VP9/90000\n\
a=rtpmap:104 AV1/90000\n\
a=fmtp:96 foo=bar\n\
a=fmtp:98 profile-id=0\n\
a=fmtp:104 x-google-start-bitrate=1111;baz=qux\n";
        let out = PeerTransport::munge_x_google_start_bitrate(sdp, 2222);
        // VP8 fmtp should be unchanged
        assert!(out.contains("a=fmtp:96 foo=bar\n"));
        // VP9 fmtp should get appended
        assert!(out.contains("a=fmtp:98 profile-id=0;x-google-start-bitrate=2222\n"));
        // AV1 fmtp should get replaced
        assert!(out.contains("a=fmtp:104 x-google-start-bitrate=2222;baz=qux\n"));
        assert!(!out.contains("a=fmtp:104 x-google-start-bitrate=1111"));
    }

    #[test]
    fn does_not_duplicate_start_bitrate_when_already_present_no_semicolon_following() {
        // Existing x-google-start-bitrate at end of line (no trailing ';')
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=video 9 UDP/TLS/RTP/SAVPF 98\n\
a=rtpmap:98 VP9/90000\n\
a=fmtp:98 profile-id=0;x-google-start-bitrate=1000\n";
        let out = PeerTransport::munge_x_google_start_bitrate(sdp, 3000);
        assert!(out.contains("a=fmtp:98 profile-id=0;x-google-start-bitrate=3000\n"));
        assert!(!out.contains("x-google-start-bitrate=1000"));
        // ensure only one occurrence
        assert_eq!(out.matches("x-google-start-bitrate=").count(), 1);
    }

    #[test]
    fn inactive_media_is_munged_to_recvonly_for_all_rtp_sections() {
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\n\
a=inactive\n\
a=rtpmap:111 opus/48000/2\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\n\
a=inactive\n\
m=text 9 UDP/TLS/RTP/SAVPF 98\n\
a=inactive\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\n\
a=inactive\n";
        let out = PeerTransport::munge_inactive_to_recvonly_for_media(sdp);
        assert!(out.contains("m=audio 9 UDP/TLS/RTP/SAVPF 111\na=recvonly\n"));
        assert!(out.contains("m=text 9 UDP/TLS/RTP/SAVPF 98\na=recvonly\n"));
        assert_eq!(out.matches("a=recvonly").count(), 4);
        assert_eq!(out.matches("a=inactive").count(), 0);
    }

    #[test]
    fn inactive_application_section_is_not_munged() {
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\n\
a=inactive\n\
m=application 9 UDP/DTLS/SCTP webrtc-datachannel\n\
a=inactive\n";
        let out = PeerTransport::munge_inactive_to_recvonly_for_media(sdp);
        assert!(out.contains("m=audio 9 UDP/TLS/RTP/SAVPF 111\na=recvonly\n"));
        assert!(out.contains("m=application 9 UDP/DTLS/SCTP webrtc-datachannel\na=inactive\n"));
    }

    #[test]
    fn stereo_is_added_for_opus_fmtp_only_once() {
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111 0\n\
a=rtpmap:111 opus/48000/2\n\
a=rtpmap:0 PCMU/8000\n\
a=fmtp:111 minptime=10;useinbandfec=1\n\
a=fmtp:0 foo=bar\n";
        let out = PeerTransport::munge_stereo_for_audio(sdp);
        assert!(out.contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1\n"));
        assert!(out.contains("a=fmtp:0 foo=bar\n"));
        assert_eq!(out.matches("stereo=1").count(), 1);
    }

    #[test]
    fn stereo_munging_is_idempotent_when_stereo_already_present() {
        let sdp = "v=0\n\
o=- 0 0 IN IP4 127.0.0.1\n\
s=-\n\
t=0 0\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\n\
a=rtpmap:111 opus/48000/2\n\
a=fmtp:111 minptime=10;stereo=1\n";
        let out = PeerTransport::munge_stereo_for_audio(sdp);
        assert_eq!(out.matches("stereo=1").count(), 1);
    }

    // Opus NACK (upstream #1683).

    /// An audio m-section with Opus on payload type 111, as libwebrtc writes it.
    fn audio_section(mid: &str, direction: &str, extra: &str) -> String {
        format!(
            "m=audio 9 UDP/TLS/RTP/SAVPF 111 0\r\n\
a=mid:{mid}\r\n\
a={direction}\r\n\
a=rtpmap:111 OPUS/48000/2\r\n\
{extra}\
a=rtcp-fb:111 transport-cc\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n\
a=rtpmap:0 PCMU/8000\r\n"
        )
    }

    fn sdp(sections: &[String]) -> String {
        format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n{}", sections.concat())
    }

    const NACK: &str = "a=rtcp-fb:111 nack\r\n";

    #[test]
    fn offer_nack_on_every_audio_section() {
        let video = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:3\r\na=rtpmap:96 VP8/90000\r\n";
        let offer = sdp(&[
            audio_section("0", "sendonly", ""),
            audio_section("1", "recvonly", ""),
            audio_section("2", "sendrecv", ""),
            video.to_string(),
        ]);
        let out = PeerTransport::munge_opus_nack_for_offer(&offer);
        let expected = sdp(&[
            audio_section("0", "sendonly", NACK),
            audio_section("1", "recvonly", NACK),
            audio_section("2", "sendrecv", NACK),
            video.to_string(),
        ]);
        assert_eq!(out, Some(expected));
    }

    /// Every Opus payload type gets NACK, with LF or CRLF line endings. `nack pli` is not plain
    /// NACK, and other codecs and sections, even with the same payload type, stay unchanged.
    #[test]
    fn offer_nack_on_every_opus_payload_type() {
        for eol in ["\n", "\r\n"] {
            let offer = [
                "v=0",
                "m=audio 9 UDP/TLS/RTP/SAVPF 109 112 0",
                "a=rtpmap:109 OPUS/48000/2",
                "a=rtcp-fb:109 nack pli",
                "a=rtpmap:112 opus/48000/2",
                "a=rtpmap:0 PCMU/8000",
                "m=video 9 UDP/TLS/RTP/SAVPF 109",
                "a=rtpmap:109 VP8/90000",
                "",
            ]
            .join(eol);
            let expected = [
                "v=0",
                "m=audio 9 UDP/TLS/RTP/SAVPF 109 112 0",
                "a=rtpmap:109 OPUS/48000/2",
                "a=rtcp-fb:109 nack",
                "a=rtcp-fb:109 nack pli",
                "a=rtpmap:112 opus/48000/2",
                "a=rtcp-fb:112 nack",
                "a=rtpmap:0 PCMU/8000",
                "m=video 9 UDP/TLS/RTP/SAVPF 109",
                "a=rtpmap:109 VP8/90000",
                "",
            ]
            .join(eol);
            let out = PeerTransport::munge_opus_nack_for_offer(&offer);
            assert_eq!(out.as_deref(), Some(expected.as_str()));
            assert_eq!(PeerTransport::munge_opus_nack_for_offer(&expected), None);
        }
    }

    /// An Opus `a=rtpmap` as the last line, without a line ending, still gets NACK on its own line.
    #[test]
    fn offer_nack_after_last_line_without_line_ending() {
        for eol in ["\n", "\r\n"] {
            let offer =
                ["v=0", "m=audio 9 UDP/TLS/RTP/SAVPF 111", "a=rtpmap:111 opus/48000/2"].join(eol);
            let expected = format!("{offer}{eol}a=rtcp-fb:111 nack{eol}");
            assert_eq!(PeerTransport::munge_opus_nack_for_offer(&offer), Some(expected));
        }
    }

    /// Existing plain NACK, also through the `*` wildcard or with a tab, is not added twice,
    /// and it counts as NACK in an offer that an answer mirrors.
    #[test]
    fn existing_nack_is_kept_and_mirrored() {
        for feedback in
            ["a=rtcp-fb:111 nack\r\n", "a=rtcp-fb:* nack\r\n", "a=rtcp-fb:111\tnack\r\n"]
        {
            let offer = sdp(&[audio_section("0", "sendonly", feedback)]);
            assert_eq!(PeerTransport::munge_opus_nack_for_offer(&offer), None);

            let answer = sdp(&[audio_section("0", "recvonly", "")]);
            assert_eq!(
                PeerTransport::munge_opus_nack_for_answer(&answer, &offer),
                Some(sdp(&[audio_section("0", "recvonly", NACK)]))
            );
        }
        let no_opus = "v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 0\na=rtpmap:0 PCMU/8000\n";
        assert_eq!(PeerTransport::munge_opus_nack_for_offer(no_opus), None);
        assert_eq!(PeerTransport::munge_opus_nack_for_offer(""), None);
    }

    #[test]
    fn answer_nack_mirrors_offer_by_mid() {
        let offer =
            sdp(&[audio_section("0", "sendonly", NACK), audio_section("1", "sendonly", "")]);
        let answer = sdp(&[audio_section("0", "recvonly", ""), audio_section("1", "recvonly", "")]);
        let out = PeerTransport::munge_opus_nack_for_answer(&answer, &offer);
        let expected =
            sdp(&[audio_section("0", "recvonly", NACK), audio_section("1", "recvonly", "")]);
        assert_eq!(out, Some(expected));
    }

    #[test]
    fn answer_untouched_when_offer_has_no_nack() {
        let offer = sdp(&[audio_section("0", "sendonly", "")]);
        let answer = sdp(&[audio_section("0", "recvonly", "")]);
        assert_eq!(PeerTransport::munge_opus_nack_for_answer(&answer, &offer), None);
    }

    #[test]
    fn answer_stereo_mirrors_offer_by_mid() {
        let stereo_offer = audio_section("0", "sendonly", "")
            .replace("useinbandfec=1", "useinbandfec=1;stereo=1");
        let mono_offer = audio_section("1", "sendonly", "");
        let offer = sdp(&[stereo_offer, mono_offer]);
        let answer = sdp(&[audio_section("0", "recvonly", ""), audio_section("1", "recvonly", "")]);
        let expected = sdp(&[
            audio_section("0", "recvonly", "")
                .replace("useinbandfec=1", "useinbandfec=1;stereo=1"),
            audio_section("1", "recvonly", ""),
        ]);
        assert_eq!(PeerTransport::munge_opus_stereo_for_answer(&answer, &offer), Some(expected));
        assert_eq!(PeerTransport::munge_opus_stereo_for_answer(&answer, &answer), None);
    }

    // The tests below run the munges on SDP that libwebrtc writes and parses. They are adapted
    // from upstream #1683 (itself from livekit/rust-sdks#1695). Upstream's initial-offer test
    // is not taken: this fork does not send an offer with the join request.

    #[cfg(feature = "tokio")]
    const ALL_DIRECTIONS: [libwebrtc::prelude::RtpTransceiverDirection; 3] = [
        libwebrtc::prelude::RtpTransceiverDirection::SendOnly,
        libwebrtc::prelude::RtpTransceiverDirection::RecvOnly,
        libwebrtc::prelude::RtpTransceiverDirection::SendRecv,
    ];

    /// Creates a peer connection with one audio transceiver per direction.
    #[cfg(feature = "tokio")]
    fn pc_with_audio(
        factory: &libwebrtc::prelude::PeerConnectionFactory,
        directions: &[libwebrtc::prelude::RtpTransceiverDirection],
    ) -> libwebrtc::prelude::PeerConnection {
        use libwebrtc::prelude::{MediaType, RtcConfiguration, RtpTransceiverInit};

        let pc = factory.create_peer_connection(RtcConfiguration::default()).unwrap();
        for &direction in directions {
            pc.add_transceiver_for_media(
                MediaType::Audio,
                RtpTransceiverInit { direction, stream_ids: vec![], send_encodings: vec![] },
            )
            .unwrap();
        }
        pc
    }

    /// For each audio section of `sdp`, whether every Opus payload type has plain NACK.
    #[cfg(feature = "tokio")]
    fn audio_nack(sdp: &str) -> Vec<bool> {
        sdp.split("\nm=")
            .filter(|section| section.starts_with("audio "))
            .map(|section| {
                let pts: Vec<&str> = section
                    .lines()
                    .filter_map(|line| {
                        let (pt, codec) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
                        codec.to_ascii_lowercase().starts_with("opus/").then_some(pt)
                    })
                    .collect();
                assert!(!pts.is_empty(), "audio section without Opus: {section}");
                pts.iter()
                    .all(|pt| section.lines().any(|line| line == format!("a=rtcp-fb:{pt} nack")))
            })
            .collect()
    }

    /// Later offers have NACK in every direction in single PC mode, and none in dual PC mode.
    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn offers_have_opus_nack_only_in_single_pc_mode() {
        use libwebrtc::prelude::*;
        use livekit_protocol as proto;
        use std::sync::{Arc, Mutex};

        let factory = PeerConnectionFactory::default();
        for single_pc in [true, false] {
            let transport = PeerTransport::new(
                pc_with_audio(&factory, &ALL_DIRECTIONS),
                proto::SignalTarget::Publisher,
                single_pc,
            );
            let offers = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&offers);
            transport.on_offer(Some(Box::new(move |offer| captured.lock().unwrap().push(offer))));

            transport.create_and_send_offer(OfferOptions::default()).await.unwrap();
            let offer = offers.lock().unwrap().last().expect("no offer sent").to_string();
            assert_eq!(audio_nack(&offer), [single_pc; 3], "single_pc_mode={single_pc}");
            transport.close();
        }
    }

    /// A dual PC answer has NACK exactly when the remote offer has it. libwebrtc alone drops
    /// it from the answer. This is the path Rift's calls take: they run dual PC.
    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn dual_pc_answer_mirrors_offer_nack() {
        use libwebrtc::prelude::*;
        use livekit_protocol as proto;

        let factory = PeerConnectionFactory::default();
        for offer_nack in [true, false] {
            let remote = pc_with_audio(&factory, &[RtpTransceiverDirection::SendOnly]);
            let mut offer = remote.create_offer(OfferOptions::default()).await.unwrap();
            if offer_nack {
                let sdp = PeerTransport::munge_opus_nack_for_offer(&offer.to_string())
                    .expect("libwebrtc offered Opus NACK already");
                offer = SessionDescription::parse(&sdp, offer.sdp_type()).unwrap();
            }
            assert_eq!(audio_nack(&offer.to_string()), [offer_nack]);
            remote.set_local_description(offer.clone()).await.unwrap();

            let transport = PeerTransport::new(
                factory.create_peer_connection(RtcConfiguration::default()).unwrap(),
                proto::SignalTarget::Subscriber,
                /* single_pc_mode= */ false,
            );
            let answer = transport.create_anwser(offer, AnswerOptions::default()).await.unwrap();
            assert_eq!(audio_nack(&answer.to_string()), [offer_nack], "offer_nack={offer_nack}");
            let local = transport.peer_connection().current_local_description().unwrap();
            assert_eq!(audio_nack(&local.to_string()), [offer_nack]);
            remote.set_remote_description(answer).await.unwrap();

            transport.close();
            remote.close();
        }
    }
}
