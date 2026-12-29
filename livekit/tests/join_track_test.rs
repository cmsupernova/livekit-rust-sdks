//! `RoomOptions::join_track` against a stand-in signal server in this process.
//!
//! The server answers with real peer connections, so these run without
//! livekit-server and still prove that the audio arrives.

use std::{
    borrow::Cow,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use libwebrtc::{
    audio_source::native::NativeAudioSource,
    audio_stream::native::NativeAudioStream,
    peer_connection::{AnswerOptions, OfferOptions, PeerConnection},
    peer_connection_factory::PeerConnectionFactory,
    prelude::*,
    video_source::native::NativeVideoSource,
    video_stream::native::NativeVideoStream,
};
use livekit::{
    e2ee::{
        key_provider::{KeyProvider, KeyProviderOptions},
        E2eeOptions, EncryptionType,
    },
    options::{TrackPublishOptions, VideoCodec},
    prelude::*,
    JoinTrack, Room, RoomOptions,
};
use livekit_protocol::{
    self as proto, signal_request::Message as Request, signal_response::Message as Response,
};
use prost::Message as _;
use tokio::{
    net::TcpListener,
    sync::mpsc::{unbounded_channel, UnboundedSender},
    time::{sleep, timeout},
};
use tokio_tungstenite::tungstenite::Message as Frame;

const CAMERA: i32 = proto::TrackSource::Camera as i32;
const MICROPHONE: i32 = proto::TrackSource::Microphone as i32;

#[derive(Clone, Default)]
struct Rules {
    /// Sources the token may publish; empty means all.
    sources: Vec<i32>,
    /// Never answer the first registration.
    lose_first_reply: bool,
}

/// What one client connection sent, in order.
#[derive(Default)]
struct Seen {
    order: Mutex<Vec<&'static str>>,
    registered: Mutex<Vec<proto::AddTrackRequest>>,
    offers: Mutex<Vec<String>>,
    unmuted: AtomicU32,
    loud_frames: Arc<AtomicU32>,
    pictures: Arc<AtomicU32>,
}

struct Server {
    url: String,
    connections: Arc<Mutex<Vec<Arc<Seen>>>>,
    out: Arc<Mutex<Option<UnboundedSender<Response>>>>,
}

impl Server {
    async fn start(rules: Rules) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let connections = Arc::new(Mutex::new(Vec::new()));
        let out = Arc::new(Mutex::new(None));
        tokio::spawn({
            let (connections, out) = (connections.clone(), out.clone());
            async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let seen = Arc::new(Seen::default());
                    connections.lock().unwrap().push(seen.clone());
                    tokio::spawn(serve(socket, rules.clone(), seen, out.clone()));
                }
            }
        });
        Self { url, connections, out }
    }

    fn seen(&self, connection: usize) -> Arc<Seen> {
        self.connections.lock().unwrap()[connection].clone()
    }

    fn send(&self, message: Response) {
        self.out.lock().unwrap().as_ref().unwrap().send(message).unwrap();
    }
}

fn trickle_to_client(
    pc: &PeerConnection,
    target: proto::SignalTarget,
    out: &UnboundedSender<Response>,
) {
    let out = out.clone();
    pc.on_ice_candidate(Some(Box::new(move |candidate| {
        let init = format!(
            r#"{{"sdpMid":"{}","sdpMLineIndex":{},"candidate":"{}"}}"#,
            candidate.sdp_mid(),
            candidate.sdp_mline_index(),
            candidate.candidate()
        );
        let _ = out.send(Response::Trickle(proto::TrickleRequest {
            candidate_init: init,
            target: target as i32,
            ..Default::default()
        }));
    })));
}

fn field<'a>(json: &'a str, name: &str) -> &'a str {
    let rest = &json[json.find(&format!("\"{name}\":")).unwrap() + name.len() + 3..];
    match rest.strip_prefix('"') {
        Some(text) => &text[..text.find('"').unwrap()],
        None => &rest[..rest.find([',', '}']).unwrap()],
    }
}

async fn add_candidates(pc: &PeerConnection, waiting: &mut Vec<String>) {
    for json in waiting.drain(..) {
        let line = field(&json, "sdpMLineIndex").parse().unwrap();
        let candidate =
            IceCandidate::parse(field(&json, "sdpMid"), line, field(&json, "candidate")).unwrap();
        pc.add_ice_candidate(candidate).await.unwrap();
    }
}

async fn serve(
    socket: tokio::net::TcpStream,
    rules: Rules,
    seen: Arc<Seen>,
    current: Arc<Mutex<Option<UnboundedSender<Response>>>>,
) {
    let (mut write, mut read) = tokio_tungstenite::accept_async(socket).await.unwrap().split();
    let (out, mut outgoing) = unbounded_channel::<Response>();
    *current.lock().unwrap() = Some(out.clone());
    tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            let bytes = proto::SignalResponse { message: Some(message) }.encode_to_vec();
            if write.send(Frame::Binary(bytes)).await.is_err() {
                return;
            }
        }
    });

    let factory = PeerConnectionFactory::default();
    let config = || RtcConfiguration {
        ice_servers: vec![],
        continual_gathering_policy: ContinualGatheringPolicy::GatherContinually,
        ice_transport_type: IceTransportsType::All,
    };
    // The client's two connections, seen from the server.
    let publisher = factory.create_peer_connection(config()).unwrap();
    let subscriber = factory.create_peer_connection(config()).unwrap();
    trickle_to_client(&publisher, proto::SignalTarget::Publisher, &out);
    trickle_to_client(&subscriber, proto::SignalTarget::Subscriber, &out);
    let (loud, pictures) = (seen.loud_frames.clone(), seen.pictures.clone());
    let runtime = tokio::runtime::Handle::current();
    publisher.on_track(Some(Box::new(move |event| {
        let (loud, pictures) = (loud.clone(), pictures.clone());
        runtime.spawn(async move {
            match event.track {
                MediaStreamTrack::Audio(track) => {
                    let mut audio = NativeAudioStream::new(track, 48_000, 1);
                    while let Some(frame) = audio.next().await {
                        if frame.data.iter().any(|s| s.unsigned_abs() > 2_000) {
                            loud.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                MediaStreamTrack::Video(track) => {
                    let mut video = NativeVideoStream::new(track);
                    while video.next().await.is_some() {
                        pictures.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        });
    })));

    let _ = out.send(Response::Join(proto::JoinResponse {
        room: Some(proto::Room {
            sid: "RM_test".into(),
            name: "test".into(),
            ..Default::default()
        }),
        participant: Some(proto::ParticipantInfo {
            sid: "PA_test".into(),
            identity: "me".into(),
            permission: Some(proto::ParticipantPermission {
                can_subscribe: true,
                can_publish: true,
                can_publish_data: true,
                can_publish_sources: rules.sources.clone(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        subscriber_primary: true,
        fast_publish: true,
        ping_interval: 30,
        ping_timeout: 60,
        ..Default::default()
    }));
    let _channel = subscriber.create_data_channel("_reliable", DataChannelInit::default()).unwrap();
    let offer = subscriber.create_offer(OfferOptions::default()).await.unwrap();
    subscriber.set_local_description(offer.clone()).await.unwrap();
    let _ = out.send(Response::Offer(proto::SessionDescription {
        r#type: "offer".into(),
        sdp: offer.to_string(),
        ..Default::default()
    }));

    let (mut for_publisher, mut for_subscriber) = (Vec::new(), Vec::new());
    let (mut publisher_ready, mut subscriber_ready) = (false, false);
    while let Some(Ok(frame)) = read.next().await {
        let Frame::Binary(bytes) = frame else { continue };
        match proto::SignalRequest::decode(bytes.as_slice()).unwrap().message {
            Some(Request::AddTrack(request)) => {
                seen.order.lock().unwrap().push("register");
                seen.registered.lock().unwrap().push(request.clone());
                let first = seen.registered.lock().unwrap().len() == 1;
                if rules.lose_first_reply && first {
                    continue;
                }
                let out = out.clone();
                tokio::spawn(async move {
                    // Far from the server. The offer must not wait for this.
                    sleep(Duration::from_millis(300)).await;
                    let _ = out.send(Response::TrackPublished(proto::TrackPublishedResponse {
                        cid: request.cid,
                        track: Some(proto::TrackInfo {
                            sid: if request.source == MICROPHONE { "TR_mic" } else { "TR_share" }
                                .into(),
                            r#type: request.r#type,
                            name: request.name,
                            source: request.source,
                            muted: request.muted,
                            ..Default::default()
                        }),
                    }));
                });
            }
            Some(Request::Offer(offer)) => {
                seen.order.lock().unwrap().push("offer");
                seen.offers.lock().unwrap().push(offer.sdp.clone());
                let remote = SessionDescription::parse(&offer.sdp, SdpType::Offer).unwrap();
                publisher.set_remote_description(remote).await.unwrap();
                publisher_ready = true;
                add_candidates(&publisher, &mut for_publisher).await;
                let answer = publisher.create_answer(AnswerOptions::default()).await.unwrap();
                publisher.set_local_description(answer.clone()).await.unwrap();
                let _ = out.send(Response::Answer(proto::SessionDescription {
                    r#type: "answer".into(),
                    sdp: answer.to_string(),
                    id: offer.id,
                    ..Default::default()
                }));
            }
            Some(Request::Answer(answer)) => {
                let remote = SessionDescription::parse(&answer.sdp, SdpType::Answer).unwrap();
                subscriber.set_remote_description(remote).await.unwrap();
                subscriber_ready = true;
                add_candidates(&subscriber, &mut for_subscriber).await;
            }
            Some(Request::Trickle(trickle)) => {
                if trickle.target() == proto::SignalTarget::Publisher {
                    for_publisher.push(trickle.candidate_init);
                    if publisher_ready {
                        add_candidates(&publisher, &mut for_publisher).await;
                    }
                } else {
                    for_subscriber.push(trickle.candidate_init);
                    if subscriber_ready {
                        add_candidates(&subscriber, &mut for_subscriber).await;
                    }
                }
            }
            // Never answered: whoever waits for this waits until they give up.
            Some(Request::UpdateMetadata(_)) => seen.order.lock().unwrap().push("status"),
            Some(Request::Mute(mute)) if !mute.muted => {
                assert_eq!(mute.sid, "TR_mic");
                seen.unmuted.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }
    publisher.close();
    subscriber.close();
}

fn source() -> NativeAudioSource {
    NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 0)
}

fn options() -> TrackPublishOptions {
    TrackPublishOptions { source: TrackSource::Microphone, ..Default::default() }
}

/// A 440 Hz tone, as a live microphone would deliver it.
async fn play(source: &NativeAudioSource, blocks: u32) {
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    for block in 0..blocks {
        tick.tick().await;
        let data: Vec<i16> = (0..480)
            .map(|i| {
                let t = (block * 480 + i) as f32 / 48_000.0;
                ((t * 440.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16
            })
            .collect();
        let frame = AudioFrame {
            data: Cow::Owned(data),
            sample_rate: 48_000,
            num_channels: 1,
            samples_per_channel: 480,
        };
        source.capture_frame(&frame).await.unwrap();
    }
}

async fn connect(
    server: &Server,
    join_track: Option<JoinTrack>,
) -> (Room, tokio::sync::mpsc::UnboundedReceiver<RoomEvent>) {
    connect_with(server, join_track, RoomOptions::default()).await
}

async fn connect_with(
    server: &Server,
    join_track: Option<JoinTrack>,
    mut room_options: RoomOptions,
) -> (Room, tokio::sync::mpsc::UnboundedReceiver<RoomEvent>) {
    room_options.auto_subscribe = false;
    room_options.join_retries = 0;
    room_options.join_track = join_track;
    timeout(Duration::from_secs(10), Room::connect(&server.url, "token", room_options))
        .await
        .expect("connect stalled")
        .unwrap()
}

async fn publish(room: &Room, track: &LocalAudioTrack) -> LocalTrackPublication {
    room.local_participant()
        .publish_track(LocalTrack::Audio(track.clone()), options())
        .await
        .unwrap()
}

/// Speak, and require the server to hear it.
async fn assert_heard(source: &NativeAudioSource, seen: &Seen) {
    for _ in 0..10 {
        play(source, 50).await;
        if seen.loud_frames.load(Ordering::Relaxed) > 20 {
            return;
        }
    }
    panic!("the server heard {} loud frames", seen.loud_frames.load(Ordering::Relaxed));
}

/// Share a moving picture until the server has shown some of it.
async fn share(room: &Room, seen: &Seen) -> LocalTrackPublication {
    let (width, height) = (320, 180);
    let screen = NativeVideoSource::new(VideoResolution { width, height }, true);
    let track =
        LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(screen.clone()));
    let options = TrackPublishOptions {
        source: TrackSource::Screenshare,
        video_codec: VideoCodec::VP8,
        simulcast: false,
        ..Default::default()
    };
    let publication =
        room.local_participant().publish_track(LocalTrack::Video(track), options).await.unwrap();
    let before = seen.pictures.load(Ordering::Relaxed);
    for picture in 0..300u32 {
        let mut buffer = I420Buffer::new(width, height);
        buffer.data_mut().0.fill((picture * 7) as u8);
        let frame = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: i64::from(picture) * 33_000,
            buffer,
        };
        screen.capture_frame(&frame);
        sleep(Duration::from_millis(33)).await;
        if seen.pictures.load(Ordering::Relaxed) > before + 5 {
            return publication;
        }
    }
    panic!("the share never reached the server");
}

fn carries_audio(sdp: &str) -> bool {
    sdp.contains("m=audio")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_joins_first_offer_carries_the_mic() {
    let server = Server::start(Rules::default()).await;
    let source = source();
    let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
    let track = mic.track();
    let cid = track.rtc_track().id();
    let (room, _events) = connect(&server, Some(mic)).await;
    let seen = server.seen(0);

    assert_eq!(seen.order.lock().unwrap()[..], ["register", "offer"]);
    let offer = seen.offers.lock().unwrap()[0].clone();
    assert!(carries_audio(&offer) && offer.contains(&cid), "{offer}");
    let request = seen.registered.lock().unwrap()[0].clone();
    assert!(request.muted && request.cid == cid && request.name == "microphone");
    // Held, not published: nothing is in the room until the caller says so.
    assert!(room.local_participant().track_publications().is_empty());

    let publication = publish(&room, &track).await;
    assert_eq!(publication.sid().as_str(), "TR_mic");
    assert_eq!(seen.unmuted.load(Ordering::Relaxed), 0);
    track.unmute();
    assert_heard(&source, &seen).await;
    assert_eq!(seen.unmuted.load(Ordering::Relaxed), 1);
    // No second registration and no renegotiation.
    assert_eq!(seen.order.lock().unwrap()[..], ["register", "offer"]);

    // Taking it out and publishing it again is the ordinary path.
    room.local_participant().unpublish_track(&publication.sid()).await.unwrap();
    publish(&room, &track).await;
    assert_eq!(seen.registered.lock().unwrap().len(), 2);
    room.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_track_unmuted_before_it_is_published_is_unmuted_on_the_server() {
    let server = Server::start(Rules::default()).await;
    let source = source();
    let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
    let track = mic.track();
    let (room, _events) = connect(&server, Some(mic)).await;
    track.unmute();
    publish(&room, &track).await;
    assert_heard(&source, &server.seen(0)).await;
    assert_eq!(server.seen(0).unmuted.load(Ordering::Relaxed), 1);
    room.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_without_it_is_unchanged() {
    let server = Server::start(Rules::default()).await;
    let (room, _events) = connect(&server, None).await;
    let seen = server.seen(0);
    assert_eq!(seen.order.lock().unwrap()[..], ["offer"]);
    assert!(!carries_audio(&seen.offers.lock().unwrap()[0]));

    let source = source();
    let track =
        LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(source.clone()));
    publish(&room, &track).await;
    assert_heard(&source, &seen).await;
    assert_eq!(seen.order.lock().unwrap()[..], ["offer", "register", "offer"]);
    room.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn no_permission_to_speak_leaves_the_join_alone() {
    let server = Server::start(Rules { sources: vec![CAMERA], ..Default::default() }).await;
    let source = source();
    let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
    let track = mic.track();
    let (room, _events) = connect(&server, Some(mic)).await;
    let seen = server.seen(0);
    assert_eq!(seen.order.lock().unwrap()[..], ["offer"]);
    assert!(!carries_audio(&seen.offers.lock().unwrap()[0]));

    // Granted later: the same track goes out the ordinary way.
    publish(&room, &track).await;
    track.unmute();
    assert_heard(&source, &seen).await;
    room.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_reply_falls_back_to_an_ordinary_publish() {
    let server = Server::start(Rules { lose_first_reply: true, ..Default::default() }).await;
    let source = source();
    let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
    let track = mic.track();
    let (room, _events) = connect(&server, Some(mic)).await;
    // The caller's own time limit, then its retry, as Rift does.
    let local = room.local_participant();
    let first = local.publish_track(LocalTrack::Audio(track.clone()), options());
    assert!(timeout(Duration::from_secs(1), first).await.is_err());
    publish(&room, &track).await;
    track.unmute();
    let seen = server.seen(0);
    assert_heard(&source, &seen).await;
    assert_eq!(seen.registered.lock().unwrap().len(), 2);
    assert_eq!(local.track_publications().len(), 1);
    room.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_reconnect_republishes_it() {
    let server = Server::start(Rules::default()).await;
    let source = source();
    let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
    let track = mic.track();
    let (room, mut events) = connect(&server, Some(mic)).await;
    publish(&room, &track).await;
    track.unmute();
    assert_heard(&source, &server.seen(0)).await;

    server.send(Response::Leave(proto::LeaveRequest {
        action: proto::leave_request::Action::Reconnect as i32,
        ..Default::default()
    }));
    timeout(Duration::from_secs(20), async {
        while !matches!(events.recv().await, Some(RoomEvent::Reconnected)) {}
    })
    .await
    .expect("did not reconnect");
    assert_heard(&source, &server.seen(1)).await;
    assert_eq!(server.seen(1).registered.lock().unwrap().len(), 1);
    room.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_screen_share_starts_and_stops_beside_it() {
    let server = Server::start(Rules::default()).await;
    let source = source();
    let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
    let track = mic.track();
    let (room, _events) = connect(&server, Some(mic)).await;
    publish(&room, &track).await;
    track.unmute();
    let seen = server.seen(0);
    assert_heard(&source, &seen).await;

    for _ in 0..2 {
        let publication = share(&room, &seen).await;
        room.local_participant().unpublish_track(&publication.sid()).await.unwrap();
        seen.loud_frames.store(0, Ordering::Relaxed);
        assert_heard(&source, &seen).await;
    }
    // The mic was registered once, whatever the share did.
    let mics = seen.registered.lock().unwrap().iter().filter(|r| r.source == MICROPHONE).count();
    assert_eq!(mics, 1);
    room.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_and_joining_again_carries_a_new_mic() {
    let server = Server::start(Rules::default()).await;
    let source = source();
    for connection in 0..3 {
        let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
        let track = mic.track();
        let (room, _events) = connect(&server, Some(mic)).await;
        // The second time they leave before their mic was ever published.
        if connection != 1 {
            publish(&room, &track).await;
            track.unmute();
            assert_heard(&source, &server.seen(connection)).await;
        }
        assert_eq!(server.seen(connection).order.lock().unwrap()[..], ["register", "offer"]);
        room.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_encrypted_join_goes_out_without_it() {
    let server = Server::start(Rules::default()).await;
    let source = source();
    let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
    let track = mic.track();
    let mut room_options = RoomOptions::default();
    room_options.encryption = Some(E2eeOptions {
        encryption_type: EncryptionType::Gcm,
        key_provider: KeyProvider::with_shared_key(
            KeyProviderOptions::default(),
            b"a key for this test".to_vec(),
        ),
    });
    let (room, _events) = connect_with(&server, Some(mic), room_options).await;
    let seen = server.seen(0);
    assert_eq!(seen.order.lock().unwrap()[..], ["offer"]);
    assert!(!carries_audio(&seen.offers.lock().unwrap()[0]));

    publish(&room, &track).await;
    let request = seen.registered.lock().unwrap()[0].clone();
    assert_eq!(request.encryption, proto::encryption::Type::Gcm as i32);
    room.close().await.unwrap();
}

/// Rift sends its status and publishes the mic at the same time.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_status_does_not_hold_the_mic_back() {
    for with_join in [true, false] {
        let server = Server::start(Rules::default()).await;
        let source = source();
        let mic = JoinTrack::new("microphone", RtcAudioSource::Native(source.clone()), options());
        let track = mic.track();
        let (room, _events) = connect(&server, with_join.then_some(mic)).await;
        let seen = server.seen(0);
        let local = room.local_participant();
        let speak = async {
            timeout(Duration::from_secs(2), publish(&room, &track)).await.expect("held back");
            track.unmute();
            assert_heard(&source, &seen).await;
        };
        tokio::select! {
            biased;
            _ = local.set_metadata("{}".into()) => panic!("the status was never answered"),
            _ = speak => {}
        }
        // The status still reaches the server before an ordinary publish does.
        let expected: &[&str] = if with_join {
            &["register", "offer", "status"]
        } else {
            &["offer", "status", "register", "offer"]
        };
        assert_eq!(seen.order.lock().unwrap()[..], *expected);
        room.close().await.unwrap();
    }
}
