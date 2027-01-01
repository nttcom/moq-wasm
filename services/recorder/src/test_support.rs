use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::Engine as _;
use broadcast::parse_namespace_path;
use google_cloud::ObjectTokens;
use http_body_util::BodyExt;
use http_server::{HttpServer, error_response, json_response, read_json};
use hyper::{Request, StatusCode as HttpStatus, body::Incoming, header::AUTHORIZATION};
use mediapack::{
    AudioConfig, AudioSample, MediaEvent, Timestamp, VideoSample,
    loc::{self, LocObject},
    mp4, mpegts,
};
use moqt::{
    Endpoint, NATIVE, RequestErrorCode, SessionEvent, TrackName, TrackObject,
    publish::{GroupBoundary, OriginalPublisher, OutgoingObject, Retention},
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
};

use futures_util::stream::BoxStream;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result as StoreResult,
    memory::InMemory, path::Path,
};

use crate::{
    ServeArgs,
    archive_chunks::ChunkWriter,
    archive_reader::{StoredRecording, current_drafts},
    archive_receiver::Event,
    bot_dispatcher_client::BotDispatcherClient,
    bot_recordings::BotRecordings,
    pipeline::capture_timestamp,
    recorder::{BroadcastOptions, Content, RefusedCatalog},
    recording::Layout,
    recordings::Recordings,
    room_state::{RecordingFormat, RoomRecord, RoomState},
    search_index::COLLECTION,
    serve::{self, RecorderApi},
    store::{RecordingKey, RecordingStore},
    upload_task::{scan_fragmented_mp4, write_progressive},
};

const TEST_VERSIONS: &[moqt::Version] = &[moqt::Version::Draft14];

const FIXTURE_TS: &[u8] = include_bytes!("../../../crates/mediapack/fixtures/testsrc.ts");
/// Near the clock, as a recording's capture times are.
static CAPTURE_ORIGIN: LazyLock<Timestamp> =
    LazyLock::new(|| Timestamp::from_millis(crate::state_sync_task::now_ms()));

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
    let muxer = loc::Muxer::new(*CAPTURE_ORIGIN);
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
        publisher_priority: 128,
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

pub(crate) fn room_record(state: RoomState) -> RoomRecord {
    RoomRecord {
        id: "id".to_string(),
        namespace_prefix: "anon/room".to_string(),
        layout: Layout::Combined,
        format: RecordingFormat::Mp4,
        composite: false,
        transcribe: None,
        transcribe_language: "ja".to_string(),
        state,
        members: Vec::new(),
        updated_at_ms: 0,
    }
}

pub(crate) fn room_record_key() -> RecordingKey {
    RecordingKey::new("anon", "id").unwrap()
}

pub(crate) fn unreachable_dispatcher() -> Arc<BotDispatcherClient> {
    Arc::new(BotDispatcherClient::new(
        "http://127.0.0.1:1".to_string(),
        "recorder".to_string(),
        "bot".to_string(),
        Some("key".to_string()),
        None,
    ))
}

pub(crate) type DispatcherCalls = Arc<Mutex<Vec<(String, String, Option<String>, Value)>>>;

const BOT_BINDING_KEY_HEADER: &str = "x-bot-binding-key";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FakeHeartbeatReply {
    Gone,
    Stop(bool),
}

pub(crate) struct FakeBotDispatcher {
    pub(crate) client: Arc<BotDispatcherClient>,
    pub(crate) calls: DispatcherCalls,
    _server: HttpServer,
}

pub(crate) struct FakeBotDispatcherOptions {
    pub(crate) token_ended: bool,
    pub(crate) heartbeats: Vec<FakeHeartbeatReply>,
}

impl Default for FakeBotDispatcherOptions {
    fn default() -> Self {
        Self {
            token_ended: false,
            heartbeats: vec![FakeHeartbeatReply::Gone],
        }
    }
}

pub(crate) async fn fake_bot_dispatcher(
    key: Option<&str>,
    binding_key: Option<&str>,
) -> FakeBotDispatcher {
    fake_bot_dispatcher_with(key, binding_key, FakeBotDispatcherOptions::default()).await
}

pub(crate) async fn fake_bot_dispatcher_with(
    key: Option<&str>,
    binding_key: Option<&str>,
    options: FakeBotDispatcherOptions,
) -> FakeBotDispatcher {
    let calls: DispatcherCalls = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let seen = Arc::clone(&calls);
    let heartbeats = Arc::new(Mutex::new(options.heartbeats));
    let token_ended = options.token_ended;
    let server = HttpServer::run(listener, move |request, _| {
        let path = request.uri().path().to_string();
        let authorization = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let binding_key = request
            .headers()
            .get(BOT_BINDING_KEY_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let seen = Arc::clone(&seen);
        let heartbeats = Arc::clone(&heartbeats);
        async move {
            let body = read_json::<Value, _>(request.into_body())
                .await
                .unwrap_or_default();
            seen.lock()
                .unwrap()
                .push((path.clone(), authorization, binding_key, body));
            if path.ends_with("/heartbeat") {
                let reply = {
                    let mut queue = heartbeats.lock().unwrap();
                    if queue.len() > 1 {
                        queue.remove(0)
                    } else {
                        queue.first().copied().unwrap_or(FakeHeartbeatReply::Gone)
                    }
                };
                match reply {
                    FakeHeartbeatReply::Gone => error_response(HttpStatus::GONE, "ended"),
                    FakeHeartbeatReply::Stop(stop) => {
                        json_response(HttpStatus::OK, &json!({ "stop": stop }))
                    }
                }
            } else if token_ended {
                error_response(HttpStatus::GONE, "ended")
            } else {
                json_response(HttpStatus::OK, &json!({ "token": "jwt" }))
            }
        }
    });
    FakeBotDispatcher {
        client: Arc::new(BotDispatcherClient::new(
            url,
            "recorder".into(),
            "b1".into(),
            key.map(str::to_string),
            binding_key.map(str::to_string),
        )),
        calls,
        _server: server,
    }
}

pub(crate) fn camera_options() -> BroadcastOptions {
    BroadcastOptions {
        content: Content::Camera,
        video_track: None,
        max_video_height: 720,
        audio_track: None,
        layout: Layout::Combined,
        from_cache: false,
        segment_length: None,
        upload: None,
        refused_catalog: RefusedCatalog::Fail,
    }
}

/// Fails `PUT`s under `fail` while `failures` remains, and logs `GET`s.
#[derive(Debug)]
pub(crate) struct FailingStore {
    inner: InMemory,
    fail: Path,
    failures: AtomicUsize,
    puts: AtomicUsize,
    gets: Mutex<Vec<Path>>,
}

impl FailingStore {
    pub(crate) fn new(fail: Path, failures: usize) -> Self {
        Self {
            inner: InMemory::new(),
            fail,
            failures: AtomicUsize::new(failures),
            puts: AtomicUsize::new(0),
            gets: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn puts(&self) -> usize {
        self.puts.load(Ordering::Relaxed)
    }

    pub(crate) fn reset_gets(&self) {
        self.gets.lock().unwrap().clear();
    }

    pub(crate) fn gets_of(&self, key: &Path) -> usize {
        self.gets
            .lock()
            .unwrap()
            .iter()
            .filter(|path| *path == key)
            .count()
    }
}

impl std::fmt::Display for FailingStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "FailingStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for FailingStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> StoreResult<PutResult> {
        self.puts.fetch_add(1, Ordering::Relaxed);
        if location.as_ref().starts_with(self.fail.as_ref())
            && self.failures.load(Ordering::Relaxed) > 0
        {
            self.failures.fetch_sub(1, Ordering::Relaxed);
            return Err(object_store::Error::Generic {
                store: "test",
                source: "completion failed".into(),
            });
        }
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> StoreResult<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> StoreResult<GetResult> {
        self.gets.lock().unwrap().push(location.clone());
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, StoreResult<Path>>,
    ) -> BoxStream<'static, StoreResult<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, StoreResult<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> StoreResult<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> StoreResult<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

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

pub(crate) fn fixture_fmp4_bytes() -> Vec<u8> {
    let mut output = Vec::new();
    mediapack::transmux(
        mediapack::InputFormat::MpegTs,
        mediapack::OutputFormat::Fmp4,
        &mut &FIXTURE_TS[..],
        &mut output,
    )
    .unwrap();
    output
}

pub(crate) fn write_fixture_fmp4(path: &std::path::Path) {
    std::fs::write(path, fixture_fmp4_bytes()).unwrap();
}

pub(crate) async fn write_fixture_progressive(path: &std::path::Path) {
    write_fixture_fmp4(path);
    let plan = scan_fragmented_mp4(path).unwrap();
    let mut source = tokio::fs::File::open(path).await.unwrap();
    let mut output = Vec::new();
    write_progressive(&mut output, &mut source, &plan)
        .await
        .unwrap();
    std::fs::write(path, output).unwrap();
}

pub(crate) fn assert_events_equivalent(left: &[MediaEvent], right: &[MediaEvent]) {
    assert_eq!(left.len(), right.len(), "event counts differ");
    for (index, (left, right)) in left.iter().zip(right).enumerate() {
        match (left, right) {
            (MediaEvent::Streams(left), MediaEvent::Streams(right)) => {
                assert_eq!(left, right, "event {index}")
            }
            (MediaEvent::VideoConfig(left), MediaEvent::VideoConfig(right)) => {
                assert_eq!(left, right, "event {index}")
            }
            (MediaEvent::AudioConfig(left), MediaEvent::AudioConfig(right)) => {
                assert_eq!(left, right, "event {index}")
            }
            (MediaEvent::Video(left), MediaEvent::Video(right)) => {
                assert_eq!(left.data, right.data, "video event {index} data");
                assert_eq!(left.is_keyframe, right.is_keyframe, "video event {index}");
                assert_eq!(left.pts, right.pts, "video event {index} pts");
                assert_eq!(left.dts, right.dts, "video event {index} dts");
            }
            (MediaEvent::Audio(left), MediaEvent::Audio(right)) => {
                assert_eq!(left.data, right.data, "audio event {index} data");
                assert_eq!(left.audio_level, right.audio_level, "audio event {index}");
                assert_eq!(left.pts, right.pts, "audio event {index} pts");
            }
            _ => panic!("event {index} kinds differ: {left:?} vs {right:?}"),
        }
    }
}

pub(crate) type StoredArchive<'a> = Vec<(&'a str, Vec<moqt::object::Object>)>;

pub(crate) async fn stored_recording(
    tracks: StoredArchive<'_>,
) -> (RecordingStore, StoredRecording) {
    stored_room(vec![("anon/room/alice", vec![tracks])]).await
}

pub(crate) async fn stored_room(
    members: Vec<(&str, Vec<StoredArchive<'_>>)>,
) -> (RecordingStore, StoredRecording) {
    let store = RecordingStore::open(&url::Url::parse("memory:///").unwrap()).unwrap();
    let recording = stored_room_in(&store, members).await;
    (store, recording)
}

pub(crate) async fn stored_room_in(
    store: &RecordingStore,
    members: Vec<(&str, Vec<StoredArchive<'_>>)>,
) -> StoredRecording {
    stored_room_at(store, &room_record_key(), "anon/room", members).await
}

pub(crate) async fn stored_room_at(
    store: &RecordingStore,
    key: &RecordingKey,
    room: &str,
    members: Vec<(&str, Vec<StoredArchive<'_>>)>,
) -> StoredRecording {
    let prefix = store.recording_dir(key);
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
        "drafts": current_drafts(),
    });
    store
        .object_store()
        .put(
            &prefix.join("manifest.json"),
            PutPayload::from(manifest.to_string()),
        )
        .await
        .unwrap();
    StoredRecording::open(store, key, room).await.unwrap()
}

/// Rewrites the manifest of a stored MoQ recording to name `drafts`, or none.
pub(crate) async fn set_manifest_drafts(
    store: &RecordingStore,
    key: &RecordingKey,
    drafts: Option<serde_json::Value>,
) {
    let path = store.recording_dir(key).join("manifest.json");
    let stored = store.object_store().get(&path).await.unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&stored.bytes().await.unwrap()).unwrap();
    let fields = manifest.as_object_mut().unwrap();
    match drafts {
        Some(drafts) => fields.insert("drafts".to_string(), drafts),
        None => fields.remove("drafts"),
    };
    store
        .object_store()
        .put(&path, PutPayload::from(manifest.to_string()))
        .await
        .unwrap();
}

/// `archive` with its catalog replaced by one this build cannot parse.
pub(crate) fn with_unreadable_catalog(mut archive: StoredArchive<'_>) -> StoredArchive<'_> {
    assert_eq!(archive[0].0, "catalog");
    archive[0].1 = vec![stored_object(0, 0, "not a catalog")];
    archive
}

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

pub(crate) fn protected_catalog_object(namespace: &str) -> moqt::object::Object {
    use secure_objects::{
        CipherSuite, DerivedTrackKey, FullTrackName, KeyId, KeyUsage, ObjectMetadata, PlainObject,
        TrackBaseKey,
    };

    let track = FullTrackName::new(
        parse_namespace_path(namespace),
        TrackName::from(msf::CATALOG_TRACK_NAME),
    )
    .unwrap();
    let key = TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, &[7; 16]).unwrap();
    let derived = DerivedTrackKey::new(&track, KeyId::new(1), &key, Arc::new(KeyUsage::new()));
    let catalog = serde_json::to_vec(&msf::Catalog::new(Vec::new(), 0)).unwrap();
    let protected = derived
        .protect(
            ObjectMetadata {
                location: moqt::object::Location {
                    group_id: 1,
                    object_id: 0,
                },
                publisher_priority: 0,
            },
            &PlainObject::plain(catalog.into()),
        )
        .unwrap()
        .object;
    let mut object = stored_object(1, 0, protected.payload);
    object.extension_headers = protected.extension_headers;
    object
}

pub(crate) async fn encrypted_catalog_publisher(namespace: &str) -> FakePublisher {
    let publisher = FakePublisher::spawn();
    let catalog = protected_catalog_object(namespace);
    let namespace = parse_namespace_path(namespace);
    let name = TrackName::from(msf::CATALOG_TRACK_NAME);
    publisher
        .origin
        .ensure_track(&namespace, &name, 0, Retention::NewestOnly)
        .await
        .unwrap();
    publisher
        .origin
        .write(
            &namespace,
            &name,
            OutgoingObject {
                group: GroupBoundary::Next,
                extension_headers: catalog.extension_headers,
                payload: catalog.payload,
            },
        )
        .await
        .unwrap();
    publisher
}

pub(crate) fn recorded_object(group_id: u64, timestamp_us: u64) -> moqt::object::Object {
    media_object(group_id, 0, timestamp_us, "frame")
}

pub(crate) fn media_object(
    group_id: u64,
    object_id: u64,
    timestamp_us: u64,
    payload: impl Into<bytes::Bytes>,
) -> moqt::object::Object {
    use mediapack::loc::{LocExtension, TIMESCALE_ID, TIMESTAMP_ID, to_extension_headers};

    let mut object = stored_object(group_id, object_id, payload);
    object.extension_headers = to_extension_headers(&[
        LocExtension::varint(TIMESTAMP_ID, timestamp_us),
        LocExtension::varint(TIMESCALE_ID, 1_000_000),
    ]);
    object
}

/// The media fixture's AAC audio as LOC objects starting at `start_us` on the
/// recording clock, with a catalog listing the audio track.
pub(crate) fn recorded_audio_archive(start_us: u64) -> StoredArchive<'static> {
    let fixture = fixture();
    let config = fixture.audio_config.aac().unwrap();
    let mut audio = loc_track("audio", msf::KnownTrackRole::Audio);
    audio.codec = Some(config.codec_string());
    audio.sample_rate = Some(config.sample_rate);
    audio.channel_config = Some("mono".to_string());
    let init_data = audio
        .set_inline_init_data(base64::engine::general_purpose::STANDARD.encode(config.to_bytes()));
    let mut catalog = msf::Catalog::new(vec![audio], 1);
    catalog.init_data_list = Some(vec![init_data]);
    let audio_objects = fixture
        .events
        .iter()
        .filter_map(|event| match event {
            MediaEvent::Audio(sample) => Some((sample.pts, sample.data.clone())),
            _ => None,
        })
        .enumerate()
        .map(|(index, (pts, data))| media_object(0, index as u64, start_us + pts.micros(), data))
        .collect();
    vec![
        (
            "catalog",
            vec![stored_object(0, 0, serde_json::to_vec(&catalog).unwrap())],
        ),
        ("audio", audio_objects),
    ]
}

/// A catalog track holding more JSON than is read at once.
pub(crate) fn oversized_catalog_archive() -> StoredArchive<'static> {
    let mut catalog = serde_json::to_vec(&msf::Catalog::new(Vec::new(), 0)).unwrap();
    catalog.resize(4 * 1024 * 1024, b' ');
    let objects = (0..3)
        .map(|group| stored_object(group, 0, catalog.clone()))
        .collect();
    vec![("catalog", objects)]
}

/// The media fixture's H.264 video as LOC objects starting at `start_us` on the
/// recording clock, with a catalog listing the video track.
pub(crate) fn recorded_video_archive(start_us: u64) -> StoredArchive<'static> {
    let fixture = fixture();
    let video = loc_track("video", msf::KnownTrackRole::Video);
    let catalog = msf::Catalog::new(vec![video], 1);
    let first_pts = fixture
        .events
        .iter()
        .find_map(|event| match event {
            MediaEvent::Video(sample) => Some(sample.pts),
            _ => None,
        })
        .unwrap_or(Timestamp::ZERO);
    let muxer = loc::Muxer::new(Timestamp::from_micros(start_us));
    let mut objects = Vec::new();
    let mut group_id = 0u64;
    for event in fixture.events {
        let MediaEvent::Video(mut sample) = event else {
            continue;
        };
        sample.pts = sample.pts.saturating_sub(first_pts);
        sample.dts = sample.dts.saturating_sub(first_pts);
        let is_keyframe = sample.is_keyframe;
        let Some(object) = muxer.push(&MediaEvent::Video(sample)) else {
            continue;
        };
        if is_keyframe {
            group_id += 1;
        }
        let mut stored = stored_object(group_id, objects.len() as u64, object.payload);
        stored.extension_headers = loc::to_extension_headers(&object.extensions);
        objects.push(stored);
    }
    vec![
        (
            "catalog",
            vec![stored_object(0, 0, serde_json::to_vec(&catalog).unwrap())],
        ),
        ("video", objects),
    ]
}

/// A participant of a [`FakePublisher`] whose catalog lists one Opus track.
pub(crate) struct AudioParticipant {
    origin: OriginalPublisher,
    namespace: moqt::TrackNamespace,
    catalog: Vec<u8>,
}

impl AudioParticipant {
    pub(crate) async fn publish(publisher: &FakePublisher, namespace: &str) -> Self {
        let mut audio = loc_track("audio", msf::KnownTrackRole::Audio);
        audio.codec = Some("opus".to_string());
        audio.sample_rate = Some(48_000);
        audio.channel_config = Some("2".to_string());
        let participant = Self {
            origin: publisher.origin.clone(),
            namespace: parse_namespace_path(namespace),
            catalog: msf::Catalog::new(vec![audio], 0).to_json(),
        };
        for name in [msf::CATALOG_TRACK_NAME, "audio"] {
            participant
                .origin
                .ensure_track(
                    &participant.namespace,
                    &TrackName::from(name),
                    0,
                    Retention::NewestOnly,
                )
                .await
                .unwrap();
        }
        participant.publish_catalog().await;
        participant
    }

    /// Writes the catalog listing the audio track.
    pub(crate) async fn publish_catalog(&self) {
        self.write_catalog(self.catalog.clone()).await;
    }

    /// Writes a catalog listing no track, while the publisher keeps them.
    pub(crate) async fn unlist_audio(&self) {
        self.write_catalog(msf::Catalog::new(Vec::new(), 0).to_json())
            .await;
    }

    pub(crate) async fn end_catalog(&self) {
        let catalog = TrackName::from(msf::CATALOG_TRACK_NAME);
        self.origin
            .end_track(&self.namespace, &catalog)
            .await
            .unwrap();
    }

    /// Returns once nothing subscribes to the audio.
    pub(crate) async fn audio_released(&self) {
        let track = TrackName::from("audio");
        let mut subscribed = self.origin.subscribed(&self.namespace, &track).await;
        subscribed
            .wait_for(|subscribed| !*subscribed)
            .await
            .unwrap();
    }

    async fn write_catalog(&self, payload: Vec<u8>) {
        let object = OutgoingObject::plain(GroupBoundary::Next, payload.into());
        self.origin
            .write(
                &self.namespace,
                &TrackName::from(msf::CATALOG_TRACK_NAME),
                object,
            )
            .await
            .unwrap();
    }

    /// Writes a catalog `msf::Catalog::parse` refuses.
    pub(crate) async fn refuse_catalog(&self) {
        self.write_catalog(br#"{"version":"draft-03"}"#.to_vec())
            .await;
    }

    /// Writes one group per 20 ms frame, once the audio is subscribed.
    pub(crate) async fn write_audio(&self, groups: std::ops::Range<u64>) {
        let track = TrackName::from("audio");
        let mut subscribed = self.origin.subscribed(&self.namespace, &track).await;
        subscribed.wait_for(|subscribed| *subscribed).await.unwrap();
        for group in groups {
            let object = opus_object(group, 0, 1_000_000 + group * 20_000);
            let object = OutgoingObject {
                group: GroupBoundary::Next,
                extension_headers: object.extension_headers,
                payload: object.payload,
            };
            self.origin
                .write(&self.namespace, &track, object)
                .await
                .unwrap();
        }
    }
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

pub(crate) async fn recorded_meeting(documents: Vec<serde_json::Value>) -> StoredRecording {
    recorded_meeting_with_store(documents).await.1
}

pub(crate) async fn recorded_meeting_with_store(
    documents: Vec<serde_json::Value>,
) -> (RecordingStore, StoredRecording) {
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
    stored_room(vec![
        ("anon/room/alice", vec![session(0, true), session(10, true)]),
        ("anon/room/bob", vec![session(0, false)]),
        (
            "anon/room/bots/transcriber",
            vec![vec![("transcript", transcript)]],
        ),
    ])
    .await
}

pub(crate) fn transcript_record(m_ms: u64, speaker: &str) -> serde_json::Value {
    serde_json::json!({ "M": m_ms, "data": { "speaker": speaker, "text": format!("{speaker} at {m_ms}") } })
}

pub(crate) const TEMPORARY_APPS_URL: &str = "http://temporary-apps.invalid";

pub(crate) fn recordings(max_replays: usize) -> Recordings {
    let store_url = url::Url::parse("memory:///").unwrap();
    serve::recordings(
        &serve_args(max_replays, None),
        RecordingStore::open(&store_url).unwrap(),
    )
    .unwrap()
}

/// The recording API of `args` on a directory store. Each follow-up job is a
/// script writing its arguments to `<job>.args` in `dir`; until `install` puts
/// a script there, launching it fails.
pub(crate) struct BotApi {
    pub(crate) dir: std::path::PathBuf,
    pub(crate) store: RecordingStore,
    pub(crate) store_url: url::Url,
    /// The listener of the routes `recorder bot` calls.
    pub(crate) url: String,
    pub(crate) public_url: String,
    pub(crate) bots: Arc<BotRecordings>,
    pub(crate) server: Option<RecorderApi>,
}

/// The origin whose pages the `BotApi` allows.
pub(crate) const ALLOWED_ORIGIN: &str = "https://page.example";

impl BotApi {
    pub(crate) async fn run(args: ServeArgs) -> Self {
        Self::with_tokens(args, None).await
    }

    /// The API handing out storage tokens from `tokens`, over a directory
    /// store.
    pub(crate) async fn with_tokens(mut args: ServeArgs, tokens: Option<ObjectTokens>) -> Self {
        let dir = scratch_dir();
        let store_url = url::Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        args.store = store_url.clone();
        args.allowed_origins = vec![ALLOWED_ORIGIN.to_string()];
        let follow_ups = serve::follow_ups(&args, store.clone())
            .unwrap()
            .with_programs(
                dir.join("composite.sh"),
                dir.join("transcribe.sh"),
                dir.join("index-visual.sh"),
            );
        let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public_url = format!("http://{}", public.local_addr().unwrap());
        let url = format!("http://{}", bot.local_addr().unwrap());
        let bot = Some((bot, follow_ups, tokens));
        let recordings = serve::recordings(&args, store.clone()).unwrap();
        let server = RecorderApi::run(args, recordings, store.clone(), None, public, bot);
        let bots = Arc::clone(&server.bot.as_ref().unwrap().1);
        Self {
            dir,
            store,
            store_url,
            url,
            public_url,
            bots,
            server: Some(server),
        }
    }

    #[cfg(unix)]
    pub(crate) fn install(&self, job: &str) {
        use std::os::unix::fs::PermissionsExt;

        let script = self.dir.join(format!("{job}.sh"));
        let args = self.dir.join(format!("{job}.args"));
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{args}.tmp\" && mv \"{args}.tmp\" \"{args}\"\n",
            args = args.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub(crate) fn uninstall(&self, job: &str) {
        std::fs::remove_file(self.dir.join(format!("{job}.sh"))).unwrap();
    }

    /// The arguments `job` was started with, once it has written them.
    pub(crate) async fn started(&self, job: &str) -> Vec<String> {
        let path = self.dir.join(format!("{job}.args"));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(&path).await {
                    return text.lines().map(str::to_string).collect();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{job} was not started"))
    }
}

impl Drop for BotApi {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn recordings_with_store(store: RecordingStore) -> Recordings {
    serve::recordings(&serve_args(1, None), store).unwrap()
}

/// Recordings that verify tokens at `vts_url` and hold one finished
/// recording, `id` in `anon/room`.
pub(crate) async fn authorized_recordings(vts_url: &str) -> Recordings {
    let store = RecordingStore::open(&url::Url::parse("memory:///").unwrap()).unwrap();
    store
        .write_state(&room_record(RoomState::Finished))
        .await
        .unwrap();
    serve::recordings(&serve_args(1, Some(vts_url.to_string())), store).unwrap()
}

pub(crate) fn serve_args(max_replays: usize, auth_vts_url: Option<String>) -> ServeArgs {
    ServeArgs {
        listen: "127.0.0.1:0".parse().unwrap(),
        allowed_origins: Vec::new(),
        insecure_skip_auth: auth_vts_url.is_none(),
        auth_vts_url,
        max_replays,
        max_replays_per_app: None,
        temporary_apps_url: Some(TEMPORARY_APPS_URL.to_string()),
        store: url::Url::parse("memory:///").unwrap(),
        relay: "moqt://127.0.0.1:1".to_string(),
        insecure_skip_tls_verify: false,
        search: crate::SearchArgs {
            search_qdrant_url: None,
            search_embedding_url: None,
            search_qdrant_api_key: None,
        },
        search_retention_days: 30,
        bot_listen: None,
        launcher: crate::LauncherKind::Local,
        composite_job: None,
        transcribe_job: None,
        visual_index_job: None,
        asr_url: None,
        asr_identity_token: false,
        work_dir: std::path::PathBuf::from("out"),
    }
}

fn test_server() -> (Endpoint<NATIVE>, String) {
    test_server_for(TEST_VERSIONS)
}

fn test_server_for(versions: &[moqt::Version]) -> (Endpoint<NATIVE>, String) {
    let CertificateFiles {
        cert_path,
        key_path,
    } = write_self_signed_cert(&scratch_dir(), &["localhost", "127.0.0.1"]).unwrap();
    let endpoint = Endpoint::<NATIVE>::create_server(&ServerConfig {
        port: 0,
        cert_path,
        key_path,
        keep_alive_interval_sec: 5,
        versions: versions.to_vec(),
        max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        connection_receive_window: moqt::DEFAULT_CONNECTION_RECEIVE_WINDOW,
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

pub(crate) struct NamespaceAcceptingRelay {
    pub(crate) url: String,
    pub(crate) requests: Arc<Mutex<Vec<&'static str>>>,
}

pub(crate) async fn namespace_accepting_relay() -> NamespaceAcceptingRelay {
    let (endpoint, url) = test_server();
    let requests: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let session = accept_session(&endpoint).await;
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                while let Ok(event) = session.receive_event().await {
                    match event {
                        SessionEvent::SubscribeNameSpace(handler) => {
                            seen.lock().unwrap().push("SUBSCRIBE_NAMESPACE");
                            handler.ok().await.unwrap();
                        }
                        SessionEvent::PublishNamespace(handler) => {
                            seen.lock().unwrap().push("PUBLISH_NAMESPACE");
                            handler.ok().await.unwrap();
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    NamespaceAcceptingRelay { url, requests }
}

async fn first_subscription(session: &moqt::Session) -> Option<moqt::Subscription> {
    while let Ok(event) = session.receive_event().await {
        if let SessionEvent::Subscribe(handler) = event {
            let alias = handler
                .ok(Duration::ZERO, moqt::object::ContentExists::False)
                .await
                .unwrap();
            return Some(handler.into_subscription(alias));
        }
    }
    None
}

pub(crate) struct FakePublisher {
    pub(crate) url: String,
    pub(crate) origin: OriginalPublisher,
    pub(crate) served: mpsc::UnboundedReceiver<String>,
    max_concurrent: Arc<Mutex<HashMap<String, usize>>>,
}

pub(crate) struct ConnectedSessions {
    pub(crate) client: crate::relay::RelayConnection,
    pub(crate) server: std::sync::Arc<moqt::Session>,
    _endpoint: Endpoint<NATIVE>,
}

pub(crate) async fn connected_sessions() -> ConnectedSessions {
    connected_sessions_for(TEST_VERSIONS).await
}

pub(crate) async fn connected_sessions_for(versions: &[moqt::Version]) -> ConnectedSessions {
    let (endpoint, url) = test_server_for(versions);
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
        Self::spawn_room(&[])
    }

    /// A relay of a room `participants` are in: it announces them to whoever
    /// subscribes to the room's namespaces.
    pub(crate) fn spawn_room(participants: &[&str]) -> Self {
        let participants: Vec<moqt::TrackNamespace> = participants
            .iter()
            .map(|participant| parse_namespace_path(participant))
            .collect();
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
                let event = match event {
                    SessionEvent::SubscribeNameSpace(handler) if !participants.is_empty() => {
                        handler.ok().await.unwrap();
                        // Its OK only comes after the peer's own requests were answered here.
                        let publisher = session.publisher();
                        let participants = participants.clone();
                        tokio::spawn(async move {
                            for participant in participants {
                                publisher.publish_namespace(participant).await.unwrap();
                            }
                        });
                        continue;
                    }
                    SessionEvent::PublishNamespace(handler) if !participants.is_empty() => {
                        handler.ok().await.unwrap();
                        continue;
                    }
                    event => event,
                };
                let remaining = serving.handle(event).await;
                if let Some((request_id, Some(track_name))) = subscribe {
                    let served = remaining.is_none();
                    // As a publisher answers for a track it does not have.
                    if let Some(SessionEvent::Subscribe(handler)) = remaining {
                        handler
                            .error(RequestErrorCode::TrackDoesNotExist, "no such track".into())
                            .await
                            .unwrap();
                    }
                    if served {
                        active.insert(request_id, track_name.clone());
                        let count = counts.entry(track_name.clone()).or_default();
                        *count += 1;
                        let mut max = counted.lock().unwrap();
                        let most: &mut usize = max.entry(track_name.clone()).or_default();
                        *most = (*most).max(*count);
                    }
                    let _ = served_sender.send(track_name);
                    continue;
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

pub(crate) struct GatedFetchPublisher {
    pub(crate) url: String,
    pub(crate) origin: OriginalPublisher,
    pub(crate) fetch_held: oneshot::Receiver<()>,
    /// `Some` refuses the FETCH with that code instead of serving it.
    pub(crate) release_fetch: oneshot::Sender<Option<RequestErrorCode>>,
}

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
            first_object: false,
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

#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    pub(crate) method: String,
    pub(crate) uri: String,
    pub(crate) authorization: Option<String>,
    pub(crate) api_key: Option<String>,
    pub(crate) body: Value,
}

type GroupResponses = Arc<Mutex<VecDeque<(HttpStatus, Value)>>>;

type EmbeddingResponses = Arc<Mutex<VecDeque<(HttpStatus, Option<u64>)>>>;

pub(crate) struct FakeSearchServer {
    pub(crate) url: String,
    pub(crate) requests: Arc<Mutex<Vec<Recorded>>>,
    group_responses: GroupResponses,
    fail_deletes: Arc<Mutex<usize>>,
    fail_embeddings_after: Arc<Mutex<Option<usize>>>,
    embedding_responses: EmbeddingResponses,
    health_status: Arc<Mutex<HttpStatus>>,
    request_count: watch::Sender<usize>,
    embedding_requests: watch::Sender<usize>,
    embedding_gate: Arc<Mutex<Option<watch::Receiver<bool>>>>,
    _server: HttpServer,
}

impl FakeSearchServer {
    pub(crate) fn set_groups(&self, groups: Value) {
        self.answer_groups(200, groups);
    }

    /// Queues the answer to one group query. A query with none queued finds no
    /// group.
    pub(crate) fn answer_groups(&self, status: u16, groups: Value) {
        self.group_responses.lock().unwrap().push_back((
            HttpStatus::from_u16(status).unwrap(),
            json!({"result": {"groups": groups}}),
        ));
    }

    pub(crate) fn set_health_status(&self, status: u16) {
        *self.health_status.lock().unwrap() = HttpStatus::from_u16(status).unwrap();
    }

    pub(crate) fn fail_next_deletes(&self, count: usize) {
        *self.fail_deletes.lock().unwrap() = count;
    }

    pub(crate) fn fail_embeddings_after(&self, successes: usize) {
        *self.fail_embeddings_after.lock().unwrap() = Some(successes);
    }

    pub(crate) fn script_embeddings(&self, responses: Vec<(u16, Option<u64>)>) {
        let mut queue = self.embedding_responses.lock().unwrap();
        queue.extend(responses.into_iter().map(|(status, retry_after)| {
            (
                HttpStatus::from_u16(status).expect("valid HTTP status"),
                retry_after,
            )
        }));
    }

    pub(crate) async fn wait_for_requests(&self, count: usize) {
        let mut receiver = self.request_count.subscribe();
        receiver
            .wait_for(|len| *len >= count)
            .await
            .expect("the fake server stays alive");
    }

    pub(crate) async fn wait_for_embedding_requests(&self, count: usize) {
        let mut receiver = self.embedding_requests.subscribe();
        receiver
            .wait_for(|len| *len >= count)
            .await
            .expect("the fake server stays alive");
    }

    pub(crate) fn hold_embeddings(&self) -> watch::Sender<bool> {
        let (sender, receiver) = watch::channel(false);
        *self.embedding_gate.lock().unwrap() = Some(receiver);
        sender
    }
}

pub(crate) async fn fake_search_server(dimensions: usize) -> FakeSearchServer {
    fake_search_server_with(dimensions, false).await
}

pub(crate) async fn fake_search_server_with(
    dimensions: usize,
    conflict_on_create: bool,
) -> FakeSearchServer {
    fake_search_server_with_flags(dimensions, conflict_on_create, false).await
}

pub(crate) async fn missing_collection_server(dimensions: usize) -> FakeSearchServer {
    fake_search_server_with_flags(dimensions, false, true).await
}

async fn fake_search_server_with_flags(
    dimensions: usize,
    conflict_on_create: bool,
    missing: bool,
) -> FakeSearchServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests: Arc<Mutex<Vec<Recorded>>> = Arc::default();
    let exists = Arc::new(Mutex::new(false));
    let group_responses: GroupResponses = Arc::default();
    let fail_deletes = Arc::new(Mutex::new(0usize));
    let fail_embeddings_after = Arc::new(Mutex::new(None));
    let embedding_responses: EmbeddingResponses = Arc::default();
    let health_status = Arc::new(Mutex::new(HttpStatus::OK));
    let (request_count, _) = watch::channel(0usize);
    let (embedding_requests, _) = watch::channel(0usize);
    let embedding_gate: Arc<Mutex<Option<watch::Receiver<bool>>>> = Arc::default();
    let recorded = Arc::clone(&requests);
    let exists_in_handler = Arc::clone(&exists);
    let group_responses_in_handler = Arc::clone(&group_responses);
    let fail_deletes_in_handler = Arc::clone(&fail_deletes);
    let fail_embeddings_after_in_handler = Arc::clone(&fail_embeddings_after);
    let embedding_responses_in_handler = Arc::clone(&embedding_responses);
    let health_status_in_handler = Arc::clone(&health_status);
    let request_count_in_handler = request_count.clone();
    let embedding_requests_in_handler = embedding_requests.clone();
    let embedding_gate_in_handler = Arc::clone(&embedding_gate);
    let server = HttpServer::run(listener, move |request: Request<Incoming>, _peer| {
        let recorded = Arc::clone(&recorded);
        let exists = Arc::clone(&exists_in_handler);
        let group_responses = Arc::clone(&group_responses_in_handler);
        let fail_deletes = Arc::clone(&fail_deletes_in_handler);
        let fail_embeddings_after = Arc::clone(&fail_embeddings_after_in_handler);
        let embedding_responses = Arc::clone(&embedding_responses_in_handler);
        let health_status = Arc::clone(&health_status_in_handler);
        let request_count = request_count_in_handler.clone();
        let embedding_requests = embedding_requests_in_handler.clone();
        let embedding_gate = Arc::clone(&embedding_gate_in_handler);
        async move {
            let (parts, body) = request.into_parts();
            let bytes = body
                .collect()
                .await
                .map(|collected| collected.to_bytes())
                .unwrap_or_default();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let method = parts.method.to_string();
            let uri = parts.uri.to_string();
            let authorization = parts
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let api_key = parts
                .headers
                .get("api-key")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            recorded.lock().unwrap().push(Recorded {
                method: method.clone(),
                uri: uri.clone(),
                authorization,
                api_key,
                body: body.clone(),
            });
            let count = recorded.lock().unwrap().len();
            request_count.send_replace(count);
            if uri == "/health" {
                let status = *health_status.lock().unwrap();
                return json_response(status, &json!({"status": "ok"}));
            }
            if uri == "/v1/embeddings" {
                embedding_requests.send_modify(|count| *count += 1);
                let gate = embedding_gate.lock().unwrap().clone();
                if let Some(mut gate) = gate {
                    while !*gate.borrow() && gate.changed().await.is_ok() {}
                }
                let scripted = embedding_responses.lock().unwrap().pop_front();
                if let Some((status, retry_after)) = scripted {
                    let mut response =
                        json_response(status, &json!({"status": {"error": "scripted"}}));
                    if let Some(seconds) = retry_after {
                        response.headers_mut().insert(
                            hyper::header::RETRY_AFTER,
                            seconds.to_string().parse().unwrap(),
                        );
                    }
                    return response;
                }
                let mut allowed = fail_embeddings_after.lock().unwrap();
                if let Some(remaining) = *allowed {
                    if remaining == 0 {
                        return json_response(
                            HttpStatus::INTERNAL_SERVER_ERROR,
                            &json!({"status": {"error": "failed"}}),
                        );
                    }
                    *allowed = Some(remaining - 1);
                }
                drop(allowed);
                let inputs = body["input"].as_array().cloned().unwrap_or_default();
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(index, _)| {
                        json!({
                            "index": index,
                            "embedding": vec![index as f32; dimensions],
                        })
                    })
                    .collect();
                return json_response(HttpStatus::OK, &json!({"data": data}));
            }
            if missing {
                return json_response(
                    HttpStatus::NOT_FOUND,
                    &json!({"status": {"error": "not found"}}),
                );
            }
            let collection = format!("/collections/{COLLECTION}");
            if uri == format!("{collection}/points/delete?wait=true") {
                let mut remaining = fail_deletes.lock().unwrap();
                if *remaining > 0 {
                    *remaining -= 1;
                    return json_response(
                        HttpStatus::INTERNAL_SERVER_ERROR,
                        &json!({"status": {"error": "failed"}}),
                    );
                }
            }
            if uri == collection {
                return match method.as_str() {
                    "GET" => {
                        if *exists.lock().unwrap() {
                            json_response(HttpStatus::OK, &json!({"result": {}}))
                        } else {
                            json_response(
                                HttpStatus::NOT_FOUND,
                                &json!({"status": {"error": "not found"}}),
                            )
                        }
                    }
                    "PUT" => {
                        *exists.lock().unwrap() = true;
                        if conflict_on_create {
                            json_response(
                                HttpStatus::CONFLICT,
                                &json!({"status": {"error": "already exists"}}),
                            )
                        } else {
                            json_response(HttpStatus::OK, &json!({"result": true}))
                        }
                    }
                    _ => json_response(HttpStatus::BAD_REQUEST, &json!({})),
                };
            }
            if uri == format!("{collection}/points/query/groups") {
                let (status, body) = group_responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| (HttpStatus::OK, json!({"result": {"groups": []}})));
                return json_response(status, &body);
            }
            json_response(HttpStatus::OK, &json!({"result": {"status": "ok"}}))
        }
    });
    FakeSearchServer {
        url,
        requests,
        group_responses,
        fail_deletes,
        fail_embeddings_after,
        embedding_responses,
        health_status,
        request_count,
        embedding_requests,
        embedding_gate,
        _server: server,
    }
}

pub(crate) fn search_index(server: &FakeSearchServer) -> crate::search_index::SearchIndex {
    crate::search_index::SearchIndex::new(
        url::Url::parse(&server.url).unwrap(),
        url::Url::parse(&server.url).unwrap(),
        Some("testkey".to_string()),
    )
    .unwrap()
}

#[derive(Default)]
pub(crate) struct LogFields(pub(crate) HashMap<&'static str, String>);

impl tracing::field::Visit for LogFields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name(), value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

/// The message and `recording_id` of an `ERROR` log.
type ErrorLog = (String, Option<String>);

/// Every `ERROR` log while the guard lives.
#[derive(Clone, Default)]
pub(crate) struct ErrorLogs(Arc<Mutex<Vec<ErrorLog>>>);

impl ErrorLogs {
    pub(crate) fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::prelude::*;

        let logs = Self::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());
        (logs, telemetry_otlp::testing::set_default(subscriber))
    }

    pub(crate) fn take(&self) -> Vec<ErrorLog> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ErrorLogs {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::ERROR {
            let mut fields = LogFields::default();
            event.record(&mut fields);
            self.0.lock().unwrap().push((
                fields.0.remove("message").unwrap_or_default(),
                fields.0.remove("recording_id"),
            ));
        }
    }
}
