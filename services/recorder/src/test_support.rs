use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use broadcast::parse_namespace_path;
use mediapack::{
    AudioConfig, AudioSample, MediaEvent, Timestamp, VideoSample,
    loc::{self, LocObject},
    mp4, mpegts,
};
use moqt::{
    Endpoint, NATIVE, RequestErrorCode, SessionEvent, TrackName, TrackObject,
    publish::{OriginalPublisher, OutgoingObject, Retention},
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
};
use tokio::sync::{mpsc, oneshot};

use object_store::{ObjectStoreExt, PutPayload};

use crate::{
    ServeArgs, archive_chunks::ChunkWriter, archive_reader::StoredRecording,
    archive_receiver::Event, pipeline::capture_timestamp, recordings::Recordings,
    store::RecordingStore,
};

/// The tests write and read draft-14 messages.
const TEST_VERSIONS: &[moqt::Version] = &[moqt::Version::Draft14];

const FIXTURE_TS: &[u8] = include_bytes!("../../../crates/mediapack/fixtures/testsrc.ts");
const CAPTURE_ORIGIN: Timestamp = Timestamp::from_micros(1_700_000_000_000_000);

/// The fixture's media events as LOC track objects, grouped per keyframe
/// the way `broadcast` numbers them, plus the AAC config the catalog
/// would carry.
pub(crate) struct Fixture {
    pub(crate) events: Vec<MediaEvent>,
    pub(crate) video: Vec<TrackObject>,
    pub(crate) audio: Vec<TrackObject>,
    pub(crate) audio_config: AudioConfig,
}

pub(crate) fn fixture() -> Fixture {
    let mut demuxer = mpegts::Demuxer::new();
    let mut events = demuxer.push(FIXTURE_TS).unwrap();
    events.extend(demuxer.finish().unwrap());
    let muxer = loc::Muxer::new(CAPTURE_ORIGIN);
    let (mut video, mut audio) = (Vec::new(), Vec::new());
    let mut group_id = 0;
    for event in &events {
        let Some(object) = muxer.push(event) else {
            continue;
        };
        match event {
            MediaEvent::Video(sample) => {
                if sample.is_keyframe {
                    group_id += 1;
                }
                video.push(track_object(group_id, video.len() as u64, object));
            }
            MediaEvent::Audio(_) => audio.push(track_object(group_id, audio.len() as u64, object)),
            _ => {}
        }
    }
    let audio_config = events
        .iter()
        .find_map(|event| match event {
            MediaEvent::AudioConfig(config) => Some(config.clone()),
            _ => None,
        })
        .unwrap();
    Fixture {
        events,
        video,
        audio,
        audio_config,
    }
}

pub(crate) fn track_object(group_id: u64, object_id: u64, object: LocObject) -> TrackObject {
    TrackObject {
        group_id,
        forwarding: moqt::object::ForwardingPreference::Subgroup { subgroup_id: 0 },
        object_id,
        extension_headers: loc::to_extension_headers(&object.extensions),
        payload: object.payload,
    }
}

pub(crate) fn demux(data: &[u8]) -> Vec<MediaEvent> {
    let mut demuxer = mp4::Demuxer::new();
    let mut events = demuxer.push(data).unwrap();
    events.extend(demuxer.finish().unwrap());
    events
}

pub(crate) fn video_samples(events: &[MediaEvent]) -> Vec<&VideoSample> {
    events
        .iter()
        .filter_map(|event| match event {
            MediaEvent::Video(sample) => Some(sample),
            _ => None,
        })
        .collect()
}

pub(crate) fn audio_samples(events: &[MediaEvent]) -> Vec<&AudioSample> {
    events
        .iter()
        .filter_map(|event| match event {
            MediaEvent::Audio(sample) => Some(sample),
            _ => None,
        })
        .collect()
}

pub(crate) fn first_video_capture(object: &TrackObject) -> u64 {
    capture_timestamp(object).unwrap().micros()
}

pub(crate) fn opus_object(group_id: u64, object_id: u64, capture_micros: u64) -> TrackObject {
    track_object(
        group_id,
        object_id,
        LocObject {
            extensions: vec![loc::LocExtension::varint(loc::TIMESTAMP_ID, capture_micros)],
            payload: bytes::Bytes::from_static(&OPUS_20_MS_FRAME),
        },
    )
}

/// TOC configuration 31, code 0: one 20 ms CELT frame.
pub(crate) const OPUS_20_MS_FRAME: [u8; 4] = [0xFC, 0x01, 0x02, 0x03];

pub(crate) fn opus_config() -> AudioConfig {
    AudioConfig::Opus {
        sample_rate: 48_000,
        channels: 2,
    }
}

/// A new empty directory under the system temp directory. The counter keeps
/// tests running in parallel apart: the clock does not tick every nanosecond.
pub(crate) fn scratch_dir() -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let count = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "recorder-test-{}-{nanos}-{count}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `testsrc.ts` (H.264 + AAC from 1.4 s) as a recorded fragmented MP4 at
/// `path`.
pub(crate) fn write_fixture_fmp4(path: &std::path::Path) {
    let mut output = Vec::new();
    mediapack::transmux(
        mediapack::InputFormat::MpegTs,
        mediapack::OutputFormat::Fmp4,
        &mut &FIXTURE_TS[..],
        &mut output,
    )
    .unwrap();
    std::fs::write(path, output).unwrap();
}

/// The objects of each track of one archive, written in the order given.
pub(crate) type StoredArchive<'a> = Vec<(&'a str, Vec<moqt::object::Object>)>;

pub(crate) async fn stored_recording(
    tracks: StoredArchive<'_>,
) -> (RecordingStore, StoredRecording) {
    stored_room(vec![("anon/room/alice", vec![tracks])]).await
}

/// A MoQ room recording `id` of `anon/room` in an in-memory store. Each of
/// `members` is a namespace under `anon/room` with one camera archive per time
/// it joined.
pub(crate) async fn stored_room(
    members: Vec<(&str, Vec<StoredArchive<'_>>)>,
) -> (RecordingStore, StoredRecording) {
    let store = RecordingStore::open(&url::Url::parse("memory:///").unwrap()).unwrap();
    let prefix = store.recording_prefix("anon/room", "id");
    let mut listed = Vec::new();
    for (member_index, (namespace, archives)) in members.into_iter().enumerate() {
        let mut keys = Vec::new();
        for (archive_index, tracks) in archives.into_iter().enumerate() {
            let mut writer = ChunkWriter::new(
                store.object_store(),
                prefix
                    .clone()
                    .join("archive")
                    .join(format!("{member_index}-{archive_index}")),
                namespace.into(),
            );
            for (name, objects) in tracks {
                for object in objects {
                    writer.push(name, &Event::Object(object)).await.unwrap();
                }
            }
            keys.push(writer.finish().await.unwrap().to_string());
        }
        listed.push(
            serde_json::json!({ "namespace": namespace, "camera": keys, "screen_share": [] }),
        );
    }
    let manifest = serde_json::json!({
        "version": 2, "format": "moq", "started_at_ms": "1700000000000", "members": listed,
    });
    store
        .object_store()
        .put(
            &prefix.join("manifest.json"),
            PutPayload::from(manifest.to_string()),
        )
        .await
        .unwrap();
    let recording = StoredRecording::open(&store, "id", "anon/room")
        .await
        .unwrap();
    (store, recording)
}

/// A Normal object on subgroup 0.
pub(crate) fn stored_object(
    group_id: u64,
    object_id: u64,
    payload: impl Into<bytes::Bytes>,
) -> moqt::object::Object {
    moqt::object::Object {
        location: moqt::object::Location {
            group_id,
            object_id,
        },
        forwarding: moqt::object::ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: 0,
        status: moqt::object::ObjectStatus::Normal,
        extension_headers: moqt::object::ExtensionHeaders::default(),
        payload: payload.into(),
        ends_group: false,
    }
}

/// Object 0 of group `group_id`, as `stored_object` builds it, as a room
/// recording stores it: its Timestamp `timestamp_us` is media time since the
/// recording started (`RecordingClock`).
pub(crate) fn recorded_object(group_id: u64, timestamp_us: u64) -> moqt::object::Object {
    use mediapack::loc::{LocExtension, TIMESCALE_ID, TIMESTAMP_ID, to_extension_headers};

    let mut object = stored_object(group_id, 0, "frame");
    object.extension_headers = to_extension_headers(&[
        LocExtension::varint(TIMESTAMP_ID, timestamp_us),
        LocExtension::varint(TIMESCALE_ID, 1_000_000),
    ]);
    object
}

/// A `loc` track of `role` with the fields draft-ietf-moq-msf-02 §5.2.4.1 requires.
fn loc_track(name: &str, role: msf::KnownTrackRole) -> msf::Track {
    let mut track = msf::Track::new(name, msf::KnownPackaging::Loc, true);
    track.role = Some(role.clone().into());
    track.render_group = Some(1);
    match role {
        msf::KnownTrackRole::Video => {
            track.codec = Some("avc1.42C01E".to_string());
            track.bitrate = Some(1_000_000);
            track.framerate = Some(30.0);
        }
        msf::KnownTrackRole::Audio => {
            track.codec = Some("opus".to_string());
            track.bitrate = Some(64_000);
            track.sample_rate = Some(48_000);
            track.channel_config = Some("mono".to_string());
        }
        _ => {}
    }
    track
}

/// A camera archive as `stored_recording` writes it: one catalog object
/// listing `video` and `video_timeline`, and one video group per second from
/// group 10, whose Timestamps count from 0 as a recording's do.
pub(crate) async fn recorded_camera() -> StoredRecording {
    use msf::{Catalog, KnownPackaging, KnownTrackRole, Track};

    let mut video = loc_track("video", KnownTrackRole::Video);
    video.target_latency = Some(500);
    let mut timeline = Track::new("video_timeline", KnownPackaging::MediaTimeline, true);
    timeline.depends = Some(vec![msf::Dependency::RenderGroup(1)]);
    let catalog = serde_json::to_vec(&Catalog::new(vec![video, timeline], 1)).unwrap();
    let frames = (10..13)
        .map(|group| recorded_object(group, (group - 10) * 1_000_000))
        .collect();
    let (_store, recording) = stored_recording(vec![
        ("catalog", vec![stored_object(0, 0, catalog)]),
        ("video", frames),
    ])
    .await;
    recording
}

/// A meeting's recording: `anon/room/alice` joined twice with `video` and
/// `audio`, over seconds 0 to 2 and 10 to 12 of the recording; `anon/room/bob`
/// once with `video` alone over the same seconds as alice's first session;
/// and the transcriber, whose `transcript` holds one object per document in
/// one group.
pub(crate) async fn recorded_meeting(documents: Vec<serde_json::Value>) -> StoredRecording {
    use msf::{Catalog, KnownPackaging, KnownTrackRole, Track};

    let session = |start_s: u64, with_audio: bool| {
        let mut tracks = vec![("video", KnownTrackRole::Video)];
        if with_audio {
            tracks.push(("audio", KnownTrackRole::Audio));
        }
        let mut timeline = Track::new("video_timeline", KnownPackaging::MediaTimeline, true);
        timeline.depends = Some(vec![msf::Dependency::RenderGroup(1)]);
        let listed = tracks
            .iter()
            .map(|(name, role)| loc_track(name, role.clone()))
            .chain([timeline])
            .collect();
        let catalog = serde_json::to_vec(&Catalog::new(listed, 1)).unwrap();
        let mut archive = vec![("catalog", vec![stored_object(0, 0, catalog)])];
        for (name, _) in tracks {
            let objects = (0..3)
                .map(|group| recorded_object(group, (start_s + group) * 1_000_000))
                .collect();
            archive.push((name, objects));
        }
        archive
    };
    let transcript = documents
        .iter()
        .enumerate()
        .map(|(object_id, records)| {
            stored_object(7, object_id as u64, serde_json::to_vec(records).unwrap())
        })
        .collect();
    let (_store, recording) = stored_room(vec![
        ("anon/room/alice", vec![session(0, true), session(10, true)]),
        ("anon/room/bob", vec![session(0, false)]),
        (
            "anon/room/bots/transcriber",
            vec![vec![("transcript", transcript)]],
        ),
    ])
    .await;
    recording
}

pub(crate) fn transcript_record(m_ms: u64, speaker: &str) -> serde_json::Value {
    serde_json::json!({ "M": m_ms, "data": { "speaker": speaker, "text": format!("{speaker} at {m_ms}") } })
}

pub(crate) const TEMPORARY_APPS_URL: &str = "http://temporary-apps.invalid";

/// A recording API over an in-memory store that accepts every request and
/// renews temporary apps' tokens at `TEMPORARY_APPS_URL`.
pub(crate) fn recordings(max_replays: usize) -> Recordings {
    let store_url = url::Url::parse("memory:///").unwrap();
    let config = ServeArgs {
        listen: "127.0.0.1:0".parse().unwrap(),
        allowed_origins: Vec::new(),
        auth_vts_url: None,
        insecure_skip_auth: true,
        max_replays,
        temporary_apps_url: Some(TEMPORARY_APPS_URL.to_string()),
        store: store_url.clone(),
        relay: "moqt://127.0.0.1:1".to_string(),
        insecure_skip_tls_verify: false,
    };
    Recordings::new(config, RecordingStore::open(&store_url).unwrap())
}

/// A server endpoint on a free port with a self-signed certificate, and its
/// URL.
fn test_server() -> (Endpoint<NATIVE>, String) {
    let CertificateFiles {
        cert_path,
        key_path,
    } = write_self_signed_cert(&scratch_dir(), &["localhost", "127.0.0.1"]).unwrap();
    let endpoint = Endpoint::<NATIVE>::create_server(&ServerConfig {
        port: 0,
        cert_path,
        key_path,
        keep_alive_interval_sec: 5,
        versions: TEST_VERSIONS.to_vec(),
    })
    .unwrap();
    let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
    (endpoint, url)
}

async fn accept_session(endpoint: &Endpoint<NATIVE>) -> moqt::Session {
    endpoint
        .accept()
        .await
        .unwrap()
        .await
        .unwrap()
        .accept(&tracing::Span::current())
        .await
        .unwrap()
}

/// Accepts the session's first SUBSCRIBE; `None` when the session ends
/// before one.
async fn first_subscription(session: &moqt::Session) -> Option<moqt::Subscription> {
    while let Ok(event) = session.receive_event().await {
        if let SessionEvent::Subscribe(handler) = event {
            let alias = handler
                .ok(0, moqt::object::ContentExists::False)
                .await
                .unwrap();
            return Some(handler.into_subscription(alias));
        }
    }
    None
}

/// A publisher that serves the tracks registered with `origin` to the one
/// session that connects to `url`, as a relay would.
pub(crate) struct FakePublisher {
    pub(crate) url: String,
    pub(crate) origin: OriginalPublisher,
    /// The track name of each SUBSCRIBE, sent once `origin` serves it.
    pub(crate) served: mpsc::UnboundedReceiver<String>,
    /// The most subscriptions one track had live at once.
    max_concurrent: Arc<Mutex<HashMap<String, usize>>>,
}

pub(crate) struct ConnectedSessions {
    pub(crate) client: crate::relay::RelayConnection,
    pub(crate) server: std::sync::Arc<moqt::Session>,
    _endpoint: Endpoint<NATIVE>,
}

pub(crate) async fn connected_sessions() -> ConnectedSessions {
    let (endpoint, url) = test_server();
    let (client, server) = tokio::join!(
        crate::relay::RelayConnection::connect(&url, false, None),
        accept_session(&endpoint)
    );
    ConnectedSessions {
        client: client.unwrap(),
        server: std::sync::Arc::new(server),
        _endpoint: endpoint,
    }
}

impl FakePublisher {
    pub(crate) fn spawn() -> Self {
        let (endpoint, url) = test_server();
        let origin = OriginalPublisher::default();
        let (served_sender, served) = mpsc::unbounded_channel();
        let serving = origin.clone();
        let max_concurrent = Arc::new(Mutex::new(HashMap::new()));
        let counted = Arc::clone(&max_concurrent);
        tokio::spawn(async move {
            let session = accept_session(&endpoint).await;
            let mut active: HashMap<u64, String> = HashMap::new();
            let mut counts: HashMap<String, usize> = HashMap::new();
            while let Ok(event) = session.receive_event().await {
                let subscribe = match &event {
                    SessionEvent::Subscribe(handler) => Some((
                        handler.request_id(),
                        handler.track_name.to_str().map(str::to_owned),
                    )),
                    _ => None,
                };
                let unsubscribe = match &event {
                    SessionEvent::Unsubscribe(handler) => Some(handler.subscribe_id()),
                    _ => None,
                };
                let remaining = serving.handle(event).await;
                if let Some((request_id, Some(track_name))) = subscribe {
                    if remaining.is_none() {
                        active.insert(request_id, track_name.clone());
                        let count = counts.entry(track_name.clone()).or_default();
                        *count += 1;
                        let mut max = counted.lock().unwrap();
                        let most: &mut usize = max.entry(track_name.clone()).or_default();
                        *most = (*most).max(*count);
                    }
                    let _ = served_sender.send(track_name);
                }
                if let Some(request_id) = unsubscribe
                    && remaining.is_none()
                    && let Some(track_name) = active.remove(&request_id)
                    && let Some(count) = counts.get_mut(&track_name)
                {
                    *count -= 1;
                }
            }
        });
        Self {
            url,
            origin,
            served,
            max_concurrent,
        }
    }

    pub(crate) fn max_concurrent(&self, track_name: &str) -> usize {
        self.max_concurrent
            .lock()
            .unwrap()
            .get(track_name)
            .copied()
            .unwrap_or(0)
    }
}

/// A publisher of `namespace`/`track` with one object `first`, whose first
/// FETCH the session's server task holds before `origin` answers it.
pub(crate) struct GatedFetchPublisher {
    pub(crate) url: String,
    pub(crate) origin: OriginalPublisher,
    /// Fires once the first FETCH arrived and is held.
    pub(crate) fetch_held: oneshot::Receiver<()>,
    /// `Some` refuses the FETCH with that code instead of serving it.
    pub(crate) release_fetch: oneshot::Sender<Option<RequestErrorCode>>,
}

/// Serves `namespace`/`track` from an `OriginalPublisher` holding `first` as
/// its first group, with its first FETCH held until `release_fetch` fires.
pub(crate) async fn gated_fetch_publisher(
    namespace: &str,
    track_name: &str,
    retention: Retention,
    first: OutgoingObject,
) -> GatedFetchPublisher {
    let (endpoint, url) = test_server();
    let origin = OriginalPublisher::default();
    let namespace = parse_namespace_path(namespace);
    let name = TrackName::from(track_name);
    origin
        .ensure_track(&namespace, &name, 0, retention)
        .await
        .unwrap();
    origin.write(&namespace, &name, first).await.unwrap();
    let serving = origin.clone();
    let (held_sender, fetch_held) = oneshot::channel();
    let (release_fetch, release_receiver) = oneshot::channel();
    tokio::spawn(async move {
        let session = accept_session(&endpoint).await;
        let mut held = Some(held_sender);
        let mut release = Some(release_receiver);
        while let Ok(event) = session.receive_event().await {
            match event {
                SessionEvent::Fetch(handler) if held.is_some() => {
                    let _ = held.take().unwrap().send(());
                    let refusal = match release.take() {
                        Some(release) => release.await.ok().flatten(),
                        None => None,
                    };
                    if let Some(code) = refusal {
                        handler
                            .error(code, "refused by the test".into())
                            .await
                            .unwrap();
                    } else {
                        serving.handle(SessionEvent::Fetch(handler)).await;
                    }
                }
                event => {
                    serving.handle(event).await;
                }
            }
        }
    });
    GatedFetchPublisher {
        url,
        origin,
        fetch_held,
        release_fetch,
    }
}

/// A publisher that sends the supplied datagrams after accepting a SUBSCRIBE.
pub(crate) fn datagram_publisher(objects: Vec<moqt::object::Object>) -> String {
    let (endpoint, url) = test_server();
    tokio::spawn(async move {
        let session = accept_session(&endpoint).await;
        let Some(subscription) = first_subscription(&session).await else {
            return;
        };
        let mut sender = session.publisher().create_datagram(&subscription);
        for object in &objects {
            sender.send_object(object).await.unwrap();
        }
        let _ = session.closed().await;
    });
    url
}

/// A publisher that, after accepting a SUBSCRIBE, sends `reset` on a subgroup
/// stream, and once the returned sender fires resets that stream and sends
/// `object` on a subgroup stream it closes.
pub(crate) fn reset_stream_publisher(
    reset: moqt::object::Object,
    object: moqt::object::Object,
) -> (String, tokio::sync::oneshot::Sender<()>) {
    let (proceed_sender, proceed_receiver) = tokio::sync::oneshot::channel();
    let (endpoint, url) = test_server();
    tokio::spawn(async move {
        let session = accept_session(&endpoint).await;
        let Some(subscription) = first_subscription(&session).await else {
            return;
        };
        let factory = session.publisher().create_stream(&subscription);
        let start = |object: &moqt::object::Object| moqt::object::SubgroupStart {
            group_id: object.location.group_id,
            subgroup_id: 0,
            publisher_priority: object.publisher_priority,
            ends_group: false,
        };
        let mut first = factory
            .next(moqt::object::StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(start(&reset))
            .await
            .unwrap();
        first.send_object(&reset).await.unwrap();
        let _ = proceed_receiver.await;
        first
            .reset(moqt::object::DataStreamResetCode::Cancelled)
            .await
            .unwrap();
        let mut second = factory
            .next(moqt::object::StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(start(&object))
            .await
            .unwrap();
        second.send_object(&object).await.unwrap();
        second.close().await.unwrap();
        let _ = session.closed().await;
    });
    (url, proceed_sender)
}
