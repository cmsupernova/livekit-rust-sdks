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
    collections::{HashMap, VecDeque},
    convert::TryInto,
    fmt::Debug,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use libwebrtc::{peer_connection::BitrateSettings, prelude::*, stats::RtcStats};
use livekit_api::signal_client::{SignalClient, SignalEvent, SignalEvents};
use livekit_datatrack::backend as dt;
use livekit_protocol::{self as proto};
use livekit_runtime::{sleep, JoinHandle};
use parking_lot::Mutex;
use prost::Message;
use proto::{
    debouncer::{self, Debouncer},
    SignalTarget,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{
    mpsc::{self, WeakUnboundedSender},
    oneshot, watch, Notify,
};

use super::pending::Pending;
use super::{rtc_events, EngineError, EngineOptions, EngineResult, SimulateScenario};
use crate::{
    e2ee::EncryptionType,
    id::ParticipantIdentity,
    rtc_engine::dc_sender::{DataChannelSender, DataChannelSenderOptions},
    utils::{
        ttl_map::TtlMap,
        tx_queue::{TxQueue, TxQueueItem},
    },
    ChatMessage, TranscriptionSegment,
};
use crate::{
    id::ParticipantSid,
    options::TrackPublishOptions,
    prelude::TrackKind,
    room::{
        e2ee::manager::E2eeManager, participant::audio_track_request, DisconnectReason, JoinTrack,
    },
    rtc_engine::{
        lk_runtime::LkRuntime,
        peer_transport::PeerTransport,
        rtc_events::{RtcEvent, RtcEvents},
    },
    track::LocalTrack,
    DataPacketKind,
};

pub const ICE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const TRACK_PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);
pub const LOSSY_DC_LABEL: &str = "_lossy";
pub const RELIABLE_DC_LABEL: &str = "_reliable";
pub const DATA_TRACK_DC_LABEL: &str = "_data_track";
pub const RELIABLE_RECEIVED_STATE_TTL: Duration = Duration::from_secs(30);
pub const PUBLISHER_NEGOTIATION_FREQUENCY: Duration = Duration::from_millis(150);
pub const INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD: u64 = 2 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum NegotiationState {
    Idle,
    InProgress,
    PendingRetry,
}

struct NegotiationQueue {
    state: Arc<Mutex<NegotiationState>>,
    waker: Arc<Notify>,
    waiting_for_answer: AtomicBool,
}

impl NegotiationQueue {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(NegotiationState::Idle)),
            waker: Arc::new(Notify::new()),
            waiting_for_answer: AtomicBool::new(false),
        }
    }

    // The state lock is also the worker ownership lock. Never publish Idle
    // before relinquishing ownership, or a racing request can be orphaned.
    fn request(&self) -> bool {
        let mut state = self.state.lock();
        if *state == NegotiationState::Idle {
            *state = NegotiationState::InProgress;
            true
        } else {
            *state = NegotiationState::PendingRetry;
            false
        }
    }

    fn take_retry(&self) -> bool {
        let mut state = self.state.lock();
        let retry = *state == NegotiationState::PendingRetry;
        *state = if retry { NegotiationState::InProgress } else { NegotiationState::Idle };
        retry
    }
}

pub type SessionEmitter = mpsc::UnboundedSender<SessionEvent>;
pub type SessionEvents = mpsc::UnboundedReceiver<SessionEvent>;

#[derive(Debug, Clone)]
pub struct SessionStats {
    pub publisher_stats: Vec<RtcStats>,
    pub subscriber_stats: Vec<RtcStats>,
}

#[derive(Debug)]
pub enum SessionEvent {
    ParticipantUpdate {
        updates: Vec<proto::ParticipantInfo>,
    },
    Data {
        // None when the data comes from the ServerSDK (So no real participant)
        participant_sid: Option<ParticipantSid>,
        participant_identity: Option<ParticipantIdentity>,
        payload: Vec<u8>,
        topic: Option<String>,
        kind: DataPacketKind,
        encryption_type: proto::encryption::Type,
    },
    ChatMessage {
        participant_identity: ParticipantIdentity,
        message: ChatMessage,
    },
    Transcription {
        participant_identity: ParticipantIdentity,
        track_sid: String,
        segments: Vec<TranscriptionSegment>,
    },
    SipDTMF {
        // None when the data comes from the ServerSDK (So no real participant)
        participant_identity: Option<ParticipantIdentity>,
        code: u32,
        digit: Option<String>,
    },
    RpcRequest {
        caller_identity: Option<ParticipantIdentity>,
        request_id: String,
        method: String,
        payload: String,
        response_timeout: Duration,
        version: u32,
    },
    RpcResponse {
        request_id: String,
        payload: Option<String>,
        error: Option<proto::RpcError>,
    },
    RpcAck {
        request_id: String,
    },
    MediaTrack {
        track: MediaStreamTrack,
        stream: MediaStream,
        transceiver: RtpTransceiver,
    },
    SpeakersChanged {
        speakers: Vec<proto::SpeakerInfo>,
    },
    ConnectionQuality {
        updates: Vec<proto::ConnectionQualityInfo>,
    },
    RoomUpdate {
        room: proto::Room,
    },
    RoomMoved {
        moved: proto::RoomMovedResponse,
    },
    LocalTrackSubscribed {
        track_sid: String,
    },
    SubscribedQualityUpdate(proto::SubscribedQualityUpdate),
    PublisherNegotiated,
    Close {
        source: String,
        reason: DisconnectReason,
        action: proto::leave_request::Action,
        retry_now: bool,
    },
    DataStreamHeader {
        header: proto::data_stream::Header,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    },
    DataStreamChunk {
        chunk: proto::data_stream::Chunk,
        participant_identity: String,
        encryption_type: proto::encryption::Type,
    },
    DataStreamTrailer {
        trailer: proto::data_stream::Trailer,
        participant_identity: String,
    },
    DataChannelBufferedAmountLowThresholdChanged {
        kind: DataPacketKind,
        threshold: u64,
    },
    RefreshToken {
        url: String,
        token: String,
    },
    TrackMuted {
        sid: String,
        muted: bool,
    },
    LocalDataTrackInput(dt::local::InputEvent),
    RemoteDataTrackInput(dt::remote::InputEvent),
}

#[derive(Debug)]
struct DataChannelEvent {
    kind: DataPacketKind,
    detail: DataChannelEventDetail,
}

#[derive(Debug)]
enum DataChannelEventDetail {
    /// Publish data packet.
    PublishPacket(PublishPacketRequest),
    /// Publish data packet that has already been encoded.
    PublishData(PublishDataRequest),
    /// RTC buffered amount changed.
    BufferedAmountChange(u64),
    /// Enqueue reliable packets for retry starting from the given sequence number.
    RetryFrom(u32),
}

#[derive(Debug)]
struct PublishPacketRequest {
    /// Unencoded data packet.
    packet: proto::DataPacket,

    /// Notifies the caller once the request has been fulfilled.
    completion_tx: oneshot::Sender<Result<(), EngineError>>,
}

#[derive(Debug)]
struct PublishDataRequest {
    /// Encoded data packet.
    encoded_packet: EncodedPacket,

    /// Notifies the caller once the request has been fulfilled.
    ///
    /// For retries, this will be `None`.
    ///
    completion_tx: Option<oneshot::Sender<Result<(), EngineError>>>,
}

#[derive(Debug)]
struct EncodedPacket {
    /// Encoded packet data.
    data: Vec<u8>,
    /// Packet's sequence number from [`proto::DataPacket::sequence`].
    sequence: u32,
}

impl Into<EncodedPacket> for proto::DataPacket {
    fn into(self) -> EncodedPacket {
        EncodedPacket { data: self.encode_to_vec(), sequence: self.sequence }
    }
}

fn convert_encrypted_to_data_packet_value(
    encrypted_value: proto::encrypted_packet_payload::Value,
) -> proto::data_packet::Value {
    match encrypted_value {
        proto::encrypted_packet_payload::Value::User(user) => proto::data_packet::Value::User(user),
        proto::encrypted_packet_payload::Value::ChatMessage(msg) => {
            proto::data_packet::Value::ChatMessage(msg)
        }
        proto::encrypted_packet_payload::Value::RpcRequest(req) => {
            proto::data_packet::Value::RpcRequest(req)
        }
        proto::encrypted_packet_payload::Value::RpcResponse(resp) => {
            proto::data_packet::Value::RpcResponse(resp)
        }
        proto::encrypted_packet_payload::Value::RpcAck(ack) => {
            proto::data_packet::Value::RpcAck(ack)
        }
        proto::encrypted_packet_payload::Value::StreamHeader(header) => {
            proto::data_packet::Value::StreamHeader(header)
        }
        proto::encrypted_packet_payload::Value::StreamChunk(chunk) => {
            proto::data_packet::Value::StreamChunk(chunk)
        }
        proto::encrypted_packet_payload::Value::StreamTrailer(trailer) => {
            proto::data_packet::Value::StreamTrailer(trailer)
        }
    }
}

fn convert_data_packet_to_encrypted_value(
    value: proto::data_packet::Value,
) -> Option<proto::encrypted_packet_payload::Value> {
    match value {
        proto::data_packet::Value::User(user) => {
            Some(proto::encrypted_packet_payload::Value::User(user))
        }
        proto::data_packet::Value::ChatMessage(msg) => {
            Some(proto::encrypted_packet_payload::Value::ChatMessage(msg))
        }
        proto::data_packet::Value::RpcRequest(req) => {
            Some(proto::encrypted_packet_payload::Value::RpcRequest(req))
        }
        proto::data_packet::Value::RpcResponse(resp) => {
            Some(proto::encrypted_packet_payload::Value::RpcResponse(resp))
        }
        proto::data_packet::Value::RpcAck(ack) => {
            Some(proto::encrypted_packet_payload::Value::RpcAck(ack))
        }
        proto::data_packet::Value::StreamHeader(header) => {
            Some(proto::encrypted_packet_payload::Value::StreamHeader(header))
        }
        proto::data_packet::Value::StreamChunk(chunk) => {
            Some(proto::encrypted_packet_payload::Value::StreamChunk(chunk))
        }
        proto::data_packet::Value::StreamTrailer(trailer) => {
            Some(proto::encrypted_packet_payload::Value::StreamTrailer(trailer))
        }
        _ => None,
    }
}

impl TxQueueItem for EncodedPacket {
    fn buffered_size(&self) -> usize {
        self.data.len()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IceCandidateJson {
    pub sdp_mid: String,
    pub sdp_m_line_index: i32,
    pub candidate: String,
}

/// How long a start bitrate still describes the link while it waits for video.
/// Covers slow ICE/TURN connects (`ICE_CONNECT_TIMEOUT` + `TRACK_PUBLISH_TIMEOUT`)
/// while still expiring before a long-lived audio-only room adds video later.
const BITRATE_SEED_FRESH: Duration = Duration::from_secs(30);

/// libwebrtc caps a new connection at 2 Mbps until its first video answer
/// (`WebRTC-PcFactoryDefaultBitrates`). A start bitrate set before then is
/// clamped to 2 Mbps, and lifting the cap does not bring it back, so it is kept
/// here and applied again after that answer.
enum BitrateSeed {
    AwaitingVideo(Option<(BitrateSettings, Instant)>),
    VideoNegotiated,
}

impl BitrateSeed {
    fn remember(&mut self, settings: BitrateSettings) {
        if let Self::AwaitingVideo(seed) = self {
            *seed = Some((settings, Instant::now()));
        }
    }

    /// The seed to apply again, once, on the first answer that accepts video.
    fn on_answer(&mut self, sdp: &str) -> Option<BitrateSettings> {
        if !answer_accepts_video(sdp) {
            return None;
        }
        match std::mem::replace(self, Self::VideoNegotiated) {
            Self::AwaitingVideo(Some((settings, set_at)))
                if settings.start_bitrate_bps.is_some()
                    && set_at.elapsed() < BITRATE_SEED_FRESH =>
            {
                Some(settings)
            }
            _ => None,
        }
    }
}

/// True if the answer accepts at least one outbound video section from this
/// peer (port != 0, and neither `a=inactive` nor `a=sendonly`).
fn answer_accepts_video(sdp: &str) -> bool {
    let mut in_video = false;
    let mut section_ok = false;

    for raw_line in sdp.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if in_video && section_ok {
                return true;
            }
            in_video = rest.starts_with("video ");
            section_ok = in_video
                && rest
                    .strip_prefix("video ")
                    .and_then(|r| r.split_whitespace().next())
                    .is_some_and(|port| port != "0");
        } else if in_video && matches!(line, "a=inactive" | "a=sendonly") {
            section_ok = false;
        }
    }

    in_video && section_ok
}

// LiveKit advertises High Level 5.0. Avoid negotiating a hardware-only
// profile whose SPS would have to be rejected once capture starts.
#[cfg(not(target_arch = "wasm32"))]
fn high_fits_receiver(width: u32, height: u32, fps: f64) -> bool {
    let blocks = u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16));
    blocks > 0 && blocks <= 22_080 && fps > 0.0 && (blocks as f64) * fps <= 589_824.0
}

/// What the server said to a track registered with the join.
#[derive(Clone)]
enum JoinReply {
    Waiting,
    Published(proto::TrackInfo),
    Failed,
}

/// A track that went out in the join's first offer, held until `publish_track`
/// takes it.
struct HeldTrack {
    cid: String,
    transceiver: RtpTransceiver,
    reply: watch::Receiver<JoinReply>,
}

/// Whether the join may carry this track. An unmuted track that sends nothing
/// is dropped by the server after 30 seconds; a muted one can wait.
fn may_join_with(request: &proto::AddTrackRequest, join_response: &proto::JoinResponse) -> bool {
    request.muted
        && join_response.participant.as_ref().and_then(|p| p.permission.as_ref()).is_some_and(
            |grant| {
                grant.can_publish
                    && (grant.can_publish_sources.is_empty()
                        || grant.can_publish_sources.contains(&request.source))
            },
        )
}

/// Fields shared with rtc_task and signal_task
struct SessionInner {
    signal_client: Arc<SignalClient>,
    has_published: AtomicBool,
    fast_publish: AtomicBool,

    publisher_pc: PeerTransport,
    /// In single peer connection mode, this is None and publisher_pc handles both send/receive
    subscriber_pc: Option<PeerTransport>,
    /// Whether single peer connection mode is active
    single_pc_mode: bool,
    /// Mapping from SDP mid to track ID, used for track resolution in single PC mode
    mid_to_track_id: Mutex<HashMap<String, String>>,

    pending_tracks: Pending<String, proto::TrackInfo>,
    join_track: Mutex<Option<HeldTrack>>,

    // Publisher data channels
    // used to send data to other participants (The SFU forwards the messages)
    lossy_dc: DataChannel,
    lossy_dc_buffered_amount_low_threshold: AtomicU64,
    reliable_dc: DataChannel,
    reliable_dc_buffered_amount_low_threshold: AtomicU64,
    data_track_dc: DataChannel,

    /// Next sequence number for reliable packets.
    next_packet_sequence: AtomicU32,

    /// Time to live (TTL) map between publisher SID and last sequence number.
    packet_rx_state: Mutex<TtlMap<String, u32>>,

    participant_info: SessionParticipantInfo,

    dc_emitter: mpsc::UnboundedSender<DataChannelEvent>,

    // Keep a strong reference to the subscriber datachannels,
    // so we can receive data from other participants
    sub_lossy_dc: Mutex<Option<DataChannel>>,
    sub_reliable_dc: Mutex<Option<DataChannel>>,
    sub_data_track_dc: Mutex<Option<DataChannel>>,

    /// Channel for sending data track packets.
    dt_packet_tx: mpsc::Sender<Bytes>,

    closed: AtomicBool,
    emitter: SessionEmitter,

    options: EngineOptions,
    bitrate_seed: Mutex<BitrateSeed>,
    negotiation_debouncer: Mutex<Option<Debouncer>>,
    negotiation_queue: NegotiationQueue,

    pending_requests: Pending<u32, proto::RequestResponse>,

    e2ee_manager: Option<E2eeManager>,
    subscriber_primary: bool,
}

/// Information about the local participant needed for outgoing
/// data packets.
struct SessionParticipantInfo {
    sid: ParticipantSid,
    identity: ParticipantIdentity,
}

impl SessionParticipantInfo {
    /// Extracts participant info from a join response.
    fn from_join(join_response: &proto::JoinResponse) -> Option<Self> {
        let Some(info) = &join_response.participant else { None? };
        Some(Self {
            sid: info.sid.clone().try_into().ok()?,
            identity: info.identity.clone().try_into().ok()?,
        })
    }
}

/// This struct holds a WebRTC session
/// The session changes at every reconnection
///
/// RTCSession is also responsable for the signaling and the negotation
pub struct RtcSession {
    inner: Arc<SessionInner>,
    handle: Mutex<Option<SessionHandle>>,
}

impl Debug for RtcSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtcSession").finish()
    }
}

struct SessionHandle {
    close_tx: watch::Sender<bool>, // false = is_running
    signal_task: JoinHandle<()>,
    rtc_task: JoinHandle<()>,
    dc_task: JoinHandle<()>,
    dt_sender_task: JoinHandle<()>,
}

impl RtcSession {
    pub async fn connect(
        url: &str,
        token: &str,
        options: EngineOptions,
        e2ee_manager: Option<E2eeManager>,
        join_track: Option<JoinTrack>,
    ) -> EngineResult<(Self, proto::JoinResponse, SessionEvents)> {
        let (emitter, session_events) = mpsc::unbounded_channel();

        let (signal_client, mut join_response, signal_events) =
            SignalClient::connect(url, token, options.signal_options.clone()).await?;
        let signal_client = Arc::new(signal_client);
        log::debug!("received JoinResponse: {:?}", join_response);
        let subscriber_primary = join_response.subscriber_primary;

        // Determine if single PC mode is active based on the path used
        let single_pc_mode = signal_client.is_single_pc_mode_active();

        let Some(participant_info) = SessionParticipantInfo::from_join(&join_response) else {
            Err(EngineError::Internal("Join response missing participant info".into()))?
        };
        if let Ok(initial_publications) = dt::remote::event_from_join(&mut join_response) {
            _ = emitter.send(SessionEvent::RemoteDataTrackInput(initial_publications.into()));
        }

        let (rtc_emitter, rtc_events) = mpsc::unbounded_channel();
        let rtc_config = make_rtc_config_join(join_response.clone(), options.rtc_config.clone());

        let (dc_emitter, dc_events) = mpsc::unbounded_channel();

        let lk_runtime = LkRuntime::instance();
        let mut publisher_pc = PeerTransport::new(
            lk_runtime.pc_factory().create_peer_connection(rtc_config.clone())?,
            proto::SignalTarget::Publisher,
            single_pc_mode,
        );

        // Applied before any media flows so the bandwidth estimator starts
        // from the caller's seed instead of the ~300 kbps libwebrtc default.
        // Best-effort: a failure here degrades to the default ramp-up.
        // The start is clamped until the first video answer; see `BitrateSeed`.
        let mut bitrate_seed = BitrateSeed::AwaitingVideo(None);
        if let Some(bitrate) = options.publisher_bitrate {
            bitrate_seed.remember(bitrate);
            if let Err(err) = publisher_pc.peer_connection().set_bitrate(bitrate) {
                log::warn!("failed to apply publisher bitrate settings: {:?}", err);
            }
        }

        // In single PC mode, subscriber_pc is None
        let mut subscriber_pc = if single_pc_mode {
            None
        } else {
            Some(PeerTransport::new(
                lk_runtime.pc_factory().create_peer_connection(rtc_config)?,
                proto::SignalTarget::Subscriber,
                false,
            ))
        };

        let mut reliable_dc = publisher_pc.peer_connection().create_data_channel(
            RELIABLE_DC_LABEL,
            // Use ordered: true for reliable delivery with ordering guarantees.
            DataChannelInit { ordered: true, ..Default::default() },
        )?;

        let lossy_options =
            DataChannelInit { ordered: false, max_retransmits: Some(0), ..Default::default() };

        let mut lossy_dc = publisher_pc
            .peer_connection()
            .create_data_channel(LOSSY_DC_LABEL, lossy_options.clone())?;

        let data_track_dc = publisher_pc
            .peer_connection()
            .create_data_channel(DATA_TRACK_DC_LABEL, lossy_options)?;
        handle_remote_dt_packets(&data_track_dc, emitter.downgrade());

        // Forward events received inside the signaling thread to our rtc channel
        rtc_events::forward_pc_events(&mut publisher_pc, rtc_emitter.clone());
        if let Some(ref mut sub_pc) = subscriber_pc {
            rtc_events::forward_pc_events(sub_pc, rtc_emitter.clone());
        }
        rtc_events::forward_dc_events(&mut lossy_dc, DataPacketKind::Lossy, rtc_emitter.clone());
        rtc_events::forward_dc_events(&mut reliable_dc, DataPacketKind::Reliable, rtc_emitter);

        let (close_tx, close_rx) = watch::channel(false);

        let dt_sender_options = DataChannelSenderOptions {
            low_buffer_threshold: INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD,
            dc: data_track_dc.clone(),
            close_rx: close_rx.clone(),
        };
        let (dt_sender, dt_packet_tx) = DataChannelSender::new(dt_sender_options);

        let inner = Arc::new(SessionInner {
            has_published: Default::default(),
            fast_publish: AtomicBool::new(join_response.fast_publish),
            signal_client,
            publisher_pc,
            subscriber_pc,
            single_pc_mode,
            mid_to_track_id: Mutex::new(HashMap::new()),
            pending_tracks: Default::default(),
            join_track: Default::default(),
            lossy_dc,
            lossy_dc_buffered_amount_low_threshold: AtomicU64::new(
                INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD,
            ),
            reliable_dc,
            reliable_dc_buffered_amount_low_threshold: AtomicU64::new(
                INITIAL_BUFFERED_AMOUNT_LOW_THRESHOLD,
            ),
            data_track_dc,
            next_packet_sequence: 1.into(),
            packet_rx_state: Mutex::new(TtlMap::new(RELIABLE_RECEIVED_STATE_TTL)),
            participant_info,
            dc_emitter,
            sub_lossy_dc: Mutex::new(None),
            sub_reliable_dc: Mutex::new(None),
            sub_data_track_dc: Mutex::new(None),
            dt_packet_tx,
            closed: Default::default(),
            emitter,
            options,
            bitrate_seed: Mutex::new(bitrate_seed),
            negotiation_debouncer: Default::default(),
            negotiation_queue: NegotiationQueue::new(),
            pending_requests: Default::default(),
            e2ee_manager,
            subscriber_primary,
        });

        // Start session tasks
        let signal_task =
            livekit_runtime::spawn(inner.clone().signal_task(signal_events, close_rx.clone()));
        let rtc_task =
            livekit_runtime::spawn(inner.clone().rtc_session_task(rtc_events, close_rx.clone()));
        let dc_task =
            livekit_runtime::spawn(inner.clone().data_channel_task(dc_events, close_rx.clone()));
        let dt_sender_task = livekit_runtime::spawn(dt_sender.run());

        let handle = Mutex::new(Some(SessionHandle {
            close_tx,
            signal_task,
            rtc_task,
            dc_task,
            dt_sender_task,
        }));

        // In single PC mode (or with fast_publish), trigger initial negotiation
        // This matches JS SDK behavior: if (!this.subscriberPrimary || joinResponse.fastPublish) { this.negotiate(); }
        if single_pc_mode || join_response.fast_publish || !subscriber_primary {
            if let Some(join_track) = join_track {
                inner.hold_join_track(join_track, &join_response, close_rx).await;
            }
            inner.publisher_negotiation_needed();
        }

        Ok((Self { inner, handle }, join_response, session_events))
    }

    pub fn has_published(&self) -> bool {
        self.inner.has_published.load(Ordering::Acquire)
    }

    /// Returns whether single peer connection mode is active
    pub fn is_single_pc_mode(&self) -> bool {
        self.inner.single_pc_mode
    }

    /// Get the track ID for a given SDP mid (used in single PC mode)
    pub fn get_track_id_for_mid(&self, mid: &str) -> Option<String> {
        self.inner.mid_to_track_id.lock().get(mid).cloned()
    }

    pub fn remove_track(&self, sender: RtpSender) -> EngineResult<()> {
        self.inner.remove_track(sender)
    }

    pub fn publisher_negotiation_needed(&self) {
        self.inner.publisher_negotiation_needed()
    }

    pub async fn add_track(&self, req: proto::AddTrackRequest) -> EngineResult<proto::TrackInfo> {
        self.inner.add_track(req).await
    }

    pub async fn take_join_track(&self, cid: &str) -> Option<(proto::TrackInfo, RtpTransceiver)> {
        self.inner.take_join_track(cid).await
    }

    pub async fn mute_track(&self, req: proto::MuteTrackRequest) -> EngineResult<()> {
        self.inner.mute_track(req).await
    }

    pub async fn create_sender(
        &self,
        track: LocalTrack,
        options: TrackPublishOptions,
        encodings: Vec<RtpEncodingParameters>,
    ) -> EngineResult<RtpTransceiver> {
        self.inner.create_sender(track, options, encodings).await
    }

    /// Close the PeerConnections and the SignalClient
    pub async fn close(&self, reason: DisconnectReason) {
        // Close the tasks
        let handle = self.handle.lock().take();
        if let Some(handle) = handle {
            let _ = handle.close_tx.send(true);
            let _ = handle.rtc_task.await;
            let _ = handle.signal_task.await;
            let _ = handle.dc_task.await;
            let _ = handle.dt_sender_task.await;
        }

        // Close the PeerConnections after the task
        // So if a sensitive operation is running, we can wait for it
        self.inner.close(reason).await;
    }

    pub async fn publish_data(
        &self,
        data: proto::DataPacket,
        kind: DataPacketKind,
        is_raw_packet: bool,
    ) -> Result<(), EngineError> {
        self.inner.publish_data(data, kind, is_raw_packet).await
    }

    pub async fn restart(&self) -> EngineResult<proto::ReconnectResponse> {
        self.inner.restart().await
    }

    pub async fn restart_publisher(&self) -> EngineResult<()> {
        self.inner.restart_publisher().await
    }

    pub async fn wait_pc_connection(&self) -> EngineResult<()> {
        self.inner.wait_pc_connection().await
    }

    /// Ensure the publisher peer connection is connected and the data channel is open.
    /// This triggers negotiation if needed and waits for the connection to be established.
    pub async fn ensure_publisher_connected(&self) -> EngineResult<()> {
        self.inner.ensure_publisher_connected(DataPacketKind::Reliable).await
    }

    pub async fn simulate_scenario(&self, scenario: SimulateScenario) -> EngineResult<()> {
        self.inner.simulate_scenario(scenario).await
    }

    pub async fn get_stats(&self) -> EngineResult<SessionStats> {
        let publisher_stats = self.inner.publisher_pc.peer_connection().get_stats().await?;

        let subscriber_stats = if let Some(ref sub_pc) = self.inner.subscriber_pc {
            sub_pc.peer_connection().get_stats().await?
        } else {
            // In single PC mode, there's no separate subscriber stats
            Vec::new()
        };

        Ok(SessionStats { publisher_stats, subscriber_stats })
    }

    pub fn publisher(&self) -> &PeerTransport {
        &self.inner.publisher_pc
    }

    pub fn set_publisher_bitrate(&self, settings: BitrateSettings) -> EngineResult<()> {
        self.inner.publisher_pc.peer_connection().set_bitrate(settings)?;
        self.inner.bitrate_seed.lock().remember(settings);
        Ok(())
    }

    pub fn subscriber(&self) -> Option<&PeerTransport> {
        self.inner.subscriber_pc.as_ref()
    }

    pub fn signal_client(&self) -> &Arc<SignalClient> {
        &self.inner.signal_client
    }

    pub fn data_channel(&self, target: SignalTarget, kind: DataPacketKind) -> Option<DataChannel> {
        self.inner.data_channel(target, kind)
    }

    /// Handles an event from the local data track manager.
    pub(super) async fn handle_local_data_track_output(&self, event: dt::local::OutputEvent) {
        use dt::local::OutputEvent;
        match event {
            OutputEvent::SfuPublishRequest(event) => {
                if let Err(err) = self.inner.ensure_data_track_publisher_connected().await {
                    log::error!("Failed to open data track publish transport: {}", err);
                }
                self.signal_client()
                    .send(proto::signal_request::Message::PublishDataTrackRequest(event.into()))
                    .await
            }
            OutputEvent::SfuUnpublishRequest(event) => {
                self.signal_client()
                    .send(proto::signal_request::Message::UnpublishDataTrackRequest(event.into()))
                    .await
            }
            OutputEvent::PacketsAvailable(packets) => self.try_send_data_track_packets(packets),
        }
    }

    /// Handles an event from the remote data track manager.
    pub(super) async fn handle_remote_data_track_output(&self, event: dt::remote::OutputEvent) {
        use dt::remote::OutputEvent;
        match event.into() {
            OutputEvent::SfuUpdateSubscription(event) => {
                self.signal_client()
                    .send(proto::signal_request::Message::UpdateDataSubscription(event.into()))
                    .await
            }
            _ => {}
        }
    }

    /// Try to send data track packets over the transport.
    ///
    /// Packets will be sent until the first error, at which point the rest of
    /// the batch will be dropped.
    ///
    fn try_send_data_track_packets(&self, packets: Vec<Bytes>) {
        for packet in packets {
            if self.inner.dt_packet_tx.try_send(packet).is_err() {
                log::error!("Failed to enqueue data track packet");
                break;
            }
        }
    }

    pub fn e2ee_manager(&self) -> Option<E2eeManager> {
        self.inner.e2ee_manager.clone()
    }

    pub fn data_channel_buffered_amount_low_threshold(&self, kind: DataPacketKind) -> u64 {
        match kind {
            DataPacketKind::Lossy => {
                self.inner.lossy_dc_buffered_amount_low_threshold.load(Ordering::Relaxed)
            }
            DataPacketKind::Reliable => {
                self.inner.reliable_dc_buffered_amount_low_threshold.load(Ordering::Relaxed)
            }
        }
    }

    pub fn set_data_channel_buffered_amount_low_threshold(
        &self,
        threshold: u64,
        kind: DataPacketKind,
    ) {
        match kind {
            DataPacketKind::Lossy => self
                .inner
                .lossy_dc_buffered_amount_low_threshold
                .store(threshold, Ordering::Relaxed),
            DataPacketKind::Reliable => self
                .inner
                .reliable_dc_buffered_amount_low_threshold
                .store(threshold, Ordering::Relaxed),
        }
        let _ = self
            .inner
            .emitter
            .send(SessionEvent::DataChannelBufferedAmountLowThresholdChanged { kind, threshold });
    }

    pub fn data_channel_receive_states(&self) -> Vec<proto::DataChannelReceiveState> {
        self.inner.data_channel_receive_states()
    }

    pub(crate) async fn update_metadata(
        &self,
        mut update: proto::UpdateParticipantMetadata,
    ) -> EngineResult<proto::RequestResponse> {
        let client = &self.inner.signal_client;
        let request_id = client.next_request_id();
        update.request_id = request_id;
        let send = client.send(proto::signal_request::Message::UpdateMetadata(update));
        self.inner
            .pending_requests
            .request(request_id, send)
            .await
            .map_err(|reason| EngineError::Internal(reason.into()))
    }
}

impl SessionInner {
    async fn rtc_session_task(
        self: Arc<Self>,
        mut rtc_events: RtcEvents,
        mut close_rx: watch::Receiver<bool>,
    ) {
        loop {
            tokio::select! {
                Some(event) = rtc_events.recv() => {
                    let debug = format!("{:?}", event);
                    let inner = self.clone();
                    let (tx, rx) = oneshot::channel();
                    let task = livekit_runtime::spawn(async move {
                        if let Err(err) = inner.on_rtc_event(event).await {
                            log::error!("failed to handle rtc event: {:?}", err);
                        }
                        let _ = tx.send(());
                    });

                    // Monitor sync/async blockings
                    tokio::select! {
                        _ = rx => {},
                        _ = livekit_runtime::sleep(Duration::from_secs(10)) => {
                            log::error!("rtc_event is taking too much time: {}", debug);
                        }
                    }

                    task.await;
                },
                _ = close_rx.changed() => {
                    break;
                }
            }
        }

        log::debug!("rtc_session_task closed");
    }

    async fn signal_task(
        self: Arc<Self>,
        mut signal_events: SignalEvents,
        mut close_rx: watch::Receiver<bool>,
    ) {
        loop {
            tokio::select! {
                Some(signal) = signal_events.recv() => {
                    match signal {
                        SignalEvent::Message(signal) => {
                            let debug = format!("{:?}", signal);
                            let inner = self.clone();
                            let (tx, rx) = oneshot::channel();
                            let task = livekit_runtime::spawn(async move {
                                if let Err(err) = inner.on_signal_event(*signal).await {
                                    log::error!("failed to handle signal: {:?}", err);
                                }
                                let _ = tx.send(());
                            });

                            // Monitor sync/async blockings
                            tokio::select! {
                                _ = rx => {},
                                _ = livekit_runtime::sleep(Duration::from_secs(10)) => {
                                    log::error!("signal_event taking too much time: {}", debug);
                                }
                            }

                            task.await;
                        }
                        SignalEvent::Close(reason) => {
                            if !self.closed.load(Ordering::Acquire) {
                                // SignalClient has been closed unexpectedly
                                self.on_session_disconnected(
                                    format!("signal client closed: {:?}", reason).as_str(),
                                    DisconnectReason::UnknownReason,
                                    proto::leave_request::Action::Resume,
                                    false,
                                );
                            }
                        }
                    }
                },
                _ = close_rx.changed() => {
                    break;
                }
            }
        }

        log::debug!("closing signal_task");
    }

    async fn data_channel_task(
        self: Arc<Self>,
        mut dc_events: mpsc::UnboundedReceiver<DataChannelEvent>,
        mut close_rx: watch::Receiver<bool>,
    ) {
        let mut lossy_buffered_amount = 0;
        let mut reliable_buffered_amount = 0;
        let mut lossy_queue = VecDeque::new();
        let mut reliable_queue = VecDeque::new();
        let mut retry_queue = TxQueue::new();

        loop {
            tokio::select! {
                event = dc_events.recv() => {
                    let Some(event) = event else {
                        // tx closed
                        break;
                    };

                    match event.detail {
                        DataChannelEventDetail::PublishPacket(mut request) => {
                            if event.kind == DataPacketKind::Reliable {
                                request.packet.sequence = self.next_packet_sequence.fetch_add(1, Ordering::Relaxed);
                            }
                            let ev = DataChannelEvent {
                                kind: event.kind,
                                detail: DataChannelEventDetail::PublishData(PublishDataRequest {
                                    encoded_packet: request.packet.into(),
                                    completion_tx: request.completion_tx.into(),
                                })
                            };
                            if let Err(err) = self.dc_emitter.send(ev) {
                                log::error!("Failed to enqueue send data request: {}", err)
                            }
                        }
                        DataChannelEventDetail::PublishData(request) => {
                            match event.kind {
                                DataPacketKind::Lossy => {
                                    lossy_queue.push_back(request);
                                    let threshold = self.lossy_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    self._send_until_threshold(DataPacketKind::Lossy, threshold, &mut lossy_buffered_amount, &mut lossy_queue, &mut retry_queue);
                                }
                                DataPacketKind::Reliable => {
                                    reliable_queue.push_back(request);
                                    let threshold = self.reliable_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    self._send_until_threshold(DataPacketKind::Reliable, threshold, &mut reliable_buffered_amount, &mut reliable_queue, &mut retry_queue);
                                }
                            }
                        }
                        DataChannelEventDetail::BufferedAmountChange(sent) => {
                            match event.kind {
                                DataPacketKind::Lossy => {
                                    if lossy_buffered_amount < sent {
                                        // I believe never reach here but adding logs just in case
                                        log::error!("unexpected buffer size detected: lossy_buffered_amount={}, sent={}", lossy_buffered_amount, sent);
                                        lossy_buffered_amount = 0;
                                    } else {
                                        lossy_buffered_amount -= sent;
                                    }
                                    let threshold = self.lossy_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    self._send_until_threshold(DataPacketKind::Lossy, threshold, &mut lossy_buffered_amount, &mut lossy_queue, &mut retry_queue);
                                }
                                DataPacketKind::Reliable => {
                                    if reliable_buffered_amount < sent {
                                        log::error!("unexpected buffer size detected: reliable_buffered_amount={}, sent={}", reliable_buffered_amount, sent);
                                        reliable_buffered_amount = 0;
                                    } else {
                                        reliable_buffered_amount -= sent;
                                    }
                                    let threshold = self.reliable_dc_buffered_amount_low_threshold.load(Ordering::Relaxed);
                                    self._send_until_threshold(DataPacketKind::Reliable, threshold, &mut reliable_buffered_amount, &mut reliable_queue, &mut retry_queue);
                                    retry_queue.trim(sent as usize);
                                }
                            }
                        }
                        DataChannelEventDetail::RetryFrom(last_sequence) => {
                            assert!(event.kind == DataPacketKind::Reliable);
                            self._enqueue_for_retry_from(last_sequence, &mut retry_queue);
                        }
                    }
                },

                _ = close_rx.changed() => {
                    break;
                },
            }
        }

        log::debug!("closing data_channel_task");
    }

    fn _send_until_threshold(
        self: &Arc<Self>,
        kind: DataPacketKind,
        threshold: u64,
        buffered_amount: &mut u64,
        request_queue: &mut VecDeque<PublishDataRequest>,
        retry_queue: &mut TxQueue<EncodedPacket>,
    ) {
        while *buffered_amount <= threshold {
            let Some(request) = request_queue.pop_front() else {
                break;
            };

            *buffered_amount += request.encoded_packet.data.len() as u64;
            let result = self
                .data_channel(SignalTarget::Publisher, kind)
                .unwrap()
                .send(&request.encoded_packet.data, true)
                .map_err(|err| {
                    EngineError::Internal(format!("failed to send data packet: {:?}", err).into())
                });

            if let Some(completion_tx) = request.completion_tx {
                _ = completion_tx.send(result);
            }
            if kind == DataPacketKind::Reliable {
                retry_queue.enqueue(request.encoded_packet);
            }
        }
    }

    fn _enqueue_for_retry_from(
        self: &Arc<Self>,
        last_sequence: u32,
        retry_queue: &mut TxQueue<EncodedPacket>,
    ) {
        if let Some(first) = retry_queue.peek() {
            if first.sequence > last_sequence + 1 {
                log::warn!(
                    "Wrong packet sequence while retrying: {} > {}, {} packets missing",
                    first.sequence,
                    last_sequence + 1,
                    first.sequence - last_sequence - 1
                );
            }
        }

        while let Some(encoded_packet) = retry_queue.dequeue() {
            if encoded_packet.sequence <= last_sequence {
                continue;
            };
            let ev = DataChannelEvent {
                kind: DataPacketKind::Reliable,
                detail: DataChannelEventDetail::PublishData(PublishDataRequest {
                    encoded_packet,
                    completion_tx: None,
                }),
            };
            if let Err(err) = self.dc_emitter.send(ev) {
                log::error!("Failed to enqueue data for retry: {}", err);
            }
        }
    }

    /// Updates the packet receive state (TTL map) for reliable packets.
    fn update_packet_rx_state(&self, packet: &proto::DataPacket) {
        if packet.sequence <= 0 || packet.participant_sid.is_empty() {
            return;
        };
        let mut rx_state = self.packet_rx_state.lock();
        if rx_state
            .get(&packet.participant_sid)
            .is_some_and(|&last_sequence| packet.sequence <= last_sequence)
        {
            log::warn!("Ignoring duplicate/out-of-order reliable data message");
            return;
        }
        rx_state.set(&packet.participant_sid, Some(packet.sequence));
    }

    async fn on_signal_event(
        self: &Arc<Self>,
        event: proto::signal_response::Message,
    ) -> EngineResult<()> {
        match event {
            proto::signal_response::Message::Answer(answer) => {
                log::debug!("received publisher answer: {:?}", answer);

                // Store mid_to_track_id mapping in single PC mode
                if self.single_pc_mode && !answer.mid_to_track_id.is_empty() {
                    let mut mapping = self.mid_to_track_id.lock();
                    for (mid, track_id) in &answer.mid_to_track_id {
                        mapping.insert(mid.clone(), track_id.clone());
                    }
                }

                let answer_sdp = answer.sdp;
                let answer =
                    SessionDescription::parse(&answer_sdp, answer.r#type.parse().unwrap()).unwrap(); // Unwrap is ok, the server shouldn't give us an invalid sdp
                self.publisher_pc.set_remote_description(answer).await?;
                let seed = self.bitrate_seed.lock().on_answer(&answer_sdp);
                if let Some(seed) = seed {
                    match self.publisher_pc.peer_connection().set_bitrate(seed) {
                        Ok(()) => log::info!("publisher start bitrate restored: {:?}", seed),
                        Err(err) => log::warn!("failed to restore publisher bitrate: {:?}", err),
                    }
                }
                if self.options.screen_demand_control {
                    let _ = self.emitter.send(SessionEvent::PublisherNegotiated);
                }

                if self.fast_publish.load(Ordering::Acquire) {
                    if self.negotiation_queue.waiting_for_answer.swap(false, Ordering::AcqRel) {
                        log::debug!("answer received, notifying negotiation loop");
                        self.negotiation_queue.waker.notify_one();
                    }
                }
            }
            proto::signal_response::Message::Offer(offer) => {
                // In single PC mode, client always offers and server always answers,
                // so we should never receive an offer from the server.
                if self.single_pc_mode {
                    log::warn!("received unexpected offer in single PC mode, ignoring");
                    return Ok(());
                }

                // Dual PC mode: handle offer on subscriber PC
                log::debug!("received subscriber offer: {:?}", offer);
                let offer_sdp =
                    SessionDescription::parse(&offer.sdp, offer.r#type.parse().unwrap()).unwrap();

                let answer = self
                    .subscriber_pc
                    .as_ref()
                    .unwrap()
                    .create_anwser(offer_sdp, AnswerOptions::default())
                    .await?;

                self.signal_client
                    .send(proto::signal_request::Message::Answer(proto::SessionDescription {
                        r#type: "answer".to_string(),
                        sdp: answer.to_string(),
                        id: 0,
                        mid_to_track_id: Default::default(),
                    }))
                    .await;
            }
            proto::signal_response::Message::Trickle(trickle) => {
                let target = trickle.target();
                let ice_candidate = {
                    let json =
                        serde_json::from_str::<IceCandidateJson>(&trickle.candidate_init).unwrap();
                    IceCandidate::parse(&json.sdp_mid, json.sdp_m_line_index, &json.candidate)
                        .unwrap()
                };

                log::debug!("remote ice_candidate {:?} {:?}", ice_candidate, target);

                if target == proto::SignalTarget::Publisher {
                    self.publisher_pc.add_ice_candidate(ice_candidate).await?;
                } else if self.single_pc_mode {
                    // In single PC mode, all ICE candidates go to publisher
                    self.publisher_pc.add_ice_candidate(ice_candidate).await?;
                } else {
                    self.subscriber_pc.as_ref().unwrap().add_ice_candidate(ice_candidate).await?;
                }
            }
            proto::signal_response::Message::Leave(leave) => {
                log::debug!("received leave request: {:?}", leave);
                self.on_session_disconnected(
                    "server request to leave",
                    leave.reason(),
                    leave.action(),
                    true,
                );
            }
            proto::signal_response::Message::Update(mut update) => {
                let local_participant_identity = self.participant_info.identity.as_str().into();
                if let Ok(event) = dt::remote::event_from_participant_update(
                    &mut update,
                    local_participant_identity,
                ) {
                    _ = self.emitter.send(SessionEvent::RemoteDataTrackInput(event.into()));
                }
                let _ = self
                    .emitter
                    .send(SessionEvent::ParticipantUpdate { updates: update.participants });
            }
            proto::signal_response::Message::SpeakersChanged(speaker) => {
                let _ =
                    self.emitter.send(SessionEvent::SpeakersChanged { speakers: speaker.speakers });
            }
            proto::signal_response::Message::ConnectionQuality(quality) => {
                let _ =
                    self.emitter.send(SessionEvent::ConnectionQuality { updates: quality.updates });
            }
            proto::signal_response::Message::TrackPublished(publish_res) => {
                if let Some(tx) = self.pending_tracks.remove(&publish_res.cid) {
                    let _ = tx.send(publish_res.track.unwrap());
                }
            }
            proto::signal_response::Message::RoomUpdate(room_update) => {
                let _ =
                    self.emitter.send(SessionEvent::RoomUpdate { room: room_update.room.unwrap() });
            }
            proto::signal_response::Message::RoomMoved(room_moved) => {
                let _ = self.emitter.send(SessionEvent::RoomMoved { moved: room_moved });
            }
            proto::signal_response::Message::TrackSubscribed(track_subscribed) => {
                let _ = self.emitter.send(SessionEvent::LocalTrackSubscribed {
                    track_sid: track_subscribed.track_sid,
                });
            }
            proto::signal_response::Message::SubscribedQualityUpdate(update)
                if self.options.screen_demand_control =>
            {
                let _ = self.emitter.send(SessionEvent::SubscribedQualityUpdate(update));
            }
            proto::signal_response::Message::RequestResponse(request_response) => {
                if let Some(event) =
                    dt::local::publish_result_from_request_response(&request_response)
                {
                    _ = self.emitter.send(SessionEvent::LocalDataTrackInput(event.into()));
                    return Ok(());
                }
                if let Some(tx) = self.pending_requests.remove(&request_response.request_id) {
                    let _ = tx.send(request_response);
                }
            }
            proto::signal_response::Message::PublishDataTrackResponse(publish_res) => {
                let event: dt::local::SfuPublishResponse = publish_res.try_into()?;
                _ = self.emitter.send(SessionEvent::LocalDataTrackInput(event.into()));
            }
            proto::signal_response::Message::UnpublishDataTrackResponse(unpublish_res) => {
                let event: dt::local::SfuUnpublishResponse = unpublish_res.try_into()?;
                _ = self.emitter.send(SessionEvent::LocalDataTrackInput(event.into()));
            }
            proto::signal_response::Message::DataTrackSubscriberHandles(subscriber_handles) => {
                let event: dt::remote::SfuSubscriberHandles = subscriber_handles.try_into()?;
                _ = self.emitter.send(SessionEvent::RemoteDataTrackInput(event.into()));
            }
            proto::signal_response::Message::RefreshToken(ref token) => {
                let url = self.signal_client.url();
                let _ = self.emitter.send(SessionEvent::RefreshToken { url, token: token.clone() });
            }
            proto::signal_response::Message::Mute(req) => {
                let _ =
                    self.emitter.send(SessionEvent::TrackMuted { sid: req.sid, muted: req.muted });
            }
            proto::signal_response::Message::MediaSectionsRequirement(req) => {
                if self.single_pc_mode {
                    self.handle_media_sections_requirement(req)?;
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// Handle MediaSectionsRequirement by adding recvonly transceivers to publisher PC.
    /// This matches the JS SDK behavior: add transceivers and trigger negotiation.
    fn handle_media_sections_requirement(
        self: &Arc<Self>,
        req: proto::MediaSectionsRequirement,
    ) -> EngineResult<()> {
        log::debug!(
            "MediaSectionsRequirement: adding {} audio and {} video recvonly transceivers",
            req.num_audios,
            req.num_videos
        );

        let recvonly_init = RtpTransceiverInit {
            direction: RtpTransceiverDirection::RecvOnly,
            stream_ids: Vec::new(),
            send_encodings: Vec::new(),
        };

        // Add audio transceivers
        for _ in 0..req.num_audios {
            self.publisher_pc
                .peer_connection()
                .add_transceiver_for_media(MediaType::Audio, recvonly_init.clone())?;
        }

        // Add video transceivers
        for _ in 0..req.num_videos {
            self.publisher_pc
                .peer_connection()
                .add_transceiver_for_media(MediaType::Video, recvonly_init.clone())?;
        }

        // Trigger renegotiation
        self.publisher_negotiation_needed();

        Ok(())
    }

    async fn on_rtc_event(&self, event: RtcEvent) -> EngineResult<()> {
        match event {
            RtcEvent::IceCandidate { ice_candidate, target } => {
                log::debug!("local ice_candidate {:?} {:?}", ice_candidate, target);
                self.signal_client
                    .send(proto::signal_request::Message::Trickle(proto::TrickleRequest {
                        candidate_init: serde_json::to_string(&IceCandidateJson {
                            sdp_mid: ice_candidate.sdp_mid(),
                            sdp_m_line_index: ice_candidate.sdp_mline_index(),
                            candidate: ice_candidate.candidate(),
                        })
                        .unwrap(),
                        target: target as i32,
                        ..Default::default()
                    }))
                    .await;
            }
            RtcEvent::ConnectionChange { state, target } => {
                log::debug!("connection change, {:?} {:?}", state, target);

                if state == PeerConnectionState::Failed {
                    log::error!("{:?} pc state failed", target);
                    self.on_session_disconnected(
                        "pc_state failed",
                        DisconnectReason::UnknownReason,
                        proto::leave_request::Action::Resume,
                        false,
                    );
                }
            }
            RtcEvent::DataChannel { data_channel, target } => {
                // In single PC mode, subscriber data channels come from publisher target
                let is_subscriber_dc = if self.single_pc_mode {
                    target == SignalTarget::Publisher
                } else {
                    target == SignalTarget::Subscriber
                };
                if !is_subscriber_dc {
                    return Ok(());
                }
                let dc_ref = match data_channel.label().as_str() {
                    LOSSY_DC_LABEL => &self.sub_lossy_dc,
                    RELIABLE_DC_LABEL => &self.sub_reliable_dc,
                    DATA_TRACK_DC_LABEL => {
                        handle_remote_dt_packets(&data_channel, self.emitter.downgrade());
                        &self.sub_data_track_dc
                    }
                    _ => return Ok(()),
                };
                dc_ref.lock().replace(data_channel);
            }
            RtcEvent::Offer { offer, target: _ } => {
                // Send the publisher offer to the server
                log::debug!("sending publisher offer: {:?}", offer);
                self.signal_client
                    .send(proto::signal_request::Message::Offer(proto::SessionDescription {
                        r#type: "offer".to_string(),
                        sdp: offer.to_string(),
                        id: 0,
                        mid_to_track_id: Default::default(),
                    }))
                    .await;
            }
            RtcEvent::Track { mut streams, track, transceiver, target: _ } => {
                if !streams.is_empty() {
                    let _ = self.emitter.send(SessionEvent::MediaTrack {
                        stream: streams.remove(0),
                        track,
                        transceiver,
                    });
                }
            }
            RtcEvent::Data { data, binary, kind } => {
                if !binary {
                    Err(EngineError::Internal("text messages aren't supported".into()))?;
                }
                let mut packet = proto::DataPacket::decode(&*data).map_err(|err| {
                    EngineError::Internal(format!("failed to decode data packet: {}", err).into())
                })?;
                if kind == DataPacketKind::Reliable {
                    self.update_packet_rx_state(&packet);
                }
                if let Some(detail) = packet.value.take() {
                    let participant_sid: Option<ParticipantSid> =
                        packet.participant_sid.try_into().ok();
                    let participant_identity: Option<ParticipantIdentity> =
                        packet.participant_identity.try_into().ok();
                    self.emit_incoming_packet(
                        kind,
                        participant_sid,
                        participant_identity,
                        detail,
                        proto::encryption::Type::None,
                    );
                }
            }
            RtcEvent::DataChannelBufferedAmountChange { sent, amount: _, kind } => {
                let ev = DataChannelEvent {
                    kind,
                    detail: DataChannelEventDetail::BufferedAmountChange(sent),
                };
                if let Err(err) = self.dc_emitter.send(ev) {
                    log::error!("failed to send dc_event buffer_amount_change: {:?}", err);
                }
            }
        }

        Ok(())
    }

    fn emit_incoming_packet(
        &self,
        kind: DataPacketKind,
        participant_sid: Option<ParticipantSid>,
        participant_identity: Option<ParticipantIdentity>,
        value: proto::data_packet::Value,
        encryption_type: proto::encryption::Type,
    ) {
        let send_result = match value {
            proto::data_packet::Value::User(user) => {
                // Participant SID and identity used to be defined on user packet, but
                // they have been moved to the packet root. For backwards compatibility,
                // we take the user packet's values if the top-level fields are not set.
                let participant_sid =
                    participant_sid.or_else(|| user.participant_sid.try_into().ok());
                let participant_identity =
                    participant_identity.or_else(|| user.participant_identity.try_into().ok());
                self.emitter.send(SessionEvent::Data {
                    kind,
                    participant_sid,
                    participant_identity,
                    payload: user.payload,
                    topic: user.topic,
                    encryption_type,
                })
            }
            proto::data_packet::Value::SipDtmf(dtmf) => self.emitter.send(SessionEvent::SipDTMF {
                participant_identity,
                digit: (!dtmf.digit.is_empty()).then_some(dtmf.digit),
                code: dtmf.code,
            }),
            proto::data_packet::Value::Transcription(transcription) => {
                let segments = transcription
                    .segments
                    .into_iter()
                    .map(|s| TranscriptionSegment {
                        id: s.id,
                        start_time: s.start_time,
                        end_time: s.end_time,
                        text: s.text,
                        language: s.language,
                        r#final: s.r#final,
                    })
                    .collect();
                let participant_identity = transcription.transcribed_participant_identity.into();

                self.emitter.send(SessionEvent::Transcription {
                    participant_identity,
                    track_sid: transcription.track_id,
                    segments,
                })
            }
            proto::data_packet::Value::RpcRequest(rpc_request) => {
                let caller_identity = participant_identity;
                self.emitter.send(SessionEvent::RpcRequest {
                    caller_identity,
                    request_id: rpc_request.id.clone(),
                    method: rpc_request.method,
                    payload: rpc_request.payload,
                    response_timeout: Duration::from_millis(rpc_request.response_timeout_ms as u64),
                    version: rpc_request.version,
                })
            }
            proto::data_packet::Value::RpcResponse(rpc_response) => {
                let (payload, error) = match rpc_response.value {
                    None => (None, None),
                    Some(proto::rpc_response::Value::Payload(payload)) => (Some(payload), None),
                    Some(proto::rpc_response::Value::Error(err)) => (None, Some(err)),
                    Some(proto::rpc_response::Value::CompressedPayload(_)) => (None, None),
                };
                self.emitter.send(SessionEvent::RpcResponse {
                    request_id: rpc_response.request_id,
                    payload,
                    error,
                })
            }
            proto::data_packet::Value::RpcAck(rpc_ack) => {
                self.emitter.send(SessionEvent::RpcAck { request_id: rpc_ack.request_id })
            }
            proto::data_packet::Value::ChatMessage(message) => {
                self.emitter.send(SessionEvent::ChatMessage {
                    participant_identity: participant_identity
                        .unwrap_or(ParticipantIdentity("".into())),
                    message: ChatMessage::from(message),
                })
            }
            proto::data_packet::Value::StreamHeader(header) => {
                let participant_identity =
                    participant_identity.map_or("".into(), |identity| identity.0);
                self.emitter.send(SessionEvent::DataStreamHeader {
                    header,
                    participant_identity,
                    encryption_type,
                })
            }
            proto::data_packet::Value::StreamChunk(chunk) => {
                let participant_identity =
                    participant_identity.map_or("".into(), |identity| identity.0);
                self.emitter.send(SessionEvent::DataStreamChunk {
                    chunk,
                    participant_identity,
                    encryption_type,
                })
            }
            proto::data_packet::Value::StreamTrailer(trailer) => {
                let participant_identity =
                    participant_identity.map_or("".into(), |identity| identity.0);
                self.emitter.send(SessionEvent::DataStreamTrailer { trailer, participant_identity })
            }
            proto::data_packet::Value::EncryptedPacket(encrypted_packet) => {
                // Handle encrypted data packets
                if let Some(e2ee_manager) = &self.e2ee_manager {
                    let encryption_type = encrypted_packet.encryption_type();
                    let participant_identity_str =
                        participant_identity.as_ref().map(|p| p.0.as_str()).unwrap_or("");

                    match e2ee_manager.decrypt_data(
                        encrypted_packet.encrypted_value,
                        encrypted_packet.iv,
                        encrypted_packet.key_index,
                        participant_identity_str,
                    ) {
                        Some(decrypted_payload) => {
                            // Parse the decrypted payload as EncryptedPacketPayload
                            match proto::EncryptedPacketPayload::decode(&*decrypted_payload) {
                                Ok(encrypted_payload) => {
                                    if let Some(decrypted_value) = encrypted_payload.value {
                                        // Recursively call emit_incoming_packet with the decrypted value
                                        self.emit_incoming_packet(
                                            kind,
                                            participant_sid,
                                            participant_identity,
                                            convert_encrypted_to_data_packet_value(decrypted_value),
                                            encryption_type,
                                        );
                                        Ok(())
                                    } else {
                                        log::warn!("Failed to decrypt encrypted payload");
                                        Ok(())
                                    }
                                }
                                Err(e) => {
                                    log::warn!("Failed to decode decrypted payload: {}", e);
                                    Ok(())
                                }
                            }
                        }
                        None => {
                            log::warn!(
                                "Failed to decrypt data packet from {}",
                                participant_identity_str
                            );
                            Ok(())
                        }
                    }
                } else {
                    log::warn!("Received encrypted data packet but E2EE is not enabled");
                    Ok(()) // Don't emit the event if E2EE is not available
                }
            }
            _ => Ok(()),
        };
        if let Err(err) = send_result {
            log::error!("failed to emit incoming data packet: {:?}", err);
        }
    }

    async fn add_track(&self, req: proto::AddTrackRequest) -> EngineResult<proto::TrackInfo> {
        self.add_track_then(req, || {}).await
    }

    /// `add_track`, calling `sent` once the request is on its way to the server.
    async fn add_track_then(
        &self,
        req: proto::AddTrackRequest,
        sent: impl FnOnce(),
    ) -> EngineResult<proto::TrackInfo> {
        let cid = req.cid.clone();
        let send = async {
            self.signal_client.send(proto::signal_request::Message::AddTrack(req)).await;
            sent();
        };
        match livekit_runtime::timeout(
            TRACK_PUBLISH_TIMEOUT,
            self.pending_tracks.request(cid, send),
        )
        .await
        {
            Ok(Ok(info)) => Ok(info),
            Ok(Err(reason)) => Err(EngineError::Internal(reason.into())),
            Err(_) => Err(EngineError::Internal(
                "track publication timed out, no response received from the server".into(),
            )),
        }
    }

    /// Register a track and add it to the publisher, so the join's first offer
    /// carries it. The server reads one participant's messages in order: the
    /// registration has to be sent before the offer, not answered before it.
    async fn hold_join_track(
        self: &Arc<Self>,
        join: JoinTrack,
        join_response: &proto::JoinResponse,
        mut close_rx: watch::Receiver<bool>,
    ) {
        let (track, options) = (join.track(), join.options());
        let (request, encoding) = audio_track_request(&track, &options, EncryptionType::None);
        if !may_join_with(&request, join_response) {
            return;
        }
        let cid = request.cid.clone();
        let transceiver =
            match self.create_sender(LocalTrack::Audio(track), options, vec![encoding]).await {
                Ok(transceiver) => transceiver,
                Err(err) => {
                    log::warn!("the join goes out without its track: {:?}", err);
                    return;
                }
            };

        let (reply_tx, reply) = watch::channel(JoinReply::Waiting);
        *self.join_track.lock() = Some(HeldTrack { cid, transceiver, reply });
        let (sent_tx, sent_rx) = oneshot::channel();
        let session = self.clone();
        livekit_runtime::spawn(async move {
            let added = session.add_track_then(request, || {
                let _ = sent_tx.send(());
            });
            let reply = tokio::select! {
                added = added => match added {
                    Ok(info) => JoinReply::Published(info),
                    Err(err) => {
                        log::warn!("the join's track was not registered: {:?}", err);
                        JoinReply::Failed
                    }
                },
                _ = close_rx.changed() => JoinReply::Failed,
            };
            let _ = reply_tx.send(reply);
        });
        let _ = sent_rx.await;
    }

    /// The registration and sender the join made for this track, once the server
    /// has answered. None means publish it the ordinary way.
    async fn take_join_track(&self, cid: &str) -> Option<(proto::TrackInfo, RtpTransceiver)> {
        let mut reply =
            self.join_track.lock().as_ref().filter(|held| held.cid == cid)?.reply.clone();
        // A caller that gives up here leaves the place held for its next try.
        let reply = match reply.wait_for(|reply| !matches!(reply, JoinReply::Waiting)).await {
            Ok(reply) => reply.clone(),
            Err(_) => JoinReply::Failed,
        };
        let held = self.join_track.lock().take_if(|held| held.cid == cid)?;
        if let JoinReply::Published(info) = reply {
            return Some((info, held.transceiver));
        }
        if let Err(err) =
            self.publisher_pc.peer_connection().remove_track(held.transceiver.sender())
        {
            log::warn!("failed to remove the join's unused sender: {:?}", err);
        }
        None
    }

    fn remove_track(&self, sender: RtpSender) -> EngineResult<()> {
        if let Some(track) = sender.track() {
            self.pending_tracks.remove(&track.id());
        }

        self.publisher_pc.peer_connection().remove_track(sender)?;

        Ok(())
    }

    async fn mute_track(&self, req: proto::MuteTrackRequest) -> EngineResult<()> {
        self.signal_client.send(proto::signal_request::Message::Mute(req)).await;

        Ok(())
    }

    async fn create_sender(
        &self,
        track: LocalTrack,
        options: TrackPublishOptions,
        encodings: Vec<RtpEncodingParameters>,
    ) -> EngineResult<RtpTransceiver> {
        // If video track, derive "ultimate" bitrate from encodings and stash it for offer munging.
        // Must be done before encodings is moved into RtpTransceiverInit.
        if track.kind() == TrackKind::Video {
            let ultimate_bps: Option<u64> = {
                let sum: u64 = encodings.iter().filter_map(|e| e.max_bitrate).sum();
                (sum > 0).then_some(sum)
            };
            self.publisher_pc.set_max_send_bitrate_bps(ultimate_bps).await;
        }

        let init = RtpTransceiverInit {
            direction: RtpTransceiverDirection::SendOnly,
            stream_ids: Default::default(),
            send_encodings: encodings,
        };

        let transceiver =
            self.publisher_pc.peer_connection().add_transceiver(track.rtc_track(), init)?;

        if track.kind() == TrackKind::Video {
            let capabilities = LkRuntime::instance().pc_factory().get_rtp_sender_capabilities(
                match track.kind() {
                    TrackKind::Video => MediaType::Video,
                    TrackKind::Audio => MediaType::Audio,
                },
            );

            #[cfg(not(target_arch = "wasm32"))]
            let try_high = options.source == crate::room::track::TrackSource::Screenshare
                && libwebrtc::native::screen_experiment_flags() & 8 != 0
                && matches!(&track, LocalTrack::Video(video) if {
                    let size = video.rtc_source().video_resolution();
                    let fps = options.video_encoding.as_ref().map_or(0.0, |e| e.max_framerate);
                    let fits = high_fits_receiver(size.width, size.height, fps);
                    log::info!("screen H264 High eligible={fits} width={} height={} fps={fps} limit=5.0",
                        size.width, size.height);
                    fits
                });
            #[cfg(target_arch = "wasm32")]
            let try_high = false;
            let mut high = Vec::new();
            let mut matched = Vec::new();
            let mut partial_matched = Vec::new();
            let mut unmatched = Vec::new();

            for codec in capabilities.codecs {
                let mime_type = codec.mime_type.to_lowercase();
                if mime_type == format!("video/{}", options.video_codec.as_str()) {
                    if let Some(sdp_fmtp_line) = codec.sdp_fmtp_line.as_ref() {
                        // Only opt-in screen senders should negotiate the new
                        // hardware profile. Keep Baseline in the offer.
                        if cfg!(any(target_os = "windows", target_os = "linux"))
                            && (sdp_fmtp_line.contains("profile-level-id=6400")
                                || sdp_fmtp_line.contains("profile-level-id=640c"))
                            && sdp_fmtp_line.contains("packetization-mode=1")
                        {
                            if try_high {
                                high.push(codec);
                                continue;
                            }
                            continue;
                        }
                        // Prefer Constrained Baseline (42e0xx) across all levels for universal
                        // cross-browser/decoder compatibility while preserving encoder factory
                        // order (so hardware 42e034 Level 5.2 stays ahead of OpenH264 42e01f).
                        if sdp_fmtp_line.contains("profile-level-id=42e0") {
                            matched.push(codec);
                            continue;
                        }
                    }
                    partial_matched.push(codec);
                } else {
                    unmatched.push(codec);
                }
            }

            high.append(&mut matched);
            high.append(&mut partial_matched);
            transceiver.set_codec_preferences(high)?;

            // Resolve the degradation preference for this publisher:
            //   1. Honour whatever the caller put in TrackPublishOptions.
            //   2. Otherwise keep the legacy screenshare default
            //      (MaintainResolution — good for slides / detail work).
            //   3. Otherwise leave unset so libwebrtc picks Balanced.
            // The explicit override is how consumers publish motion-heavy
            // screenshares (games, video) with MaintainFramerate.
            let preferred = options.degradation_preference.or_else(|| {
                if options.source == crate::room::track::TrackSource::Screenshare {
                    Some(DegradationPreference::MaintainResolution)
                } else {
                    None
                }
            });
            if let Some(pref) = preferred {
                let sender = transceiver.sender();
                // Dedicated FFI path: mutates only degradation_preference on the
                // native parameters, preserving transaction_id/encodings. The
                // generic set_parameters round-trip drops both and native
                // SetParameters then rejects with INVALID_MODIFICATION.
                if let Err(e) = sender.set_degradation_preference(Some(pref)) {
                    log::warn!("failed to set degradation preference: {:?}", e);
                }
            }
        }

        Ok(transceiver)
    }

    /// Called when the SignalClient or one of the PeerConnection has lost the connection
    /// The RTCEngine may try a reconnect.
    fn on_session_disconnected(
        &self,
        source: &str,
        reason: DisconnectReason,
        action: proto::leave_request::Action,
        retry_now: bool,
    ) {
        let _ = self.emitter.send(SessionEvent::Close {
            source: source.to_owned(),
            reason,
            action,
            retry_now,
        });
    }

    async fn close(&self, reason: DisconnectReason) {
        self.closed.store(true, Ordering::Release);
        self.join_track.lock().take();
        // Unblock any in-flight publisher negotiation waiting for an answer so
        // it exits immediately instead of holding SessionInner alive for 10s.
        self.negotiation_queue.waker.notify_one();

        // Release ICE sockets before potentially blocked signaling I/O (#1335).
        self.publisher_pc.close();
        if let Some(ref sub_pc) = self.subscriber_pc {
            sub_pc.close();
        }

        let leave =
            self.signal_client.send(proto::signal_request::Message::Leave(proto::LeaveRequest {
                action: proto::leave_request::Action::Disconnect.into(),
                reason: reason as i32,
                ..Default::default()
            }));
        if livekit_runtime::timeout(Duration::from_secs(3), leave).await.is_err() {
            log::warn!("timed out sending Leave; continuing session teardown");
        }

        self.signal_client.close().await;
    }

    async fn simulate_scenario(self: &Arc<Self>, scenario: SimulateScenario) -> EngineResult<()> {
        match scenario {
            SimulateScenario::SignalReconnect => {
                self.signal_client.close().await;
            }
            SimulateScenario::Speaker => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::SpeakerUpdate(3)),
                    }))
                    .await;
            }
            SimulateScenario::NodeFailure => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::NodeFailure(true)),
                    }))
                    .await;
            }
            SimulateScenario::ServerLeave => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::ServerLeave(true)),
                    }))
                    .await;
            }
            SimulateScenario::Migration => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(proto::simulate_scenario::Scenario::Migration(true)),
                    }))
                    .await;
            }
            SimulateScenario::ForceTcp => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(
                            proto::simulate_scenario::Scenario::SwitchCandidateProtocol(
                                proto::CandidateProtocol::Tcp as i32,
                            ),
                        ),
                    }))
                    .await;

                self.on_signal_event(proto::signal_response::Message::Leave(proto::LeaveRequest {
                    action: proto::leave_request::Action::Reconnect.into(),
                    reason: DisconnectReason::ClientInitiated as i32,
                    ..Default::default()
                }))
                .await?
            }
            SimulateScenario::ForceTls => {
                self.signal_client
                    .send(proto::signal_request::Message::Simulate(proto::SimulateScenario {
                        scenario: Some(
                            proto::simulate_scenario::Scenario::SwitchCandidateProtocol(
                                proto::CandidateProtocol::Tls as i32,
                            ),
                        ),
                    }))
                    .await;

                self.on_signal_event(proto::signal_response::Message::Leave(proto::LeaveRequest {
                    action: proto::leave_request::Action::Reconnect.into(),
                    reason: DisconnectReason::ClientInitiated as i32,
                    ..Default::default()
                }))
                .await?
            }
        }
        Ok(())
    }

    async fn publish_data(
        self: &Arc<Self>,
        mut packet: proto::DataPacket,
        kind: DataPacketKind,
        is_raw_packet: bool,
    ) -> Result<(), EngineError> {
        self.ensure_publisher_connected(kind).await?;

        // Populate local participant info fields
        if !is_raw_packet {
            packet.participant_identity = self.participant_info.identity.to_string();
            packet.participant_sid = self.participant_info.sid.to_string();
        }

        let packet_value = packet.value.take();

        // Handle encryption for all data packet types when DC encryption is enabled
        if let (Some(e2ee_manager), Some(value)) = (&self.e2ee_manager, packet_value.clone()) {
            if e2ee_manager.is_dc_encryption_enabled() {
                // Create EncryptedPacketPayload from the original value if it's an encryptable type
                let encrypted_payload_value = convert_data_packet_to_encrypted_value(value);

                if let Some(encrypted_payload_value) = encrypted_payload_value {
                    // Create EncryptedPacketPayload and encrypt it
                    let encrypted_payload =
                        proto::EncryptedPacketPayload { value: Some(encrypted_payload_value) };

                    // Encode the payload and encrypt it
                    let payload_bytes = encrypted_payload.encode_to_vec();

                    let key_index = e2ee_manager
                        .key_provider()
                        .map_or(0, |kp| kp.get_latest_key_index() as u32);

                    match e2ee_manager.encrypt_data(
                        payload_bytes,
                        &self.participant_info.identity,
                        key_index,
                    ) {
                        Ok(encrypted_data) => {
                            // Replace with EncryptedPacket variant
                            packet.value = Some(proto::data_packet::Value::EncryptedPacket(
                                proto::EncryptedPacket {
                                    encrypted_value: encrypted_data.data,
                                    iv: encrypted_data.iv,
                                    key_index: encrypted_data.key_index,
                                    encryption_type: e2ee_manager.encryption_type().into(),
                                },
                            ));
                        }
                        Err(e) => {
                            return Err(EngineError::Internal(
                                format!("Failed to encrypt data packet: {}", e).into(),
                            ));
                        }
                    }
                } else {
                    // Packet type shouldn't be encrypted, restore original
                    packet.value = packet_value;
                }
            } else {
                // DC encryption not enabled, restore original packet
                packet.value = packet_value;
            }
        } else {
            // No e2ee_manager or no packet value - restore original
            packet.value = packet_value;
        }

        // Send through the queue with backpressure
        let (completion_tx, completion_rx) = oneshot::channel();
        let ev = DataChannelEvent {
            kind,
            detail: DataChannelEventDetail::PublishPacket(PublishPacketRequest {
                packet,
                completion_tx,
            }),
        };
        if let Err(err) = self.dc_emitter.send(ev) {
            return Err(EngineError::Internal(
                format!("Failed to enqueue publish packet request: {:?}", err).into(),
            ));
        };
        completion_rx.await.map_err(|e| {
            EngineError::Internal(format!("failed to receive data from dc_task: {:?}", e).into())
        })?
    }

    /// This reconnection if more seemless compared to the full reconnection implemented in
    /// ['RTCEngine']
    async fn restart(&self) -> EngineResult<proto::ReconnectResponse> {
        let reconnect_response = self.signal_client.restart().await?;
        log::debug!("received reconnect response: {:?}", reconnect_response);

        let rtc_config =
            make_rtc_config_reconnect(reconnect_response.clone(), self.options.rtc_config.clone());
        self.publisher_pc.peer_connection().set_configuration(rtc_config.clone())?;
        if let Some(ref sub_pc) = self.subscriber_pc {
            sub_pc.peer_connection().set_configuration(rtc_config)?;
        }

        let ev = DataChannelEvent {
            kind: DataPacketKind::Reliable,
            detail: DataChannelEventDetail::RetryFrom(reconnect_response.last_message_seq),
        };
        if let Err(err) = self.dc_emitter.send(ev) {
            log::error!("Failed to request reliable retry: {:?}", err);
        }

        Ok(reconnect_response)
    }

    async fn restart_publisher(&self) -> EngineResult<()> {
        if self.has_published.load(Ordering::Acquire) {
            self.publisher_pc
                .create_and_send_offer(OfferOptions { ice_restart: true, ..Default::default() })
                .await?;
        }
        Ok(())
    }

    /// Timeout after ['MAX_ICE_CONNECT_TIMEOUT']
    async fn wait_pc_connection(&self) -> EngineResult<()> {
        let wait_connected = async move {
            loop {
                if self.closed.load(Ordering::Acquire) {
                    return Err(EngineError::Connection("closed".into()));
                }

                let publisher_connected = self.publisher_pc.is_connected();
                let subscriber_connected = if self.single_pc_mode || !self.subscriber_primary {
                    true // No subscriber in single PC mode or if PC is publisher primary
                } else {
                    self.subscriber_pc.as_ref().map(|pc| pc.is_connected()).unwrap_or(true)
                };

                let need_publisher = self.has_published.load(Ordering::Acquire);

                if subscriber_connected && (!need_publisher || publisher_connected) {
                    break;
                }

                livekit_runtime::sleep(Duration::from_millis(50)).await;
            }

            Ok(())
        };

        tokio::select! {
            res = wait_connected => res,
            _ = sleep(ICE_CONNECT_TIMEOUT) => {
                let err = EngineError::Connection("wait_pc_connection timed out".into());
                Err(err)
            }
        }
    }

    /// Start publisher negotiation
    fn publisher_negotiation_needed(self: &Arc<Self>) {
        let fast_publish = self.fast_publish.load(Ordering::Acquire);
        self.has_published.store(true, Ordering::Release);

        log::debug!("publisher_negotiation_needed: fast_publish={}", fast_publish);

        if fast_publish {
            self.queue_negotiation();
        } else {
            self.debounce_negotiation();
        }
    }

    fn queue_negotiation(self: &Arc<Self>) {
        if self.closed.load(Ordering::Acquire) || !self.negotiation_queue.request() {
            return;
        }
        let session = self.clone();
        livekit_runtime::spawn(async move {
            session.execute_negotiation_with_retry().await;
        });
    }

    async fn execute_negotiation_with_retry(self: &Arc<Self>) {
        loop {
            if self.closed.load(Ordering::Acquire) {
                let mut state = self.negotiation_queue.state.lock();
                *state = NegotiationState::Idle;
                break;
            }

            log::debug!("negotiating the publisher (fast mode)");

            self.negotiation_queue.waiting_for_answer.store(true, Ordering::Release);

            if let Err(err) = self.publisher_pc.create_and_send_offer(OfferOptions::default()).await
            {
                self.negotiation_queue.waiting_for_answer.store(false, Ordering::Release);
                if self.closed.load(Ordering::Acquire) {
                    log::debug!("publisher negotiation stopped while closing: {:?}", err);
                    let mut state = self.negotiation_queue.state.lock();
                    *state = NegotiationState::Idle;
                    break;
                }
                log::error!("failed to negotiate the publisher: {:?}", err);
            } else {
                log::debug!("offer sent, waiting for answer...");

                let timeout = tokio::time::sleep(Duration::from_secs(10));
                tokio::pin!(timeout);

                tokio::select! {
                    _ = self.negotiation_queue.waker.notified() => {
                        if self.closed.load(Ordering::Acquire) {
                            self.negotiation_queue.waiting_for_answer.store(false, Ordering::Release);
                            let mut state = self.negotiation_queue.state.lock();
                            *state = NegotiationState::Idle;
                            break;
                        }
                        log::debug!("answer received successfully");
                    }
                    _ = &mut timeout => {
                        log::debug!("timeout waiting for answer");
                        self.negotiation_queue.waiting_for_answer.store(false, Ordering::Release);
                    }
                }
            }

            if !self.negotiation_queue.take_retry() {
                break;
            }
        }
    }

    fn debounce_negotiation(self: &Arc<Self>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut debouncer = self.negotiation_debouncer.lock();

        // call() returns an error if the debouncer has finished
        if debouncer.is_none() || debouncer.as_ref().unwrap().call().is_err() {
            let session = self.clone();

            *debouncer = Some(debouncer::debounce(PUBLISHER_NEGOTIATION_FREQUENCY, async move {
                if session.closed.load(Ordering::Acquire) {
                    return;
                }
                log::debug!("negotiating the publisher (debounced)");
                if let Err(err) =
                    session.publisher_pc.create_and_send_offer(OfferOptions::default()).await
                {
                    if session.closed.load(Ordering::Acquire) {
                        log::debug!("publisher negotiation stopped while closing: {:?}", err);
                    } else {
                        log::error!("failed to negotiate the publisher: {:?}", err);
                    }
                }
            }));
        }
    }

    /// Ensure the publisher peer connection and data channel for the specified packet
    /// type are connected. If not, start the negotiation.
    ///
    /// This is required when sending data to the server.
    ///
    async fn ensure_publisher_connected(
        self: &Arc<Self>,
        kind: DataPacketKind,
    ) -> EngineResult<()> {
        let required_dc = self.data_channel(SignalTarget::Publisher, kind).unwrap();
        self.ensure_publisher_connected_with_dc(required_dc).await?;
        Ok(())
    }

    /// Ensure the required data channel for publishing data track frames is open.
    async fn ensure_data_track_publisher_connected(self: &Arc<Self>) -> EngineResult<()> {
        self.ensure_publisher_connected_with_dc(self.data_track_dc.clone()).await?;
        Ok(())
    }

    async fn ensure_publisher_connected_with_dc(
        self: &Arc<Self>,
        required_dc: DataChannel,
    ) -> EngineResult<()> {
        if !self.has_published.load(Ordering::Acquire) {
            // The publisher has never been connected, start the negotiation
            // If the connection fails, the reconnection logic will be triggered
            self.publisher_negotiation_needed();
        }

        if required_dc.state() == DataChannelState::Open {
            return Ok(());
        }

        // Wait until the PeerConnection is connected
        let wait_connected = async {
            while !self.publisher_pc.is_connected() || required_dc.state() != DataChannelState::Open
            {
                if self.closed.load(Ordering::Acquire) {
                    return Err(EngineError::Connection("closed".into()));
                }

                livekit_runtime::sleep(Duration::from_millis(50)).await;
            }

            Ok(())
        };

        let result = tokio::select! {
            res = wait_connected => res,
            _ = sleep(ICE_CONNECT_TIMEOUT) => {
                let err = EngineError::Connection("could not establish publisher connection: timeout".into());
                log::error!("{}", err);
                Err(err)
            }
        };

        result
    }

    fn data_channel(&self, target: SignalTarget, kind: DataPacketKind) -> Option<DataChannel> {
        if target == SignalTarget::Publisher {
            if kind == DataPacketKind::Reliable {
                Some(self.reliable_dc.clone())
            } else {
                Some(self.lossy_dc.clone())
            }
        } else if target == SignalTarget::Subscriber {
            if kind == DataPacketKind::Reliable {
                self.sub_reliable_dc.lock().clone()
            } else {
                self.sub_lossy_dc.lock().clone()
            }
        } else {
            unreachable!()
        }
    }

    fn data_channel_receive_states(self: &Arc<Self>) -> Vec<proto::DataChannelReceiveState> {
        let mut state = self.packet_rx_state.lock();
        state
            .iter()
            .map(|(publisher_sid, last_seq)| proto::DataChannelReceiveState {
                publisher_sid: publisher_sid.to_string(),
                last_seq: *last_seq,
            })
            .collect()
    }
}

/// Emit incoming data track packets as session events.
pub fn handle_remote_dt_packets(dc: &DataChannel, emitter: WeakUnboundedSender<SessionEvent>) {
    let on_message: libwebrtc::data_channel::OnMessage = Box::new(move |buffer: DataBuffer| {
        if !buffer.binary {
            log::error!("Received non-binary message");
            return;
        }
        let packet: Bytes = buffer.data.to_vec().into(); // TODO: avoid clone if possible
        let Some(emitter) = emitter.upgrade() else { return };
        _ = emitter.send(SessionEvent::RemoteDataTrackInput(packet.into()));
    });
    dc.on_message(on_message.into());
}

macro_rules! make_rtc_config {
    ($fncname:ident, $proto:ty) => {
        fn $fncname(value: $proto, mut config: RtcConfiguration) -> RtcConfiguration {
            if config.ice_servers.is_empty() {
                for ice_server in value.ice_servers.clone() {
                    config.ice_servers.push(IceServer {
                        urls: ice_server.urls,
                        username: ice_server.username,
                        password: ice_server.credential,
                    })
                }
            }

            if let Some(client_configuration) = value.client_configuration {
                if client_configuration.force_relay() == proto::ClientConfigSetting::Enabled {
                    config.ice_transport_type = IceTransportsType::Relay;
                }
            }

            config
        }
    };
}

make_rtc_config!(make_rtc_config_join, proto::JoinResponse);
make_rtc_config!(make_rtc_config_reconnect, proto::ReconnectResponse);

#[cfg(test)]
mod tests {
    use super::*;

    const DATA_ONLY: &str = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n";
    const REJECTED: &str = "v=0\r\nm=video 0 UDP/TLS/RTP/SAVPF 102\r\n";
    const INACTIVE: &str = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=inactive\r\n";
    const RECV_ONLY_SUB: &str = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=sendonly\r\n";
    const VIDEO: &str = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=recvonly\r\n";
    const MULTI_SECTION: &str = "v=0\r\nm=video 0 UDP/TLS/RTP/SAVPF 102\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=sendrecv\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=inactive\r\n";

    #[test]
    fn negotiation_requests_on_both_sides_of_worker_exit_are_serviced() {
        let queue = NegotiationQueue::new();
        assert!(queue.request());
        queue.waiting_for_answer.store(true, Ordering::Release);
        assert!(!queue.request());
        queue.waiting_for_answer.store(false, Ordering::Release);
        assert!(!queue.request());
        assert!(queue.take_retry());
        assert!(!queue.take_retry());
        // A new request before the old task returns must launch a new task.
        assert!(queue.request());
        assert!(!queue.take_retry());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn high_requires_known_dimensions_and_level_five_capacity() {
        assert!(high_fits_receiver(1920, 1080, 60.0));
        assert!(high_fits_receiver(2560, 1440, 30.0));
        assert!(!high_fits_receiver(2304, 1440, 60.0));
        assert!(!high_fits_receiver(2560, 1440, 60.0));
        assert!(!high_fits_receiver(3840, 2160, 15.0));
        assert!(!high_fits_receiver(0, 1080, 60.0));
        assert!(!high_fits_receiver(1280, 720, 0.0));
    }

    #[test]
    fn start_bitrate_returns_once_on_the_first_video_answer() {
        let settings =
            BitrateSettings { start_bitrate_bps: Some(11_000_000), ..Default::default() };
        let mut seed = BitrateSeed::AwaitingVideo(None);
        seed.remember(settings);
        assert_eq!(seed.on_answer(DATA_ONLY), None);
        assert_eq!(seed.on_answer(REJECTED), None);
        assert_eq!(seed.on_answer(INACTIVE), None);
        assert_eq!(seed.on_answer(RECV_ONLY_SUB), None);
        assert_eq!(seed.on_answer(VIDEO), Some(settings));
        seed.remember(settings);
        assert_eq!(seed.on_answer(VIDEO), None);
    }

    #[test]
    fn multi_section_answer_finds_active_video() {
        let settings =
            BitrateSettings { start_bitrate_bps: Some(11_000_000), ..Default::default() };
        let mut seed = BitrateSeed::AwaitingVideo(None);
        seed.remember(settings);
        assert_eq!(seed.on_answer(MULTI_SECTION), Some(settings));
    }

    #[test]
    fn stale_start_bitrate_is_dropped() {
        let settings = BitrateSettings { start_bitrate_bps: Some(5_000_000), ..Default::default() };
        let Some(set_at) = Instant::now().checked_sub(BITRATE_SEED_FRESH) else { return };
        let mut seed = BitrateSeed::AwaitingVideo(Some((settings, set_at)));
        assert_eq!(seed.on_answer(VIDEO), None);
    }
}
