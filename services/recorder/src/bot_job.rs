use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use object_store::gcp::GoogleCloudStorageBuilder;
use serde_json::Value;
use tokio::{sync::watch, time::Instant};
use url::Url;

use crate::{
    BotArgs, RoomArgs,
    bot_dispatcher_client::{BotDispatcherClient, BotState, BotToken},
    recorder::{BroadcastOptions, Content, RefusedCatalog},
    recording_api::{
        CreateRecording, FIRST_TOKEN_RETRY, FinishReport, FinishRequest, OwnRecording,
        RecordingApiClient,
    },
    relay::ServiceToken,
    room_recording::{RecordingLimits, RoomConfig, RoomRecording, lock, record},
    room_state::RoomRecord,
    scoped_credentials::ScopedCredentials,
    state_sync_task::{HEARTBEAT_INTERVAL, StateSyncTask},
    store::{RecordingKey, RecordingStore, gcs_bucket},
    token_renewal::TokenRenewal,
};

pub(crate) async fn run(args: BotArgs) -> Result<()> {
    let dispatcher = Arc::new(BotDispatcherClient::from_env(
        args.bot_dispatcher_url.clone(),
        args.bot_type.clone(),
        args.bot_id.clone(),
    ));
    run_with_dispatcher(args, dispatcher).await
}

async fn run_with_dispatcher(args: BotArgs, dispatcher: Arc<BotDispatcherClient>) -> Result<()> {
    let job = match prepare(args, &dispatcher).await {
        Ok(Some(job)) => job,
        Ok(None) => return Ok(()),
        Err(error) => {
            let message = format!("{error:#}");
            if let Err(report) = dispatcher.heartbeat(BotState::Failed, Some(&message)).await {
                tracing::warn!(
                    error = format!("{report:#}"),
                    "cannot report the failure to bot-dispatcher"
                );
            }
            return Err(error);
        }
    };
    job.record().await
}

struct RecordingJob {
    store: RecordingStore,
    recording: Arc<OwnRecording>,
    key: RecordingKey,
    record_state: RoomRecord,
    room: RoomArgs,
    limits: RecordingLimits,
    token: ServiceToken,
    output_dir: PathBuf,
    dispatcher: Arc<BotDispatcherClient>,
    /// How often the bot reports while it waits for the finish.
    heartbeat_interval: Duration,
}

async fn prepare(
    args: BotArgs,
    dispatcher: &Arc<BotDispatcherClient>,
) -> Result<Option<RecordingJob>> {
    let options: Value = match &args.options {
        Some(options) => serde_json::from_str(options).context("--options is not JSON")?,
        None => Value::Object(Default::default()),
    };
    let token = match dispatcher
        .token()
        .await
        .context("cannot get a token from bot-dispatcher")?
    {
        BotToken::Ended => {
            tracing::info!(
                bot_id = %args.bot_id,
                bot_type = %args.bot_type,
                "bot cancelled before it started"
            );
            return Ok(None);
        }
        BotToken::Issued(token) => token,
    };
    let recording_api = RecordingApiClient::new(&args.recorder_url);
    let request = CreateRecording {
        options,
        namespace_prefix: Some(args.namespace_prefix.clone()),
    };
    let created = recording_api
        .create(token.as_deref(), &request)
        .await
        .context("cannot create the recording")?;
    let key = RecordingKey::in_room(&args.namespace_prefix, &created.recording_id)
        .context("--namespace-prefix names no app")?;
    let recording = Arc::new(OwnRecording::new(
        recording_api,
        key.clone(),
        created.recording_key,
    ));
    let store = match open_store(&args.store, &key, &recording).await {
        Ok(store) => store,
        Err(error) => {
            // Nothing was recorded, so the recording is not left `starting`.
            let cancel = FinishRequest::new(FinishReport::Cancelled, Vec::new());
            if let Err(error) = recording.finish(&cancel).await {
                tracing::error!(
                    error = format!("{error:#}"),
                    recording_id = %created.recording_id,
                    "cannot delete the cancelled recording"
                );
            }
            return Err(error);
        }
    };
    let record_state = created.record;
    dispatcher.set_recording_id(&created.recording_id);
    tracing::info!(
        bot_id = %args.bot_id,
        recording_id = %record_state.id,
        track_namespace_prefix = %record_state.namespace_prefix,
        "recording bot started"
    );
    Ok(Some(RecordingJob {
        store,
        recording,
        key,
        record_state,
        room: args.room,
        limits: RecordingLimits {
            max_duration: Duration::from_secs(args.max_seconds),
            empty_room_timeout: Duration::from_secs(args.grace_seconds),
        },
        token: ServiceToken {
            renewal: token
                .is_some()
                .then(|| TokenRenewal::BotDispatcher(Arc::clone(dispatcher))),
            token,
        },
        output_dir: args.output_dir,
        dispatcher: Arc::clone(dispatcher),
        heartbeat_interval: HEARTBEAT_INTERVAL,
    }))
}

/// The store the files are uploaded to. A `gs://` one is written with a token
/// for this recording alone; any other one must be the recording API's.
async fn open_store(
    url: &Url,
    key: &RecordingKey,
    recording: &Arc<OwnRecording>,
) -> Result<RecordingStore> {
    if gcs_bucket(url).is_none() {
        let store = RecordingStore::open(url)?;
        store
            .read_state(key)
            .await
            .context("cannot read the new recording")?
            .context("the recording API's --store is not this bot's")?;
        return Ok(store);
    }
    // Fails here rather than at the first upload when no token can be had.
    let first = recording
        .storage_token(FIRST_TOKEN_RETRY)
        .await
        .context("cannot get a storage token")?;
    let credentials = ScopedCredentials::run(Arc::clone(recording), first);
    let builder = GoogleCloudStorageBuilder::from_env();
    RecordingStore::scoped(url, builder, Arc::new(credentials))
}

impl RecordingJob {
    async fn record(self) -> Result<()> {
        let RoomRecord {
            id,
            namespace_prefix: prefix,
            layout,
            format,
            ..
        } = self.record_state.clone();
        let record_state = Arc::new(Mutex::new(self.record_state.clone()));
        let (stop_sender, stop) = watch::channel(false);
        let sync = StateSyncTask::run(
            Arc::clone(&self.recording),
            Arc::clone(&record_state),
            stop_sender,
            Arc::clone(&self.dispatcher),
        )?;
        let config = RoomConfig {
            relay: self.room.relay.clone(),
            verify_certificate: !self.room.insecure_skip_tls_verify,
            namespace_prefix: prefix.clone(),
            token: self.token.clone(),
            output_dir: self.output_dir.join(&id),
            store: self.store.object_store(),
            prefix: self.store.recording_dir(&self.key),
            options: BroadcastOptions {
                content: Content::Camera,
                video_track: None,
                max_video_height: self.room.max_video_height,
                audio_track: None,
                layout,
                from_cache: false,
                segment_length: self.room.segment_seconds.map(Duration::from_secs),
                upload: None,
                refused_catalog: RefusedCatalog::Fail,
            },
            format,
            limits: self.limits,
            presence: format!("{prefix}/bots/{}", self.dispatcher.bot_type()),
        };
        let recording = record(config, stop, &record_state, &self.dispatcher).await;
        sync.finish().await;
        let (result, report) = match recording {
            Ok(RoomRecording::StoppedBeforeJoining) => {
                let cancel = FinishRequest::new(FinishReport::Cancelled, Vec::new());
                if let Err(error) = self.finish(&cancel).await {
                    tracing::error!(
                        error = format!("{error:#}"),
                        recording_id = %id,
                        "cannot delete the cancelled recording"
                    );
                }
                self.dispatcher.clear_recording_id();
                if let Err(error) = self.dispatcher.heartbeat(BotState::Finished, None).await {
                    tracing::warn!(
                        error = format!("{error:#}"),
                        "cannot report the end to bot-dispatcher"
                    );
                }
                tracing::info!(
                    recording_id = %id,
                    track_namespace_prefix = %prefix,
                    "recording stopped before it joined the room"
                );
                return Ok(());
            }
            Ok(RoomRecording::Recorded) => (Ok(()), FinishReport::Finished),
            Err(error) => {
                let message = format!("{error:#}");
                tracing::error!(recording_id = %id, error = %message, "room recording failed");
                (Err(error), FinishReport::failed(&message))
            }
        };
        let members = lock(&record_state).members.clone();
        let request = FinishRequest::new(report, members);
        // Before the last heartbeat, which lets bot-dispatcher free the room.
        let finished = self.finish(&request).await;
        let (state, error) = match (&finished, request.report) {
            (Err(error), _) => (
                BotState::Failed,
                Some(format!("cannot finish the recording: {error:#}")),
            ),
            (Ok(()), FinishReport::Failed { error }) => (BotState::Failed, Some(error)),
            (Ok(()), _) => (BotState::Finished, None),
        };
        if let Err(error) = self.dispatcher.heartbeat(state, error.as_deref()).await {
            tracing::warn!(
                error = format!("{error:#}"),
                "cannot report the end to bot-dispatcher"
            );
        }
        tracing::info!(recording_id = %id, bot_state = ?state, error, "recording job finished");
        result.and(finished.map_err(|error| anyhow!("cannot finish the recording: {error:#}")))
    }

    /// Finishes the recording through the recording API, telling
    /// bot-dispatcher meanwhile that the bot is still alive.
    async fn finish(&self, request: &FinishRequest) -> Result<()> {
        let finish = self.recording.finish(request);
        tokio::pin!(finish);
        let mut heartbeat = tokio::time::interval_at(
            Instant::now() + self.heartbeat_interval,
            self.heartbeat_interval,
        );
        loop {
            tokio::select! {
                finished = &mut finish => return finished,
                _ = heartbeat.tick() => {
                    if let Err(error) = self.dispatcher.heartbeat(BotState::Stopping, None).await {
                        tracing::warn!(
                            error = format!("{error:#}"),
                            "cannot report to bot-dispatcher"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use http_server::{HttpServer, empty_response, testing::StubServer};
    use hyper::StatusCode;
    use tokio::net::TcpListener;
    use url::Url;

    use google_cloud::testing::FakeTokenExchange;

    use super::*;
    use crate::{
        room_state::RoomState,
        state_sync_task::now_ms,
        test_support::{
            BotApi, ErrorLogs, FakeBotDispatcher, FakeBotDispatcherOptions, FakeHeartbeatReply,
            fake_bot_dispatcher_with, namespace_accepting_relay, serve_args,
        },
    };

    fn bot_args(recorder_url: &str, store: &Url, output_dir: PathBuf, relay: &str) -> BotArgs {
        BotArgs {
            bot_type: "recorder".to_string(),
            bot_id: "bot".to_string(),
            bot_dispatcher_url: "http://127.0.0.1:1".to_string(),
            recorder_url: recorder_url.to_string(),
            namespace_prefix: "anon/room".to_string(),
            grace_seconds: 60,
            max_seconds: 0,
            options: None,
            store: store.clone(),
            output_dir,
            room: RoomArgs {
                relay: relay.to_string(),
                segment_seconds: None,
                max_video_height: 720,
                insecure_skip_tls_verify: true,
            },
        }
    }

    /// Heartbeats that go on recording.
    async fn dispatcher(heartbeats: Vec<bool>) -> FakeBotDispatcher {
        fake_bot_dispatcher_with(
            Some("key"),
            None,
            FakeBotDispatcherOptions {
                token_ended: false,
                heartbeats: heartbeats
                    .into_iter()
                    .map(FakeHeartbeatReply::Stop)
                    .collect(),
            },
        )
        .await
    }

    /// The job `recorder bot` records with `args`, joining the relay without
    /// the fake dispatcher's token.
    async fn prepared(args: BotArgs, dispatcher: &FakeBotDispatcher) -> RecordingJob {
        let mut job = prepare(args, &dispatcher.client).await.unwrap().unwrap();
        job.token = ServiceToken {
            token: None,
            renewal: None,
        };
        job
    }

    fn recording_at(url: &str, key: &RecordingKey) -> Arc<OwnRecording> {
        Arc::new(OwnRecording::new(
            RecordingApiClient::new(url),
            key.clone(),
            "key".to_string(),
        ))
    }

    fn last_heartbeat(dispatcher: &FakeBotDispatcher) -> Value {
        let calls = dispatcher.calls.lock().unwrap();
        calls.last().expect("a final heartbeat").3.clone()
    }

    #[tokio::test]
    async fn a_failed_recording_is_written_as_failed_with_the_time_of_its_end() {
        // Arrange: a relay URL scheme no transport opens
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = dispatcher(vec![false]).await;
        let args = bot_args(
            &api.url,
            &api.store_url,
            api.dir.join("out"),
            "http://127.0.0.1:4433",
        );
        let job = prepared(args, &dispatcher).await;
        let key = job.key.clone();
        let before = now_ms();

        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = job.record().await;

        // Assert
        let written = api.store.read_state(&key).await.unwrap().unwrap();
        assert!(matches!(written.state, RoomState::Failed(_)));
        assert!((before..=now_ms()).contains(&written.updated_at_ms));
        assert!(result.is_err());
        assert_eq!(last_heartbeat(&dispatcher)["state"], "failed");
        assert_eq!(
            errors.take(),
            [(
                "room recording failed".to_string(),
                Some(key.id().to_string())
            )]
        );
    }

    #[tokio::test]
    async fn a_stop_before_the_join_leaves_no_recording_and_reports_finished() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = dispatcher(vec![false, true]).await;
        let relay = namespace_accepting_relay().await;
        let args = bot_args(&api.url, &api.store_url, api.dir.join("out"), &relay.url);
        let job = prepared(args, &dispatcher).await;
        let key = job.key.clone();

        // Act
        let result = job.record().await;

        // Assert
        let state = api.store.read_state(&key).await.unwrap();
        let access = api.store.read_bot_access(&key).await.unwrap();
        let room = api.store.room_recordings("anon/room").await.unwrap();
        let requests = relay.requests.lock().unwrap().clone();
        let last = last_heartbeat(&dispatcher);
        assert!(result.is_ok());
        assert!(state.is_none());
        assert!(access.is_none());
        assert!(room.is_empty());
        assert!(requests.is_empty());
        assert_eq!(last["state"], "finished");
        assert!(last.get("output").is_none());
    }

    #[tokio::test]
    async fn a_cancelled_bot_creates_nothing_and_ends_ok() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = fake_bot_dispatcher_with(
            Some("key"),
            None,
            FakeBotDispatcherOptions {
                token_ended: true,
                ..Default::default()
            },
        )
        .await;
        let args = bot_args(
            &api.url,
            &api.store_url,
            api.dir.join("out"),
            "moqt://127.0.0.1:1",
        );

        // Act
        let result = run_with_dispatcher(args, Arc::clone(&dispatcher.client)).await;

        // Assert
        let room = api.store.room_recordings("anon/room").await.unwrap();
        let calls = dispatcher.calls.lock().unwrap();
        let paths: Vec<String> = calls.iter().map(|(path, ..)| path.clone()).collect();
        assert!(result.is_ok());
        assert!(room.is_empty());
        assert_eq!(paths, ["/bots/recorder/b1/token"]);
    }

    #[tokio::test]
    async fn a_stop_after_joining_keeps_the_finished_recording() {
        // Arrange: the first poll and the check before the join go through, and
        // the next poll asks to stop
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = dispatcher(vec![false, false, true]).await;
        let relay = namespace_accepting_relay().await;
        let mut args = bot_args(&api.url, &api.store_url, api.dir.join("out"), &relay.url);
        args.max_seconds = 60;
        let job = prepared(args, &dispatcher).await;
        let key = job.key.clone();

        // Act
        let result = job.record().await;

        // Assert
        let state = api.store.read_state(&key).await.unwrap().unwrap();
        let room = api.store.room_recordings("anon/room").await.unwrap();
        let requests = relay.requests.lock().unwrap().clone();
        let last = last_heartbeat(&dispatcher);
        assert!(result.is_ok());
        assert_eq!(state.state, RoomState::Finished);
        assert_eq!(room, std::slice::from_ref(&key));
        assert_eq!(requests, ["SUBSCRIBE_NAMESPACE", "PUBLISH_NAMESPACE"]);
        assert_eq!(last["state"], "finished");
        assert_eq!(last["output"]["recording_id"], key.id());
    }

    #[tokio::test]
    async fn a_bot_that_cannot_finish_reports_failed_with_the_reason() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let refusing = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"nope"}"#).await;
        let dispatcher = dispatcher(vec![false]).await;
        let relay = namespace_accepting_relay().await;
        let args = bot_args(&api.url, &api.store_url, api.dir.join("out"), &relay.url);
        let mut job = prepared(args, &dispatcher).await;
        job.recording = recording_at(refusing.url(), &job.key);

        // Act
        let result = job.record().await;

        // Assert
        let last = last_heartbeat(&dispatcher);
        assert!(result.is_err());
        assert_eq!(last["state"], "failed");
        let error = last["error"].as_str().unwrap();
        assert!(
            error.starts_with("cannot finish the recording: recorder service answered 401"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_gs_store_opens_with_the_token_of_the_recording() {
        // Arrange
        let google = FakeTokenExchange::run().await;
        let api = BotApi::with_tokens(serve_args(1, None), Some(google.tokens("bucket"))).await;
        let dispatcher = dispatcher(vec![false]).await;
        let store = Url::parse("gs://bucket/prefix").unwrap();
        let args = bot_args(&api.url, &store, api.dir.join("out"), "moqt://127.0.0.1:1");

        // Act
        let job = prepared(args, &dispatcher).await;

        // Assert
        assert_eq!(
            job.store.recording_dir(&job.key).as_ref(),
            format!("prefix/anon/recordings/{}", job.key.id())
        );
        assert_eq!(google.expressions().len(), 1);
    }

    #[tokio::test]
    async fn a_gs_store_is_not_written_without_a_token_from_the_api() {
        // Arrange: an API whose own store takes no storage token
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = dispatcher(vec![false]).await;
        let store = Url::parse("gs://bucket/prefix").unwrap();
        let args = bot_args(&api.url, &store, api.dir.join("out"), "moqt://127.0.0.1:1");

        // Act
        let result = run_with_dispatcher(args, Arc::clone(&dispatcher.client)).await;

        // Assert: the bot does not fall back to an account of its own
        let room = api.store.room_recordings("anon/room").await.unwrap();
        let last = last_heartbeat(&dispatcher);
        let error = last["error"].as_str().unwrap();
        assert!(result.is_err());
        assert!(room.is_empty());
        assert_eq!(last["state"], "failed");
        assert!(
            error.starts_with("cannot get a storage token: recorder service answered 404"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_recording_the_api_refuses_to_create_is_reported_as_failed() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = dispatcher(vec![false]).await;
        let mut args = bot_args(
            &api.url,
            &api.store_url,
            api.dir.join("out"),
            "moqt://127.0.0.1:1",
        );
        args.options = Some(r#"{"composite":true,"format":"moq"}"#.to_string());

        // Act
        let result = run_with_dispatcher(args, Arc::clone(&dispatcher.client)).await;

        // Assert
        let last = last_heartbeat(&dispatcher);
        assert!(result.is_err());
        assert_eq!(last["state"], "failed");
        assert_eq!(
            last["error"],
            r#"cannot create the recording: the recording API answered 400 Bad Request: {"error":"composite requires mp4 format"}"#
        );
    }

    #[tokio::test]
    async fn a_bot_on_another_store_leaves_no_recording() {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = dispatcher(vec![false]).await;
        let other = Url::from_directory_path(api.dir.join("other")).unwrap();
        let args = bot_args(&api.url, &other, api.dir.join("out"), "moqt://127.0.0.1:1");

        // Act
        let result = run_with_dispatcher(args, Arc::clone(&dispatcher.client)).await;

        // Assert
        let room = api.store.room_recordings("anon/room").await.unwrap();
        assert!(result.is_err());
        assert!(room.is_empty());
        assert_eq!(last_heartbeat(&dispatcher)["state"], "failed");
    }

    #[tokio::test]
    async fn a_bot_reports_that_it_is_stopping_while_it_waits_for_the_finish() {
        // Arrange: an API that answers the finish only after such a report
        let api = BotApi::run(serve_args(1, None)).await;
        let dispatcher = dispatcher(vec![false]).await;
        let args = bot_args(
            &api.url,
            &api.store_url,
            api.dir.join("out"),
            "moqt://unused",
        );
        let mut job = prepared(args, &dispatcher).await;
        job.heartbeat_interval = Duration::from_millis(10);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::clone(&dispatcher.calls);
        let _holding = HttpServer::run(listener, move |_, _| {
            let calls = Arc::clone(&calls);
            async move {
                while !calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, _, _, body)| body["state"] == "stopping")
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                empty_response(StatusCode::NO_CONTENT)
            }
        });
        job.recording = recording_at(&url, &job.key);
        let request = FinishRequest::new(FinishReport::Finished, Vec::new());

        // Act
        let finished = tokio::time::timeout(Duration::from_secs(10), job.finish(&request)).await;

        // Assert
        assert!(matches!(finished, Ok(Ok(()))));
    }
}
