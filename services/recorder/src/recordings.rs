use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use auth_token::{AppLimit, AuthorizeError, TEMPORARY_APP_ID_PREFIX, VtsClient};
use futures_util::{StreamExt, TryStreamExt, future, stream};
use hyper::HeaderMap;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OnceCell};

use crate::{
    api_auth::{self, Viewer},
    archive_reader::{OpenError, StoredRecording},
    recording::Layout,
    relay::ServiceToken,
    replay::{RENEW_AFTER, ReplayLease, ReplayTask},
    room_state::{JobState, MemberStatus, RecordingFormat, RoomRecord, RoomState},
    state_sync_task::{HEARTBEAT_INTERVAL, now_ms},
    store::{RecordingKey, RecordingStore},
    token_renewal::TokenRenewal,
};

const STALE_AFTER: Duration = HEARTBEAT_INTERVAL.saturating_mul(3);
const FILE_URL_LIFETIME: Duration = Duration::from_secs(15 * 60);
const MAX_APP_RECORDINGS: usize = 100;
/// Recordings read from the store at the same time for one list.
const LISTED_AT_ONCE: usize = 16;

#[derive(Debug)]
pub(crate) enum PublishRejection {
    NotReady,
    NotMoq,
    UnsupportedDraft(OpenError),
    Capacity,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for PublishRejection {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl From<OpenError> for PublishRejection {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::Other(error) => Self::Internal(error),
            unsupported => Self::UnsupportedDraft(unsupported),
        }
    }
}

pub(crate) struct Replay {
    pub(crate) description: Value,
    pub(crate) lease: ReplayLease,
}

pub(crate) struct ReplayConfig {
    pub(crate) relay: String,
    pub(crate) verify_certificate: bool,
    /// `--max-replays` and `--max-replays-per-app`.
    pub(crate) replay_limit: AppLimit,
    /// Service that renews the token of a temporary app's room.
    pub(crate) temporary_apps_url: Option<String>,
}

pub(crate) struct Recordings {
    store: RecordingStore,
    vts: Option<VtsClient>,
    replay_config: ReplayConfig,
    replays: Mutex<HashMap<RecordingKey, Arc<OnceCell<ReplayTask>>>>,
}

impl Recordings {
    /// Accepts every request without a token check when `vts` is `None`.
    pub(crate) fn new(
        store: RecordingStore,
        vts: Option<VtsClient>,
        replay_config: ReplayConfig,
    ) -> Self {
        Self {
            store,
            vts,
            replay_config,
            replays: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn authorize(
        &self,
        headers: &HeaderMap,
        namespace: &str,
    ) -> Result<(), AuthorizeError> {
        if self.viewer(headers).await?.may_view(namespace) {
            Ok(())
        } else {
            Err(AuthorizeError::Forbidden)
        }
    }

    pub(crate) async fn viewer(&self, headers: &HeaderMap) -> Result<Viewer, AuthorizeError> {
        api_auth::viewer(headers, self.vts.as_ref()).await
    }

    pub(crate) async fn namespace(&self, key: &RecordingKey) -> Result<Option<String>> {
        Ok(self
            .store
            .read_state(key)
            .await?
            .map(|record| record.namespace_prefix))
    }

    pub(crate) async fn publish(
        &self,
        key: &RecordingKey,
        bearer: Option<&str>,
    ) -> Result<Option<Replay>, PublishRejection> {
        let Some(record) = self.store.read_state(key).await? else {
            return Ok(None);
        };
        if record.state != RoomState::Finished {
            return Err(PublishRejection::NotReady);
        }
        if record.format != RecordingFormat::Moq {
            return Err(PublishRejection::NotMoq);
        }
        let token = self.service_token(&record.namespace_prefix, bearer);
        loop {
            let cell = {
                let mut replays = self.replays.lock().await;
                replays.retain(|_, cell| cell.get().is_none_or(ReplayTask::is_active));
                if !replays.contains_key(key)
                    && self
                        .replay_config
                        .replay_limit
                        .is_full(key.app(), replays.keys().map(RecordingKey::app))
                {
                    return Err(PublishRejection::Capacity);
                }
                Arc::clone(replays.entry(key.clone()).or_default())
            };
            let mut first_lease = None;
            let replay = cell
                .get_or_try_init(|| async {
                    let archive =
                        StoredRecording::open(&self.store, key, &record.namespace_prefix).await?;
                    let (replay, lease) = ReplayTask::run(
                        archive,
                        &self.replay_config.relay,
                        self.replay_config.verify_certificate,
                        &token,
                    )
                    .await?;
                    first_lease = Some(lease);
                    Ok::<_, PublishRejection>(replay)
                })
                .await;
            let (lease, started_at_ms) = match replay {
                Ok(replay) => (
                    first_lease.or_else(|| replay.lease()),
                    replay.started_at_ms(),
                ),
                Err(error) => {
                    self.forget_replay(key, &cell).await;
                    return Err(error);
                }
            };
            let Some(lease) = lease else {
                self.forget_replay(key, &cell).await;
                continue;
            };
            let description = json!({
                "namespace_prefix": format!("{}/recordings/{}", record.namespace_prefix, key.id()),
                "renew_after_seconds": RENEW_AFTER.as_secs(),
                "started_at_ms": started_at_ms,
            });
            return Ok(Some(Replay { description, lease }));
        }
    }

    async fn forget_replay(&self, key: &RecordingKey, cell: &Arc<OnceCell<ReplayTask>>) {
        let mut replays = self.replays.lock().await;
        if replays
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, cell))
        {
            replays.remove(key);
        }
    }

    pub(crate) async fn get(&self, key: &RecordingKey) -> Result<Option<Value>> {
        match self.store.read_state(key).await? {
            Some(record) => Ok(Some(self.view(key, record).await?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn list(&self, namespace_prefix: &str) -> Result<Value> {
        let keys = self.store.room_recordings(namespace_prefix).await?;
        let recordings: Vec<Value> = stream::iter(keys)
            .map(|key| async move { self.get(&key).await })
            .buffered(LISTED_AT_ONCE)
            .try_filter_map(future::ok)
            .try_collect()
            .await?;
        Ok(json!({ "recordings": recordings }))
    }

    pub(crate) async fn app_recordings(&self, app_id: &str) -> Result<Value> {
        let keys = self.store.app_recordings(app_id).await?;
        let recordings: Vec<Value> = stream::iter(keys)
            .map(|key| async move { self.listed(&key).await })
            .buffered(LISTED_AT_ONCE)
            .try_filter_map(future::ok)
            .take(MAX_APP_RECORDINGS)
            .try_collect()
            .await?;
        Ok(json!({ "recordings": recordings }))
    }

    /// `None` for a recording without a stored state.
    async fn listed(&self, key: &RecordingKey) -> Result<Option<Value>> {
        let Some(record) = self.store.read_state(key).await? else {
            return Ok(None);
        };
        let recording_files = self.store.recording_files(key, record.format).await?;
        let files: Vec<Value> = recording_files
            .files
            .into_iter()
            .map(|file| json!({ "name": file.name, "size_bytes": file.size_bytes }))
            .collect();
        let mut view = self.view(key, record).await?;
        view["files"] = Value::Array(files);
        view["cover_frame"] = json!(recording_files.cover_frame);
        Ok(Some(view))
    }

    pub(crate) async fn file_url(&self, key: &RecordingKey, name: &str) -> Result<Option<Value>> {
        let url = self.store.file_url(key, name, FILE_URL_LIFETIME).await?;
        Ok(url.map(|url| json!({ "url": url.as_str() })))
    }

    pub(crate) async fn transcript(&self, key: &RecordingKey) -> Result<Option<Value>> {
        Ok(self
            .store
            .read_transcript(key)
            .await?
            .map(serde_json::to_value)
            .transpose()?)
    }

    pub(crate) async fn frame(
        &self,
        key: &RecordingKey,
        name: &str,
    ) -> Result<Option<bytes::Bytes>> {
        self.store.read_frame(key, name).await
    }

    fn service_token(&self, namespace_prefix: &str, bearer: Option<&str>) -> ServiceToken {
        let temporary = namespace_prefix.starts_with(TEMPORARY_APP_ID_PREFIX);
        ServiceToken {
            token: bearer.map(str::to_string),
            renewal: self
                .replay_config
                .temporary_apps_url
                .clone()
                .filter(|_| temporary && bearer.is_some())
                .map(TokenRenewal::Issuer),
        }
    }

    async fn view(&self, key: &RecordingKey, record: RoomRecord) -> Result<Value> {
        let state = effective_state(&record, now_ms());
        let failed = matches!(state, RoomState::Failed(_));
        let composite = if record.composite {
            Some(match self.store.read_composite(key).await? {
                Some(composite) => composite,
                None if failed => JobState::Skipped("the recording failed".to_string()),
                None => JobState::Waiting,
            })
        } else {
            None
        };
        let transcript = self.store.read_transcript_state(key).await?;
        Ok(serde_json::to_value(RecordingView {
            requested_at_ms: minted_ms(&record.id),
            id: record.id,
            namespace_prefix: record.namespace_prefix,
            layout: record.layout,
            format: record.format,
            state,
            members: record.members,
            composite,
            transcript,
        })?)
    }
}

#[derive(Serialize)]
struct RecordingView {
    id: String,
    requested_at_ms: Option<u64>,
    namespace_prefix: String,
    layout: Layout,
    format: RecordingFormat,
    #[serde(flatten)]
    state: RoomState,
    members: Vec<MemberStatus>,
    composite: Option<JobState>,
    transcript: Option<JobState>,
}

fn effective_state(record: &RoomRecord, now_ms: u64) -> RoomState {
    let silent_ms = now_ms.saturating_sub(record.updated_at_ms);
    if record.state.is_active() && silent_ms > STALE_AFTER.as_millis() as u64 {
        RoomState::Failed("the recording job stopped".to_string())
    } else {
        record.state.clone()
    }
}

pub(crate) fn recording_id() -> String {
    let random = RandomState::new().hash_one(now_ms()) & 0xff_ffff;
    format!("{}-{random:06x}", now_ms())
}

fn minted_ms(id: &str) -> Option<u64> {
    id.split('-').next().and_then(|ms| ms.parse().ok())
}

#[cfg(test)]
mod tests {
    use object_store::{
        ObjectStoreExt, PutPayload,
        memory::InMemory,
        throttle::{ThrottleConfig, ThrottledStore},
    };

    use super::*;
    use crate::{
        serve,
        test_support::{
            TEMPORARY_APPS_URL, namespace_accepting_relay, recordings, recordings_with_store,
            room_record, serve_args, stored_object, stored_room_at,
        },
    };

    async fn finished_recording(recordings: &Recordings, app: &str, id: &str) -> RecordingKey {
        let room = format!("{app}/room");
        let record = RoomRecord {
            id: id.to_string(),
            namespace_prefix: room.clone(),
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Finished)
        };
        recordings.store.write_state(&record).await.unwrap();
        let key = RecordingKey::in_room(&room, id).unwrap();
        let video = vec![("video", vec![stored_object(0, 0, "frame")])];
        let member = format!("{room}/alice");
        stored_room_at(&recordings.store, &key, &room, vec![(&member, vec![video])]).await;
        key
    }

    async fn replaying_recordings(max_replays_per_app: Option<usize>) -> Recordings {
        let mut args = serve_args(2, None);
        args.relay = namespace_accepting_relay().await.url;
        args.insecure_skip_tls_verify = true;
        args.max_replays_per_app = max_replays_per_app;
        let store = RecordingStore::open(&args.store).unwrap();
        serve::recordings(&args, store).unwrap()
    }

    #[tokio::test]
    async fn one_app_cannot_take_every_replay_slot() {
        // Arrange: 2 slots, so 1 for each app, and one of `anon` is playing
        let recordings = replaying_recordings(None).await;
        let playing = finished_recording(&recordings, "anon", "1").await;
        let same_app = finished_recording(&recordings, "anon", "2").await;
        let other_app = finished_recording(&recordings, "other", "3").await;
        let _first = recordings.publish(&playing, None).await.unwrap().unwrap();

        // Act
        let refused = recordings.publish(&same_app, None).await;
        let _joined = recordings.publish(&playing, None).await.unwrap().unwrap();
        let other = recordings.publish(&other_app, None).await;

        // Assert
        assert!(matches!(refused, Err(PublishRejection::Capacity)));
        assert!(matches!(other, Ok(Some(_))));
    }

    #[tokio::test]
    async fn temporary_apps_cannot_take_every_replay_slot_together() {
        // Arrange: 2 slots, so 1 for all temporary apps
        let recordings = replaying_recordings(None).await;
        let playing = finished_recording(&recordings, "temp-1", "1").await;
        let other_temporary = finished_recording(&recordings, "temp-2", "2").await;
        let registered = finished_recording(&recordings, "app", "3").await;
        let _first = recordings.publish(&playing, None).await.unwrap().unwrap();

        // Act
        let refused = recordings.publish(&other_temporary, None).await;
        let other = recordings.publish(&registered, None).await;

        // Assert
        assert!(matches!(refused, Err(PublishRejection::Capacity)));
        assert!(matches!(other, Ok(Some(_))));
    }

    #[tokio::test]
    async fn the_per_app_replay_limit_can_be_raised() {
        // Arrange
        let recordings = replaying_recordings(Some(2)).await;
        let first = finished_recording(&recordings, "anon", "1").await;
        let second = finished_recording(&recordings, "anon", "2").await;
        let _first = recordings.publish(&first, None).await.unwrap().unwrap();

        // Act
        let published = recordings.publish(&second, None).await;

        // Assert
        assert!(matches!(published, Ok(Some(_))));
    }

    #[tokio::test]
    async fn refuses_to_replay_an_mp4_recording() {
        // Arrange
        let recordings = recordings(1);
        let finished = RoomRecord {
            id: "1700000000000-000001".to_string(),
            namespace_prefix: "anon/research".to_string(),
            layout: Layout::Combined,
            format: RecordingFormat::Mp4,
            composite: false,
            transcribe: None,
            transcribe_language: "ja".to_string(),
            state: RoomState::Finished,
            members: Vec::new(),
            updated_at_ms: now_ms(),
        };
        recordings.store.write_state(&finished).await.unwrap();

        // Act
        let key = RecordingKey::in_room(&finished.namespace_prefix, &finished.id).unwrap();
        let published = recordings.publish(&key, None).await;

        // Assert
        assert!(matches!(published, Err(PublishRejection::NotMoq)));
    }

    #[test]
    fn a_replay_presents_the_callers_token_renewed_only_for_a_temporary_app() {
        // Arrange
        let recordings = recordings(1);

        // Act
        let temporary = recordings.service_token("temp-abc/room", Some("jwt"));
        let registered = recordings.service_token("app/room", Some("jwt"));

        // Assert
        assert_eq!(temporary.token.as_deref(), Some("jwt"));
        assert!(
            matches!(&temporary.renewal, Some(TokenRenewal::Issuer(url)) if url == TEMPORARY_APPS_URL)
        );
        assert_eq!(registered.token.as_deref(), Some("jwt"));
        assert!(registered.renewal.is_none());
    }

    #[tokio::test]
    async fn lists_the_apps_recordings_of_both_formats_with_their_files() {
        // Arrange
        let recordings = recordings(1);
        let record = |id: &str, namespace_prefix: &str, format| RoomRecord {
            id: id.to_string(),
            namespace_prefix: namespace_prefix.to_string(),
            layout: Layout::Combined,
            format,
            composite: false,
            transcribe: None,
            transcribe_language: "ja".to_string(),
            state: RoomState::Finished,
            members: Vec::new(),
            updated_at_ms: now_ms(),
        };
        for (id, prefix, format) in [
            ("1700000000000-000001", "app/room", RecordingFormat::Mp4),
            ("1700000001000-000002", "app/room", RecordingFormat::Moq),
            ("1700000002000-000003", "other/room", RecordingFormat::Mp4),
        ] {
            recordings
                .store
                .write_state(&record(id, prefix, format))
                .await
                .unwrap();
            let key = RecordingKey::in_room(prefix, id).unwrap();
            recordings
                .store
                .object_store()
                .put(
                    &recordings.store.recording_dir(&key).join("a.mp4"),
                    PutPayload::from_static(b"123"),
                )
                .await
                .unwrap();
            if format == RecordingFormat::Moq {
                recordings
                    .store
                    .write_frame(&key, "1000-camera.jpg", b"jpeg")
                    .await
                    .unwrap();
            }
        }

        // Act
        let listed = recordings.app_recordings("app").await.unwrap();

        // Assert: both formats of the app are listed, a MoQ one from its frames alone, and the
        // other app's recording is not
        let listed = listed["recordings"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        let mp4 = listed
            .iter()
            .find(|recording| recording["id"] == "1700000000000-000001")
            .unwrap();
        let moq = listed
            .iter()
            .find(|recording| recording["id"] == "1700000001000-000002")
            .unwrap();
        assert_eq!(mp4["format"], "mp4");
        assert_eq!(mp4["requested_at_ms"], 1_700_000_000_000_u64);
        assert_eq!(mp4["files"], json!([{ "name": "a.mp4", "size_bytes": 3 }]));
        assert_eq!(mp4["cover_frame"], Value::Null);
        assert_eq!(moq["format"], "moq");
        assert_eq!(moq["files"], json!([]));
        assert_eq!(moq["cover_frame"], "1000-camera.jpg");
        assert!(
            listed
                .iter()
                .all(|recording| recording["id"] != "1700000002000-000003")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lists_a_rooms_recordings_at_the_same_time_in_order_and_skips_one_without_a_state() {
        // Arrange: a delayed store holding one recording in the room
        let delay = Duration::from_millis(100);
        let store = RecordingStore::from_object_store(Arc::new(ThrottledStore::new(
            InMemory::new(),
            ThrottleConfig {
                wait_get_per_call: delay,
                ..ThrottleConfig::default()
            },
        )));
        let recordings = recordings_with_store(store);
        let record = |id: &str| RoomRecord {
            id: id.to_string(),
            namespace_prefix: "anon/room".to_string(),
            updated_at_ms: now_ms(),
            ..room_record(RoomState::Finished)
        };
        let first = record("01");
        recordings.store.write_state(&first).await.unwrap();
        recordings.store.add_to_room(&first).await.unwrap();
        let started = tokio::time::Instant::now();
        let one = recordings.list("anon/room").await.unwrap();
        let one_elapsed = started.elapsed();

        // Act: list LISTED_AT_ONCE markers, one of them without a state
        for index in 2..LISTED_AT_ONCE {
            let record = record(&format!("{index:02}"));
            recordings.store.write_state(&record).await.unwrap();
            recordings.store.add_to_room(&record).await.unwrap();
        }
        let missing = record("99");
        recordings.store.add_to_room(&missing).await.unwrap();
        let started = tokio::time::Instant::now();
        let listed = recordings.list("anon/room").await.unwrap();
        let elapsed = started.elapsed();
        let keys = recordings.store.room_recordings("anon/room").await.unwrap();

        // Assert: all concurrent reads take about one recording's time, in the room's order
        assert_eq!(one["recordings"].as_array().unwrap().len(), 1);
        let ids: Vec<&str> = listed["recordings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|recording| recording["id"].as_str().unwrap())
            .collect();
        let expected: Vec<&str> = keys
            .iter()
            .map(RecordingKey::id)
            .filter(|id| *id != "99")
            .collect();
        assert_eq!(ids, expected);
        assert_eq!(elapsed, one_elapsed);
    }

    #[tokio::test]
    async fn lists_the_newest_hundred_recordings_in_order_and_skips_one_without_a_state() {
        // Arrange: the newest of 102 recordings has files but no state
        let recordings = recordings(1);
        let id = |index: usize| format!("{}-000001", 1_700_000_000_000 + index);
        for index in 0..102 {
            let key = RecordingKey::new("app", &id(index)).unwrap();
            recordings
                .store
                .object_store()
                .put(
                    &recordings.store.recording_dir(&key).join("a.mp4"),
                    PutPayload::from_static(b"123"),
                )
                .await
                .unwrap();
            if index == 101 {
                continue;
            }
            recordings
                .store
                .write_state(&RoomRecord {
                    id: id(index),
                    namespace_prefix: "app/room".to_string(),
                    layout: Layout::Combined,
                    format: RecordingFormat::Mp4,
                    composite: false,
                    transcribe: None,
                    transcribe_language: "ja".to_string(),
                    state: RoomState::Finished,
                    members: Vec::new(),
                    updated_at_ms: now_ms(),
                })
                .await
                .unwrap();
        }

        // Act
        let listed = recordings.app_recordings("app").await.unwrap();

        // Assert
        let ids: Vec<&str> = listed["recordings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|recording| recording["id"].as_str().unwrap())
            .collect();
        let expected: Vec<String> = (1..=100).rev().map(id).collect();
        assert_eq!(ids, expected);
    }

    #[tokio::test]
    async fn reads_a_stored_transcript_and_its_job_state() {
        // Arrange
        let recordings = recordings(1);
        let key = RecordingKey::new("app", "1").unwrap();
        let transcript = crate::transcript::Transcript {
            version: 1,
            asr: "cohere-transcribe-2".to_string(),
            origin_unix_us: 1_792_399_956_554_000,
            segments: vec![crate::transcript::TranscriptSegment {
                speaker: "app/room/alice".to_string(),
                start_ms: 1_200,
                end_ms: 4_800,
                text: "こんにちは。".to_string(),
            }],
        };

        // Act
        let missing = recordings.transcript(&key).await.unwrap();
        recordings
            .store
            .write_transcript(&key, &transcript)
            .await
            .unwrap();
        recordings
            .store
            .write_transcript_state(&key, &JobState::Done)
            .await
            .unwrap();
        let found = recordings.transcript(&key).await.unwrap().unwrap();
        let record = RoomRecord {
            id: "1".to_string(),
            namespace_prefix: "app/room".to_string(),
            layout: Layout::Combined,
            format: RecordingFormat::Mp4,
            composite: false,
            transcribe: None,
            transcribe_language: "ja".to_string(),
            state: RoomState::Finished,
            members: Vec::new(),
            updated_at_ms: now_ms(),
        };
        let view = recordings.view(&key, record).await.unwrap();

        // Assert
        assert!(missing.is_none());
        assert_eq!(
            found,
            json!({
                "version": 1,
                "asr": "cohere-transcribe-2",
                "origin_unix_us": 1_792_399_956_554_000_u64,
                "segments": [{
                    "speaker": "app/room/alice",
                    "start_ms": 1_200,
                    "end_ms": 4_800,
                    "text": "こんにちは。",
                }],
            })
        );
        assert_eq!(
            view["transcript"],
            json!({ "state": "done", "error": null })
        );
    }

    #[tokio::test]
    async fn a_recording_view_keeps_its_json_shape() {
        // Arrange: composited, but the composite and transcript jobs have not written their state yet
        let recordings = recordings(1);
        let record = RoomRecord {
            id: "1700000000000-000001".to_string(),
            namespace_prefix: "app/room".to_string(),
            layout: Layout::PerTrack,
            format: RecordingFormat::Mp4,
            composite: true,
            transcribe: None,
            transcribe_language: "ja".to_string(),
            state: RoomState::Finished,
            members: vec![MemberStatus {
                namespace: "app/room/a".to_string(),
                started_at_ms: 1_700_000_000_100,
                finished: true,
                error: Some("relay gone".to_string()),
            }],
            updated_at_ms: now_ms(),
        };

        let key = RecordingKey::in_room(&record.namespace_prefix, &record.id).unwrap();

        // Act
        let view = recordings.view(&key, record).await.unwrap().to_string();

        // Assert
        assert_eq!(
            view,
            concat!(
                r#"{"composite":{"error":null,"state":"waiting"},"error":null,"format":"mp4","#,
                r#""id":"1700000000000-000001","layout":"per-track","members":[{"error":"relay gone","#,
                r#""finished":true,"namespace":"app/room/a","started_at_ms":1700000000100}],"#,
                r#""namespace_prefix":"app/room","requested_at_ms":1700000000000,"state":"finished","#,
                r#""transcript":null}"#,
            )
        );
    }
}
