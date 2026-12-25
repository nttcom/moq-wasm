//! The recordings `recorder bot` makes: `recorder serve` creates each one, and
//! ends it and starts its follow-up jobs when the bot finishes it.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use auth_token::{
    Access, AuthorizeError, SignedToken, VtsClient, key_digest, key_matches, random_hex,
};
use hyper::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock, oneshot};
use tracing::Instrument;

use crate::{
    api_auth::{self, Viewer},
    follow_ups::FollowUps,
    recording_api::{CreateRecording, CreatedRecording, FinishReport},
    recordings::recording_id,
    room_state::{RecordingFormat, RecordingOptions, RoomRecord, RoomState},
    search_index::{SearchIndex, index_if_configured},
    state_sync_task::now_ms,
    store::{RecordingKey, RecordingStore},
};

/// The longest run of a recorder bot (2 h) and an hour to upload and finish.
const RECORDING_KEY_LIFETIME: Duration = Duration::from_secs(3 * 60 * 60);

/// The bot type whose token may create recordings.
const BOT_TYPE: &str = "recorder";

/// What `recorder serve` keeps of a bot's recording to accept its finish, in
/// `state/<id>.key.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BotAccess {
    /// Only the digest of the recording key is stored.
    pub(crate) key_sha256: String,
    pub(crate) expires_at_ms: u64,
}

#[derive(Debug)]
pub(crate) enum BotRejection {
    Token(AuthorizeError),
    /// An unknown recording, or a wrong or expired recording key.
    Key,
    Invalid(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for BotRejection {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

pub(crate) struct BotRecordings {
    store: RecordingStore,
    vts: Option<VtsClient>,
    follow_ups: FollowUps,
    search: Option<Arc<SearchIndex>>,
    /// Held while a recording is ended, so that only one finish ends it.
    ending: tokio::sync::Mutex<()>,
    /// Read by each finish until it has started its jobs.
    running: Arc<RwLock<()>>,
    /// Recordings being indexed for search.
    indexing: Mutex<HashSet<RecordingKey>>,
}

impl BotRecordings {
    pub(crate) fn new(
        store: RecordingStore,
        vts: Option<VtsClient>,
        follow_ups: FollowUps,
        search: Option<Arc<SearchIndex>>,
    ) -> Self {
        Self {
            store,
            vts,
            follow_ups,
            search,
            ending: tokio::sync::Mutex::default(),
            running: Arc::default(),
            indexing: Mutex::default(),
        }
    }

    /// Creates a `starting` recording of the room the bot's token publishes its
    /// presence in; without a VTS, of the room the request names.
    pub(crate) async fn create(
        &self,
        headers: &HeaderMap,
        request: Option<CreateRecording>,
    ) -> Result<CreatedRecording, BotRejection> {
        let viewer = api_auth::viewer(headers, self.vts.as_ref())
            .await
            .map_err(BotRejection::Token)?;
        let request = request.ok_or_else(invalid_body)?;
        let namespace_prefix = match viewer {
            Viewer::Anyone => request
                .namespace_prefix
                .ok_or_else(|| invalid("namespace_prefix is required"))?,
            Viewer::Token(token) => {
                bot_room(&token).ok_or(BotRejection::Token(AuthorizeError::Forbidden))?
            }
        };
        let options =
            RecordingOptions::from_json(&request.options).map_err(BotRejection::Invalid)?;
        if options.composite && options.format != RecordingFormat::Mp4 {
            return Err(invalid("composite requires mp4 format"));
        }
        let id = recording_id();
        let key = RecordingKey::in_room(&namespace_prefix, &id)
            .ok_or_else(|| invalid("namespace_prefix names no app"))?;
        let record = RoomRecord {
            id: id.clone(),
            namespace_prefix,
            layout: options.layout,
            format: options.format,
            composite: options.composite,
            transcribe: options.transcribe,
            transcribe_language: options.transcribe_language,
            state: RoomState::Starting,
            members: Vec::new(),
            updated_at_ms: now_ms(),
        };
        let recording_key = random_hex::<32>()?;
        let access = BotAccess {
            key_sha256: key_digest(&recording_key),
            expires_at_ms: record.updated_at_ms + RECORDING_KEY_LIFETIME.as_millis() as u64,
        };
        self.store.write_state(&record).await?;
        self.store.write_bot_access(&key, &access).await?;
        self.store.add_to_room(&record).await?;
        Ok(CreatedRecording {
            recording_id: id,
            recording_key,
        })
    }

    /// Writes the recording's end and starts its follow-up jobs, then indexes
    /// it for search after answering. Only the call that ends the recording
    /// does so: a repeat finds it ended and succeeds. Runs on its own task, so
    /// a caller that disconnects cannot leave the jobs unstarted.
    pub(crate) async fn finish(
        self: &Arc<Self>,
        key: Option<RecordingKey>,
        recording_key: Option<&str>,
        report: Option<FinishReport>,
    ) -> Result<(), BotRejection> {
        // Checked before anything is locked or spawned for the caller.
        let key = key.ok_or(BotRejection::Key)?;
        self.store
            .read_bot_access(&key)
            .await?
            .filter(|access| accepts(access, recording_key, now_ms()))
            .ok_or(BotRejection::Key)?;
        let report = report.ok_or_else(invalid_body)?;
        let running = Arc::clone(&self.running).read_owned().await;
        let (answer, answered) = oneshot::channel();
        let this = Arc::clone(self);
        let request = tracing::Span::current();
        tokio::spawn(async move {
            let ended = async {
                Ok::<_, BotRejection>(match this.end(&key, report).await? {
                    Some(record) => this.follow_ups.launch(&key, &record).await,
                    None => false,
                })
            }
            .instrument(request)
            .await;
            let index = matches!(ended, Ok(true)) && this.search.is_some();
            if index {
                this.indexing().insert(key.clone());
            }
            // A caller that has gone needs no answer.
            let _ = answer.send(ended.map(drop));
            drop(running);
            if index {
                index_if_configured(&this.store, &key, this.search.as_deref()).await;
                this.indexing().remove(&key);
            }
        });
        answered
            .await
            .map_err(|error| BotRejection::Internal(error.into()))?
    }

    /// Waits for the finishes under way to start their jobs, and holds later
    /// ones off for as long as the guard lives. Logs the indexing a shutdown
    /// now cuts off, which `recorder index` can repeat.
    pub(crate) async fn drain(&self) -> OwnedRwLockWriteGuard<()> {
        let drained = Arc::clone(&self.running).write_owned().await;
        for key in self.indexing().iter() {
            tracing::warn!(
                recording_id = key.id(),
                "search indexing cut off by the shutdown"
            );
        }
        drained
    }

    fn indexing(&self) -> MutexGuard<'_, HashSet<RecordingKey>> {
        self.indexing
            .lock()
            .expect("no holder of indexing panics while holding it")
    }

    /// The record with its final state, or `None` when there is nothing left to
    /// start: the recording had ended already, or was cancelled and deleted.
    async fn end(
        &self,
        key: &RecordingKey,
        report: FinishReport,
    ) -> Result<Option<RoomRecord>, BotRejection> {
        let _ending = self.ending.lock().await;
        let mut record = self.store.read_state(key).await?.ok_or(BotRejection::Key)?;
        if !record.state.is_active() {
            return Ok(None);
        }
        record.state = match report {
            FinishReport::Finished => RoomState::Finished,
            FinishReport::Failed { error } => RoomState::Failed(error),
            FinishReport::Cancelled => {
                self.store.remove_recording(&record).await?;
                return Ok(None);
            }
        };
        record.updated_at_ms = now_ms();
        self.store.write_state(&record).await?;
        Ok(Some(record))
    }
}

fn invalid(message: &str) -> BotRejection {
    BotRejection::Invalid(message.to_string())
}

fn invalid_body() -> BotRejection {
    invalid("invalid request body")
}

/// The room of a recorder bot's token: it subscribes to a room of its app and
/// publishes exactly its presence there, which is what `bot-dispatcher` signs.
fn bot_room(token: &SignedToken) -> Option<String> {
    let room = token.permitted_prefix(Access::Subscribe)?;
    let presence = format!("{room}/bots/{BOT_TYPE}");
    (room != token.app_id && token.permitted_prefix(Access::Publish) == Some(presence))
        .then_some(room)
}

fn accepts(access: &BotAccess, recording_key: Option<&str>, now_ms: u64) -> bool {
    recording_key.is_some_and(|key| key_matches(&access.key_sha256, key))
        && now_ms < access.expires_at_ms
}

#[cfg(test)]
mod tests {
    use auth_token::unix_now;
    use http_server::testing::StubServer;
    use hyper::StatusCode;
    use object_store::ObjectStoreExt;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        ServeArgs,
        manifest::MANIFEST_NAME,
        room_state::JobState,
        test_support::{
            ALLOWED_ORIGIN, BotApi, ErrorLogs, fake_search_server, recorded_meeting_with_store,
            room_record, room_record_key, search_index, serve_args, transcript_record,
        },
    };

    async fn post(
        api: &BotApi,
        path: &str,
        bearer: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = reqwest::Client::new()
            .post(format!("{}/{path}", api.url))
            .header("origin", ALLOWED_ORIGIN)
            .json(&body);
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        let response = request.send().await.unwrap();
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-origin")
        );
        (status, response.json().await.unwrap_or_default())
    }

    /// Creates a recording of `anon/room` on an API without a VTS, and uploads
    /// the manifest a recording job would leave.
    async fn create(api: &BotApi, options: Value) -> (RecordingKey, String) {
        let body = json!({ "options": options, "namespace_prefix": "anon/room" });
        let (status, created) = post(api, "bot-recordings", None, body).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["recording_id"].as_str().unwrap();
        let key = RecordingKey::new("anon", id).unwrap();
        let manifest = api.store.recording_dir(&key).join(MANIFEST_NAME);
        api.store
            .object_store()
            .put(&manifest, r#"{"members":[]}"#.into())
            .await
            .unwrap();
        (key, created["recording_key"].as_str().unwrap().to_string())
    }

    async fn finish(
        api: &BotApi,
        key: &RecordingKey,
        recording_key: Option<&str>,
        report: Value,
    ) -> (StatusCode, Value) {
        let path = format!("bot-recordings/{}/{}/finish", key.app(), key.id());
        post(api, &path, recording_key, report).await
    }

    async fn finished(api: &BotApi, key: &RecordingKey, recording_key: &str) -> StatusCode {
        let report = json!({ "state": "finished" });
        finish(api, key, Some(recording_key), report).await.0
    }

    fn transcribing_args() -> ServeArgs {
        let mut args = serve_args(1, None);
        args.asr_url = Some("http://asr.example".to_string());
        args
    }

    fn bot_token(subscribe: Option<&str>, publish: Option<&str>, is_relay: bool) -> String {
        let now = unix_now();
        json!({
            "appId": "anon",
            "isRelay": is_relay,
            "claims": {
                "appId": "anon", "subscribe": subscribe, "publish": publish,
                "iat": now, "exp": now + 60,
            },
        })
        .to_string()
    }

    async fn api_verifying(vts: &StubServer) -> BotApi {
        BotApi::run(serve_args(1, Some(format!("{}/verify", vts.url())))).await
    }

    #[tokio::test]
    async fn only_a_recorder_bot_token_creates_a_recording() {
        let bot = bot_token(Some("room"), Some("room/bots/recorder"), false);
        let callers = [
            ("a viewer", bot_token(Some("room"), None, false)),
            (
                "a participant",
                bot_token(Some("room"), Some("room"), false),
            ),
            (
                "another bot type",
                bot_token(Some("room"), Some("room/bots/transcriber"), false),
            ),
            (
                "another room's presence",
                bot_token(Some("room"), Some("other/bots/recorder"), false),
            ),
            (
                "the whole app",
                bot_token(Some(""), Some("bots/recorder"), false),
            ),
            (
                "a relay",
                bot_token(Some("room"), Some("room/bots/recorder"), true),
            ),
        ];
        let callers = callers
            .map(|(caller, token)| (caller, token, Some("jwt"), StatusCode::FORBIDDEN))
            .into_iter()
            .chain([("no token", bot, None, StatusCode::UNAUTHORIZED)]);
        for (caller, token, bearer, expected) in callers {
            // Arrange
            let vts = StubServer::run(StatusCode::OK, token).await;
            let api = api_verifying(&vts).await;
            let body = json!({ "options": {}, "namespace_prefix": "anon/room" });

            // Act
            let (status, _) = post(&api, "bot-recordings", bearer, body).await;

            // Assert
            let recordings = api.store.room_recordings("anon/room").await.unwrap();
            assert_eq!(status, expected, "{caller}");
            assert!(recordings.is_empty(), "{caller}");
        }
    }

    #[tokio::test]
    async fn the_room_comes_from_the_token_not_the_body() {
        // Arrange
        let token = bot_token(Some("room"), Some("room/bots/recorder"), false);
        let vts = StubServer::run(StatusCode::OK, token).await;
        let api = api_verifying(&vts).await;
        let body = json!({ "options": {}, "namespace_prefix": "other/elsewhere" });

        // Act
        let (status, created) = post(&api, "bot-recordings", Some("jwt"), body).await;

        // Assert
        assert_eq!(status, StatusCode::CREATED);
        let id = created["recording_id"].as_str().unwrap();
        let key = RecordingKey::new("anon", id).unwrap();
        let record = api.store.read_state(&key).await.unwrap().unwrap();
        assert_eq!(record.namespace_prefix, "anon/room");
        assert_eq!(record.state, RoomState::Starting);
    }

    #[tokio::test]
    async fn a_created_recording_is_listed_in_its_room_and_stores_only_the_key_digest() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;

        // Act
        let (key, recording_key) = create(&api, json!({})).await;

        // Assert
        let access = api.store.read_bot_access(&key).await.unwrap().unwrap();
        let record = api.store.read_state(&key).await.unwrap().unwrap();
        let url = format!("{}/recordings?namespace_prefix=anon/room", api.public_url);
        let listed: Value = reqwest::get(url).await.unwrap().json().await.unwrap();
        assert_eq!(recording_key.len(), 64);
        assert_eq!(access.key_sha256, key_digest(&recording_key));
        assert_eq!(
            access.expires_at_ms - record.updated_at_ms,
            3 * 60 * 60 * 1000
        );
        let listed = listed["recordings"].as_array().map(Vec::len);
        assert_eq!(listed, Some(1));
        let public = format!("{}/bot-recordings", api.public_url);
        let public = reqwest::Client::new().post(public).send().await.unwrap();
        assert_eq!(public.status().as_u16(), 404);
    }

    #[tokio::test]
    async fn wrong_expired_and_other_recordings_keys_are_refused_alike() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let (key, own_key) = create(&api, json!({})).await;
        let (_, other_key) = create(&api, json!({})).await;
        let (expired, expired_key) = create(&api, json!({})).await;
        let access = api.store.read_bot_access(&expired).await.unwrap().unwrap();
        api.store
            .write_bot_access(
                &expired,
                &BotAccess {
                    expires_at_ms: now_ms(),
                    ..access
                },
            )
            .await
            .unwrap();
        let unknown = RecordingKey::new("anon", "missing").unwrap();
        let another_app = RecordingKey::new("other", key.id()).unwrap();
        // Held to show that a refusal takes no lock.
        let _ending = api.bots.ending.lock().await;
        let (errors, _guard) = ErrorLogs::capture();
        let callers = [
            ("no key", &key, None),
            ("a wrong key", &key, Some("wrong")),
            ("another recording's key", &key, Some(other_key.as_str())),
            ("an expired key", &expired, Some(expired_key.as_str())),
            ("an unknown recording", &unknown, Some(own_key.as_str())),
            ("another app", &another_app, Some(own_key.as_str())),
        ];

        for (caller, recording, recording_key) in callers {
            // Act
            let report = json!({ "state": "finished" });
            let answer = finish(&api, recording, recording_key, report);
            let answer = tokio::time::timeout(Duration::from_secs(5), answer)
                .await
                .expect("a refusal waits for no lock");

            // Assert
            assert_eq!(
                answer,
                (
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "invalid_recording_key" })
                ),
                "{caller}"
            );
        }
        let long = "a".repeat(300);
        let dotted = format!("{}.key", key.id());
        for (app, id) in [("anon", &dotted), ("anon", &long), (&long, &dotted)] {
            let path = format!("bot-recordings/{app}/{id}/finish");
            let report = json!({ "state": "finished" });
            let (status, _) = post(&api, &path, Some(&own_key), report).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        let url = format!("{}/apps/anon/recordings/{dotted}", api.public_url);
        assert_eq!(reqwest::get(url).await.unwrap().status().as_u16(), 404);
        let record = api.store.read_state(&key).await.unwrap().unwrap();
        assert_eq!(record.state, RoomState::Starting);
        assert_eq!(errors.take(), []);
    }

    #[tokio::test]
    async fn concurrent_finishes_end_a_recording_once() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let (key, _) = create(&api, json!({})).await;

        // Act
        let ends = (0..8).map(|_| api.bots.end(&key, FinishReport::Finished));
        let ended = futures_util::future::join_all(ends).await;

        // Assert: only one of them is left to start the jobs
        let ending = ended.iter().filter(|end| matches!(end, Ok(Some(_))));
        assert_eq!(ending.count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_waits_for_a_finish_to_start_its_jobs() {
        // Arrange: a finish held before it ends the recording
        let mut api = BotApi::run(serve_args(1, None)).await;
        api.install("composite");
        let (key, recording_key) = create(&api, json!({ "composite": true })).await;
        let bots = Arc::clone(&api.bots);
        let ending = bots.ending.lock().await;
        let finishing = tokio::spawn({
            let bots = Arc::clone(&bots);
            async move {
                let report = Some(FinishReport::Finished);
                bots.finish(Some(key), Some(&recording_key), report).await
            }
        });
        while bots.running.try_write().is_ok() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Act
        let stopping = api.server.take().unwrap().stop();
        tokio::pin!(stopping);
        let waited = tokio::select! {
            biased;
            _ = &mut stopping => false,
            () = tokio::task::yield_now() => true,
        };
        drop(ending);
        let _drained = stopping.await;

        // Assert
        assert!(waited);
        assert!(finishing.await.unwrap().is_ok());
        let args = api.started("composite").await;
        assert_eq!(args.first().map(String::as_str), Some("composite"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn finishing_twice_starts_one_job_and_keeps_its_state() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        api.install("composite");
        let (key, recording_key) = create(&api, json!({ "composite": true })).await;

        // Act: the job writes its state, and a second launch would fail
        let first = finished(&api, &key, &recording_key).await;
        let args = api.started("composite").await;
        api.uninstall("composite");
        api.store
            .write_composite(&key, &JobState::Done)
            .await
            .unwrap();
        let second = finished(&api, &key, &recording_key).await;

        // Assert
        let record = api.store.read_state(&key).await.unwrap().unwrap();
        assert_eq!(first, StatusCode::NO_CONTENT);
        assert_eq!(second, StatusCode::NO_CONTENT);
        assert_eq!(args.first().map(String::as_str), Some("composite"));
        assert_eq!(record.state, RoomState::Finished);
        assert_eq!(
            api.store.read_composite(&key).await.unwrap(),
            Some(JobState::Done)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_that_cannot_start_is_written_as_failed_and_blocks_nothing() {
        // Arrange: the transcribe job can start, the composite job cannot
        let api = BotApi::run(transcribing_args()).await;
        api.install("transcribe");
        let options = json!({ "composite": true, "transcribe": "cohere-transcribe-2" });
        let (key, recording_key) = create(&api, options).await;

        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let status = finished(&api, &key, &recording_key).await;
        api.started("transcribe").await;

        // Assert
        let composite = api.store.read_composite(&key).await.unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(matches!(
            composite,
            Some(JobState::Failed(error)) if error.starts_with("cannot launch the composite job:")
        ));
        assert_eq!(
            api.store.read_transcript_state(&key).await.unwrap(),
            Some(JobState::Waiting)
        );
        assert_eq!(
            errors.take(),
            [(
                "cannot launch the composite job".to_string(),
                Some(key.id().to_string())
            )]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_recording_starts_the_transcribe_and_visual_index_jobs() {
        // Arrange
        let mut args = transcribing_args();
        args.asr_identity_token = true;
        args.search = crate::SearchArgs {
            search_qdrant_url: Some(url::Url::parse("http://qdrant.invalid").unwrap()),
            search_embedding_url: Some(url::Url::parse("http://embedding.invalid").unwrap()),
            search_qdrant_api_key: None,
        };
        let api = BotApi::run(args).await;
        api.install("transcribe");
        api.install("index-visual");
        let options = json!({ "transcribe": "cohere-transcribe-2", "transcribe_language": "en" });
        let (key, recording_key) = create(&api, options).await;
        let job = |name: &str| {
            [
                name,
                "--app",
                "anon",
                "--id",
                key.id(),
                "--store",
                api.store_url.as_str(),
                "--work-dir",
                "out",
            ]
            .map(str::to_string)
            .to_vec()
        };

        // Act
        let status = finished(&api, &key, &recording_key).await;

        // Assert
        assert_eq!(status, StatusCode::NO_CONTENT);
        let mut transcribe = job("transcribe");
        transcribe.extend(
            [
                "--asr-url",
                "http://asr.example",
                "--asr-model",
                "cohere-transcribe-2",
                "--asr-language",
                "en",
                "--asr-identity-token",
            ]
            .map(str::to_string),
        );
        assert_eq!(api.started("transcribe").await, transcribe);
        assert_eq!(api.started("index-visual").await, job("index-visual"));
    }

    #[tokio::test]
    async fn jobs_that_have_nothing_to_run_on_are_written_as_skipped() {
        // Arrange: a failed recording, one without a manifest, and one whose
        // transcription is not configured
        let api = BotApi::run(serve_args(1, None)).await;
        let options = json!({ "composite": true, "transcribe": "cohere-transcribe-2" });
        let (failed, failed_key) = create(&api, options.clone()).await;
        let (empty, empty_key) = create(&api, options.clone()).await;
        let manifest = api.store.recording_dir(&empty).join(MANIFEST_NAME);
        api.store.object_store().delete(&manifest).await.unwrap();
        let (kept, kept_key) = create(&api, options).await;

        // Act: the failed recording is then reported as finished
        let report = json!({ "state": "failed", "error": "relay gone" });
        finish(&api, &failed, Some(&failed_key), report).await;
        let repeat = finished(&api, &failed, &failed_key).await;
        finished(&api, &empty, &empty_key).await;
        finished(&api, &kept, &kept_key).await;

        // Assert
        let record = api.store.read_state(&failed).await.unwrap().unwrap();
        assert_eq!(repeat, StatusCode::NO_CONTENT);
        assert_eq!(record.state, RoomState::Failed("relay gone".to_string()));
        let skipped = |reason: &str| Some(JobState::Skipped(reason.to_string()));
        for (key, reason) in [
            (&failed, "the recording failed"),
            (&empty, "the recording has no manifest"),
        ] {
            let composite = api.store.read_composite(key).await.unwrap();
            let transcript = api.store.read_transcript_state(key).await.unwrap();
            assert_eq!(composite, skipped(reason));
            assert_eq!(transcript, skipped(reason));
        }
        assert_eq!(
            api.store.read_transcript_state(&kept).await.unwrap(),
            skipped("--asr-url is not configured")
        );
    }

    #[tokio::test]
    async fn a_finish_answers_while_search_indexing_waits() {
        // Arrange: an ended MoQ recording with captions, and a held embedding request
        let (store, _) =
            recorded_meeting_with_store(vec![json!([transcript_record(1_000, "alice")])]).await;
        let record = RoomRecord {
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Stopping)
        };
        store.write_state(&record).await.unwrap();
        let access = BotAccess {
            key_sha256: key_digest("secret"),
            expires_at_ms: now_ms() + 60_000,
        };
        store
            .write_bot_access(&room_record_key(), &access)
            .await
            .unwrap();
        let server = fake_search_server(crate::search_index::EMBEDDING_DIMENSIONS).await;
        let _release = server.hold_embeddings();
        let follow_ups = FollowUps::from_args(&serve_args(1, None), store.clone()).unwrap();
        let search = Some(Arc::new(search_index(&server)));
        let bots = Arc::new(BotRecordings::new(store, None, follow_ups, search));
        let within = Duration::from_secs(5);

        // Act
        let report = Some(FinishReport::Finished);
        let finish = bots.finish(Some(room_record_key()), Some("secret"), report);
        let finished = tokio::time::timeout(within, finish).await;

        // Assert: the indexing is still waiting for its embedding, and holds up
        // neither the answer nor a shutdown
        assert!(matches!(finished, Ok(Ok(()))));
        server.wait_for_embedding_requests(1).await;
        assert!(tokio::time::timeout(within, bots.drain()).await.is_ok());
    }
}
