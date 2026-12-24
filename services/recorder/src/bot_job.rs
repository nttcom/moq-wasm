use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use clap::ValueEnum;
use google_cloud::MetadataToken;
use job_launcher::JobLauncher;
use serde_json::Value;
use tokio::sync::watch;
use url::Url;

use crate::{
    BotArgs, RoomArgs,
    bot_dispatcher_client::{BotDispatcherClient, BotState, BotToken},
    recorder::{BroadcastOptions, Content},
    recordings::recording_id,
    relay::ServiceToken,
    room_recording::{RecordingLimits, RoomConfig, RoomRecording, lock, record},
    room_state::{JobState, RecordingFormat, RecordingOptions, RoomRecord, RoomState},
    search_index::{SearchIndex, index_if_configured},
    state_sync_task::{StateSyncTask, bot_state, now_ms},
    store::{RecordingKey, RecordingStore},
    token_renewal::TokenRenewal,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum LauncherKind {
    /// The same binary as a child process.
    Local,
    /// A Cloud Run Job execution, authenticated as the service account of
    /// the instance (the metadata server).
    CloudRun,
    /// A Kubernetes Job in the namespace of this Pod, created as its
    /// service account.
    Kubernetes,
}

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
    store_url: Url,
    launcher: JobLauncher,
    transcribe: Option<TranscribeLaunch>,
    visual_index: VisualIndexLaunch,
    key: RecordingKey,
    record_state: RoomRecord,
    room: RoomArgs,
    limits: RecordingLimits,
    token: ServiceToken,
    output_dir: PathBuf,
    dispatcher: Arc<BotDispatcherClient>,
    search: Option<SearchIndex>,
}

enum TranscribeLaunch {
    Ready {
        model: String,
        language: String,
        asr_url: String,
        asr_identity_token: bool,
        launcher: JobLauncher,
    },
    Skipped(String),
    Failed(String),
}

enum VisualIndexLaunch {
    Ready { launcher: JobLauncher },
    Skipped,
    Failed(String),
}

async fn prepare(
    args: BotArgs,
    dispatcher: &Arc<BotDispatcherClient>,
) -> Result<Option<RecordingJob>> {
    let options: Value = match &args.options {
        Some(options) => serde_json::from_str(options).context("--options is not JSON")?,
        None => Value::Object(Default::default()),
    };
    let options = RecordingOptions::from_json(&options).map_err(|error| anyhow!(error))?;
    ensure!(
        !(options.composite && options.format == RecordingFormat::Moq),
        "composite requires mp4 format"
    );
    let search = SearchIndex::from_args(&args.search)?;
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
    let store = RecordingStore::open(&args.store)?;
    let id = recording_id();
    let key = RecordingKey::in_room(&args.namespace_prefix, &id)
        .context("--namespace-prefix names no app")?;
    let record_state = RoomRecord {
        id,
        namespace_prefix: args.namespace_prefix.clone(),
        layout: options.layout,
        format: options.format,
        composite: options.composite,
        transcribe_language: options.transcribe_language.clone(),
        state: RoomState::Starting,
        members: Vec::new(),
        updated_at_ms: now_ms(),
    };
    store.write_state(&record_state).await?;
    dispatcher.set_recording_id(&record_state.id);
    store.add_to_room(&record_state).await?;
    tracing::info!(
        bot_id = %args.bot_id,
        recording_id = %record_state.id,
        track_namespace_prefix = %record_state.namespace_prefix,
        "recording bot started"
    );
    let launcher = launcher(
        args.launcher,
        args.composite_job.as_deref(),
        "composite-job",
    )?;
    let transcribe = options
        .transcribe
        .map(|model| transcribe_launch(&args, model, options.transcribe_language.clone()));
    let visual_index = visual_index_launch(&args);
    Ok(Some(RecordingJob {
        store,
        store_url: args.store,
        launcher,
        transcribe,
        visual_index,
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
        search,
    }))
}

fn launcher(kind: LauncherKind, job: Option<&str>, flag: &str) -> Result<JobLauncher> {
    Ok(match kind {
        LauncherKind::Local => JobLauncher::Local {
            program: std::env::current_exe().context("cannot find the recorder binary")?,
        },
        LauncherKind::CloudRun => JobLauncher::CloudRun {
            job: job
                .with_context(|| format!("--launcher cloud-run needs --{flag}"))?
                .to_string(),
            client: reqwest::Client::new(),
            metadata_token: Arc::new(MetadataToken::new(reqwest::Client::new())),
        },
        LauncherKind::Kubernetes => {
            let path = job.with_context(|| format!("--launcher kubernetes needs --{flag}"))?;
            let manifest = std::fs::read(path).with_context(|| format!("cannot read {path}"))?;
            JobLauncher::kubernetes(
                serde_json::from_slice(&manifest)
                    .with_context(|| format!("{path} is not a JSON Job manifest"))?,
            )?
        }
    })
}

fn transcribe_launch(args: &BotArgs, model: String, language: String) -> TranscribeLaunch {
    let Some(asr_url) = args.asr_url.clone() else {
        return TranscribeLaunch::Skipped("--asr-url is not configured".to_string());
    };
    if args.launcher != LauncherKind::Local && args.transcribe_job.is_none() {
        return TranscribeLaunch::Skipped("--transcribe-job is not configured".to_string());
    }
    match launcher(
        args.launcher,
        args.transcribe_job.as_deref(),
        "transcribe-job",
    ) {
        Ok(launcher) => TranscribeLaunch::Ready {
            model,
            language,
            asr_url,
            asr_identity_token: args.asr_identity_token,
            launcher,
        },
        Err(error) => {
            TranscribeLaunch::Failed(format!("cannot prepare the transcribe job: {error:#}"))
        }
    }
}

fn visual_index_launch(args: &BotArgs) -> VisualIndexLaunch {
    if args.search.search_qdrant_url.is_none() || args.search.search_embedding_url.is_none() {
        return VisualIndexLaunch::Skipped;
    }
    if args.launcher != LauncherKind::Local && args.visual_index_job.is_none() {
        return VisualIndexLaunch::Skipped;
    }
    match launcher(
        args.launcher,
        args.visual_index_job.as_deref(),
        "visual-index-job",
    ) {
        Ok(launcher) => VisualIndexLaunch::Ready { launcher },
        Err(error) => {
            VisualIndexLaunch::Failed(format!("cannot prepare the visual index job: {error:#}"))
        }
    }
}

impl RecordingJob {
    fn job_command(&self, name: &str) -> Vec<String> {
        vec![
            name.to_string(),
            "--app".to_string(),
            self.key.app().to_string(),
            "--id".to_string(),
            self.key.id().to_string(),
            "--store".to_string(),
            self.store_url.to_string(),
            "--work-dir".to_string(),
            self.output_dir.display().to_string(),
        ]
    }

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
            self.store.clone(),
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
            },
            format,
            limits: self.limits,
            presence: format!("{prefix}/bots/{}", self.dispatcher.bot_type()),
        };
        let recording = record(config, stop, &record_state, &self.dispatcher).await;
        sync.finish().await;
        let result = match recording {
            Ok(RoomRecording::StoppedBeforeJoining) => {
                if let Err(error) = self.store.remove_recording(&self.record_state).await {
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
            Ok(RoomRecording::Recorded) => Ok(()),
            Err(error) => Err(error),
        };
        let final_state = match &result {
            Ok(()) => RoomState::Finished,
            Err(error) => {
                tracing::error!(recording_id = %id, error = format!("{error:#}"), "room recording failed");
                RoomState::Failed(format!("{error:#}"))
            }
        };
        let finished = {
            let mut record_state = lock(&record_state);
            record_state.state = final_state;
            record_state.updated_at_ms = now_ms();
            record_state.clone()
        };
        self.store.write_state(&finished).await?;
        let error = match &finished.state {
            RoomState::Failed(error) => Some(error.as_str()),
            _ => None,
        };
        if let Err(error) = self
            .dispatcher
            .heartbeat(bot_state(&finished.state), error)
            .await
        {
            tracing::warn!(
                error = format!("{error:#}"),
                "cannot report the end to bot-dispatcher"
            );
        }
        tracing::info!(recording_id = %id, bot_state = ?bot_state(&finished.state), error, "recording job finished");
        self.launch_follow_ups(&result).await;
        result
    }

    async fn launch_follow_ups(&self, result: &Result<()>) {
        if self.record_state.composite
            && let Err(error) = self.write_composite_state(result).await
        {
            tracing::error!(
                recording_id = self.key.id(),
                error = format!("{error:#}"),
                "cannot write the composite state"
            );
        }
        if let Some(transcribe) = &self.transcribe
            && let Err(error) = self.write_transcript_state(transcribe, result).await
        {
            tracing::error!(
                recording_id = self.key.id(),
                error = format!("{error:#}"),
                "cannot write the transcript state"
            );
        }
        self.launch_visual_index(&self.visual_index, result).await;
        index_if_configured(&self.store, &self.key, self.search.as_ref()).await;
    }

    async fn launch_visual_index(&self, visual_index: &VisualIndexLaunch, result: &Result<()>) {
        let id = self.key.id();
        if result.is_err() {
            tracing::warn!(
                recording_id = id,
                "visual index skipped because the recording failed"
            );
            return;
        }
        match visual_index {
            VisualIndexLaunch::Skipped => {
                tracing::debug!(
                    recording_id = id,
                    "visual index skipped because it is not configured"
                );
            }
            VisualIndexLaunch::Failed(error) => {
                tracing::error!(
                    recording_id = id,
                    error = %error,
                    "cannot launch the visual index job"
                );
            }
            VisualIndexLaunch::Ready { launcher } => {
                let command = self.job_command("index-visual");
                match launcher.launch(id, command, Vec::new()).await {
                    Ok(()) => {
                        tracing::info!(recording_id = id, "visual index job launched");
                    }
                    Err(error) => {
                        tracing::error!(
                            recording_id = id,
                            error = format!("{error:#}"),
                            "cannot launch the visual index job"
                        );
                    }
                }
            }
        }
    }

    async fn write_composite_state(&self, result: &Result<()>) -> Result<()> {
        let composite = match result {
            Ok(()) => self.launch_composite().await,
            Err(_) => Some(JobState::Skipped("the recording failed".to_string())),
        };
        if let Some(composite) = composite {
            self.store.write_composite(&self.key, &composite).await?;
        }
        Ok(())
    }

    async fn launch_composite(&self) -> Option<JobState> {
        let id = self.key.id();
        let command = self.job_command("composite");
        match self.launcher.launch(id, command, Vec::new()).await {
            Ok(()) => {
                tracing::info!(recording_id = id, "composite job launched");
                None
            }
            Err(error) => {
                tracing::error!(
                    recording_id = id,
                    error = format!("{error:#}"),
                    "cannot launch the composite job"
                );
                Some(JobState::Failed(format!(
                    "cannot launch the composite job: {error:#}"
                )))
            }
        }
    }

    async fn write_transcript_state(
        &self,
        transcribe: &TranscribeLaunch,
        result: &Result<()>,
    ) -> Result<()> {
        let id = self.key.id();
        if result.is_err() {
            return self
                .store
                .write_transcript_state(
                    &self.key,
                    &JobState::Skipped("the recording failed".to_string()),
                )
                .await;
        }
        match transcribe {
            TranscribeLaunch::Skipped(reason) => {
                tracing::warn!(
                    recording_id = id,
                    "transcription skipped because it is not configured"
                );
                self.store
                    .write_transcript_state(&self.key, &JobState::Skipped(reason.clone()))
                    .await
            }
            TranscribeLaunch::Failed(error) => {
                self.store
                    .write_transcript_state(&self.key, &JobState::Failed(error.clone()))
                    .await
            }
            TranscribeLaunch::Ready {
                model,
                language,
                asr_url,
                asr_identity_token,
                launcher,
            } => {
                self.store
                    .write_transcript_state(&self.key, &JobState::Waiting)
                    .await?;
                let mut command = self.job_command("transcribe");
                command.extend([
                    "--asr-url".to_string(),
                    asr_url.clone(),
                    "--asr-model".to_string(),
                    model.clone(),
                    "--asr-language".to_string(),
                    language.clone(),
                ]);
                if *asr_identity_token {
                    command.push("--asr-identity-token".to_string());
                }
                match launcher.launch(id, command, Vec::new()).await {
                    Ok(()) => {
                        tracing::info!(recording_id = id, "transcribe job launched");
                    }
                    Err(error) => {
                        tracing::error!(
                            recording_id = id,
                            error = format!("{error:#}"),
                            "cannot launch the transcribe job"
                        );
                        self.store
                            .write_transcript_state(
                                &self.key,
                                &JobState::Failed(format!(
                                    "cannot launch the transcribe job: {error:#}"
                                )),
                            )
                            .await?;
                    }
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::test_support::{
        ErrorLogs, FakeBotDispatcherOptions, FakeHeartbeatReply, fake_bot_dispatcher_with,
        namespace_accepting_relay, room_record, room_record_key, scratch_dir,
        unreachable_dispatcher,
    };

    fn bot_args(
        launcher: LauncherKind,
        transcribe_job: Option<&str>,
        asr_url: Option<&str>,
    ) -> BotArgs {
        BotArgs {
            bot_type: "recorder".to_string(),
            bot_id: "bot".to_string(),
            bot_dispatcher_url: "http://127.0.0.1:1".to_string(),
            namespace_prefix: "anon/room".to_string(),
            grace_seconds: 60,
            max_seconds: 60,
            options: None,
            store: Url::parse("file:///tmp/store").unwrap(),
            output_dir: PathBuf::from("out"),
            room: RoomArgs {
                relay: "moqt://127.0.0.1:1".to_string(),
                segment_seconds: None,
                max_video_height: 720,
                insecure_skip_tls_verify: false,
            },
            launcher,
            composite_job: None,
            transcribe_job: transcribe_job.map(str::to_string),
            visual_index_job: None,
            asr_url: asr_url.map(str::to_string),
            asr_identity_token: false,
            search: crate::SearchArgs {
                search_qdrant_url: None,
                search_embedding_url: None,
                search_qdrant_api_key: None,
            },
        }
    }

    fn recording_job(
        dir: &Path,
        store: RecordingStore,
        store_url: Url,
        relay: String,
        launcher: JobLauncher,
        transcribe: Option<TranscribeLaunch>,
    ) -> RecordingJob {
        RecordingJob {
            store,
            store_url,
            launcher,
            transcribe,
            visual_index: VisualIndexLaunch::Skipped,
            search: None,
            key: room_record_key(),
            record_state: room_record(RoomState::Starting),
            room: RoomArgs {
                relay,
                segment_seconds: None,
                max_video_height: 720,
                insecure_skip_tls_verify: true,
            },
            limits: RecordingLimits {
                max_duration: Duration::ZERO,
                empty_room_timeout: Duration::from_secs(60),
            },
            token: ServiceToken {
                token: None,
                renewal: None,
            },
            output_dir: dir.join("out"),
            dispatcher: unreachable_dispatcher(),
        }
    }

    #[cfg(unix)]
    fn fake_job(dir: &Path, args_file: &Path) -> JobLauncher {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join("fake-job.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{args}.tmp\" && mv \"{args}.tmp\" \"{args}\"\n",
            args = args_file.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        JobLauncher::Local { program: script }
    }

    #[cfg(unix)]
    async fn wait_for_args(path: &Path) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(path).await {
                    return text.lines().map(str::to_string).collect();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_failed_recording_is_written_as_failed_with_the_time_of_its_end() {
        // Arrange: a relay URL scheme no transport opens
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(&dir).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let job = RecordingJob {
            store: store.clone(),
            store_url,
            launcher: JobLauncher::Local {
                program: PathBuf::from("unused"),
            },
            transcribe: Some(TranscribeLaunch::Ready {
                model: "cohere-transcribe-2".to_string(),
                language: "ja".to_string(),
                asr_url: "http://asr.invalid".to_string(),
                asr_identity_token: false,
                launcher: JobLauncher::Local {
                    program: PathBuf::from("unused"),
                },
            }),
            visual_index: VisualIndexLaunch::Skipped,
            key: room_record_key(),
            record_state: RoomRecord {
                composite: true,
                ..room_record(RoomState::Starting)
            },
            room: RoomArgs {
                relay: "http://127.0.0.1:4433".to_string(),
                segment_seconds: None,
                max_video_height: 720,
                insecure_skip_tls_verify: false,
            },
            limits: RecordingLimits {
                max_duration: Duration::from_secs(60),
                empty_room_timeout: Duration::from_secs(60),
            },
            token: ServiceToken {
                token: None,
                renewal: None,
            },
            output_dir: dir.join("out"),
            dispatcher: unreachable_dispatcher(),
            search: None,
        };
        let before = now_ms();

        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = job.record().await;

        // Assert
        let written = store.read_state(&room_record_key()).await.unwrap().unwrap();
        let composite = store.read_composite(&room_record_key()).await.unwrap();
        let transcript = store
            .read_transcript_state(&room_record_key())
            .await
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(matches!(written.state, RoomState::Failed(_)));
        assert!((before..=now_ms()).contains(&written.updated_at_ms));
        assert!(matches!(composite, Some(JobState::Skipped(_))));
        assert!(matches!(transcript, Some(JobState::Skipped(_))));
        assert!(result.is_err());
        assert_eq!(
            errors.take(),
            [(
                "room recording failed".to_string(),
                Some(room_record_key().id().to_string())
            )]
        );
    }

    #[test]
    fn transcribe_launch_skips_missing_configuration() {
        // Act
        let missing_asr_url = transcribe_launch(
            &bot_args(
                LauncherKind::Kubernetes,
                Some("/etc/recorder/transcribe-job.json"),
                None,
            ),
            "cohere-transcribe-2".to_string(),
            "ja".to_string(),
        );
        let missing_job = transcribe_launch(
            &bot_args(LauncherKind::Kubernetes, None, Some("http://asr.invalid")),
            "cohere-transcribe-2".to_string(),
            "ja".to_string(),
        );
        let mut local_args = bot_args(LauncherKind::Local, None, Some("http://asr.invalid"));
        local_args.asr_identity_token = true;
        let local = transcribe_launch(
            &local_args,
            "cohere-transcribe-2".to_string(),
            "ja".to_string(),
        );

        // Assert
        assert!(matches!(
            missing_asr_url,
            TranscribeLaunch::Skipped(reason) if reason == "--asr-url is not configured"
        ));
        assert!(matches!(
            missing_job,
            TranscribeLaunch::Skipped(reason) if reason == "--transcribe-job is not configured"
        ));
        assert!(matches!(
            local,
            TranscribeLaunch::Ready {
                asr_identity_token: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn an_unconfigured_transcription_is_written_as_skipped() {
        // Arrange
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let transcribe = transcribe_launch(
            &bot_args(
                LauncherKind::Kubernetes,
                Some("/etc/recorder/transcribe-job.json"),
                None,
            ),
            "cohere-transcribe-2".to_string(),
            "ja".to_string(),
        );
        let job = recording_job(
            &dir,
            store.clone(),
            store_url,
            namespace_accepting_relay().await.url,
            JobLauncher::Local {
                program: PathBuf::from("unused"),
            },
            Some(transcribe),
        );

        // Act
        let result = job.record().await;

        // Assert
        let transcript = store
            .read_transcript_state(&room_record_key())
            .await
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert_eq!(
            transcript,
            Some(JobState::Skipped("--asr-url is not configured".to_string()))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_recording_launches_follow_ups_before_indexing() {
        // Arrange: a finished MoQ recording with live captions, a launcher that records its args, and a held embedding request
        let dir = scratch_dir();
        let args_file = dir.join("args.txt");
        let launcher = fake_job(&dir, &args_file);
        let (store, _) =
            crate::test_support::recorded_meeting_with_store(vec![serde_json::json!([
                crate::test_support::transcript_record(1_000, "alice"),
            ])])
            .await;
        let state = RoomRecord {
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Finished)
        };
        store.write_state(&state).await.unwrap();
        let server =
            crate::test_support::fake_search_server(crate::search_index::EMBEDDING_DIMENSIONS)
                .await;
        let _release = server.hold_embeddings();
        let mut job = recording_job(
            &dir,
            store.clone(),
            Url::parse("file:///tmp/store").unwrap(),
            namespace_accepting_relay().await.url,
            launcher.clone(),
            Some(TranscribeLaunch::Ready {
                model: "cohere-transcribe-2".to_string(),
                language: "ja".to_string(),
                asr_url: "http://asr.example".to_string(),
                asr_identity_token: false,
                launcher,
            }),
        );
        job.record_state = state;
        job.search = Some(crate::test_support::search_index(&server));

        // Act
        let task = tokio::spawn(async move {
            job.launch_follow_ups(&Ok(())).await;
        });
        let args = wait_for_args(&args_file).await;

        // Assert: the transcribe launch happens while indexing waits for the embedding answer
        assert!(!task.is_finished());
        assert_eq!(args.first().map(String::as_str), Some("transcribe"));
        task.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_recording_launches_the_transcribe_job() {
        // Arrange
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let args_file = dir.join("args.txt");
        let launcher = fake_job(&dir, &args_file);
        let job = recording_job(
            &dir,
            store.clone(),
            store_url.clone(),
            namespace_accepting_relay().await.url,
            JobLauncher::Local {
                program: PathBuf::from("unused"),
            },
            Some(TranscribeLaunch::Ready {
                model: "cohere-transcribe-2".to_string(),
                language: "en".to_string(),
                asr_url: "http://asr.example".to_string(),
                asr_identity_token: true,
                launcher,
            }),
        );
        let work_dir = dir.join("out").display().to_string();

        // Act
        let result = job.record().await;
        let args = wait_for_args(&args_file).await;

        // Assert
        let transcript = store
            .read_transcript_state(&room_record_key())
            .await
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert_eq!(transcript, Some(JobState::Waiting));
        assert_eq!(
            args,
            vec![
                "transcribe".to_string(),
                "--app".to_string(),
                "anon".to_string(),
                "--id".to_string(),
                "id".to_string(),
                "--store".to_string(),
                store_url.to_string(),
                "--work-dir".to_string(),
                work_dir,
                "--asr-url".to_string(),
                "http://asr.example".to_string(),
                "--asr-model".to_string(),
                "cohere-transcribe-2".to_string(),
                "--asr-language".to_string(),
                "en".to_string(),
                "--asr-identity-token".to_string(),
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_transcribe_launch_is_written_as_failed() {
        // Arrange
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let job = recording_job(
            &dir,
            store.clone(),
            store_url,
            namespace_accepting_relay().await.url,
            JobLauncher::Local {
                program: PathBuf::from("unused"),
            },
            Some(TranscribeLaunch::Ready {
                model: "cohere-transcribe-2".to_string(),
                language: "ja".to_string(),
                asr_url: "http://asr.example".to_string(),
                asr_identity_token: false,
                launcher: JobLauncher::Local {
                    program: dir.join("missing"),
                },
            }),
        );

        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = job.record().await;

        // Assert
        let transcript = store
            .read_transcript_state(&room_record_key())
            .await
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert!(matches!(
            transcript,
            Some(JobState::Failed(error)) if error.starts_with("cannot launch the transcribe job:")
        ));
        assert_eq!(
            errors.take(),
            [(
                "cannot launch the transcribe job".to_string(),
                Some(room_record_key().id().to_string())
            )]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_composite_does_not_block_transcription() {
        // Arrange
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let args_file = dir.join("args.txt");
        let launcher = fake_job(&dir, &args_file);
        let mut job = recording_job(
            &dir,
            store.clone(),
            store_url,
            namespace_accepting_relay().await.url,
            JobLauncher::Local {
                program: dir.join("missing"),
            },
            Some(TranscribeLaunch::Ready {
                model: "cohere-transcribe-2".to_string(),
                language: "ja".to_string(),
                asr_url: "http://asr.example".to_string(),
                asr_identity_token: false,
                launcher,
            }),
        );
        job.record_state.composite = true;

        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = job.record().await;
        let args = wait_for_args(&args_file).await;

        // Assert
        let composite = store.read_composite(&room_record_key()).await.unwrap();
        let transcript = store
            .read_transcript_state(&room_record_key())
            .await
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert!(matches!(composite, Some(JobState::Failed(_))));
        assert_eq!(transcript, Some(JobState::Waiting));
        assert_eq!(args.first().map(String::as_str), Some("transcribe"));
        assert_eq!(
            errors.take(),
            [(
                "cannot launch the composite job".to_string(),
                Some(room_record_key().id().to_string())
            )]
        );
    }

    #[tokio::test]
    async fn a_stop_before_the_join_leaves_no_recording_and_reports_finished() {
        // Arrange
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let dispatcher = fake_bot_dispatcher_with(
            Some("key"),
            None,
            FakeBotDispatcherOptions {
                token_ended: false,
                heartbeats: vec![
                    FakeHeartbeatReply::Stop(false),
                    FakeHeartbeatReply::Stop(true),
                ],
            },
        )
        .await;
        dispatcher.client.set_recording_id("id");
        let relay = namespace_accepting_relay().await;
        let args_file = dir.join("args.txt");
        let launcher = fake_job(&dir, &args_file);
        let mut job = recording_job(
            &dir,
            store.clone(),
            store_url,
            relay.url.clone(),
            launcher.clone(),
            Some(TranscribeLaunch::Ready {
                model: "cohere-transcribe-2".to_string(),
                language: "ja".to_string(),
                asr_url: "http://asr.invalid".to_string(),
                asr_identity_token: false,
                launcher: launcher.clone(),
            }),
        );
        job.visual_index = VisualIndexLaunch::Ready { launcher };
        job.record_state.composite = true;
        job.dispatcher = Arc::clone(&dispatcher.client);
        store.write_state(&job.record_state).await.unwrap();
        store.add_to_room(&job.record_state).await.unwrap();

        // Act
        let result = job.record().await;

        // Assert
        let state = store.read_state(&room_record_key()).await.unwrap();
        let room = store.room_recordings("anon/room").await.unwrap();
        let requests = relay.requests.lock().unwrap().clone();
        let calls = dispatcher.calls.lock().unwrap();
        let last = calls.last().expect("a final heartbeat");
        let last_path = last.0.clone();
        let last_body = last.3.clone();
        drop(calls);
        let job_launched = args_file.exists();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert!(state.is_none());
        assert!(room.is_empty());
        assert!(requests.is_empty());
        assert!(!job_launched);
        assert_eq!(last_path, "/bots/recorder/b1/heartbeat");
        assert_eq!(last_body["state"], "finished");
        assert!(last_body.get("output").is_none());
    }

    #[tokio::test]
    async fn a_cancelled_bot_creates_nothing_and_ends_ok() {
        // Arrange
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let dispatcher = fake_bot_dispatcher_with(
            Some("key"),
            None,
            FakeBotDispatcherOptions {
                token_ended: true,
                ..Default::default()
            },
        )
        .await;
        let mut args = bot_args(LauncherKind::Local, None, None);
        args.store = store_url;
        args.output_dir = dir.join("out");

        // Act
        let result = run_with_dispatcher(args, Arc::clone(&dispatcher.client)).await;

        // Assert
        let state = store.read_state(&room_record_key()).await.unwrap();
        let room = store.room_recordings("anon/room").await.unwrap();
        let calls = dispatcher.calls.lock().unwrap();
        let paths: Vec<String> = calls.iter().map(|(path, ..)| path.clone()).collect();
        drop(calls);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert!(state.is_none());
        assert!(room.is_empty());
        assert_eq!(paths, ["/bots/recorder/b1/token"]);
    }

    #[tokio::test]
    async fn a_stop_after_joining_keeps_the_finished_recording() {
        // Arrange: the first poll and the check before the join go through, and
        // the next poll asks to stop
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let dispatcher = fake_bot_dispatcher_with(
            Some("key"),
            None,
            FakeBotDispatcherOptions {
                token_ended: false,
                heartbeats: vec![
                    FakeHeartbeatReply::Stop(false),
                    FakeHeartbeatReply::Stop(false),
                    FakeHeartbeatReply::Stop(true),
                ],
            },
        )
        .await;
        let relay = namespace_accepting_relay().await;
        let mut job = recording_job(
            &dir,
            store.clone(),
            store_url,
            relay.url.clone(),
            JobLauncher::Local {
                program: PathBuf::from("unused"),
            },
            None,
        );
        job.limits.max_duration = Duration::from_secs(60);
        job.dispatcher = Arc::clone(&dispatcher.client);
        store.write_state(&job.record_state).await.unwrap();
        store.add_to_room(&job.record_state).await.unwrap();

        // Act
        let result = job.record().await;

        // Assert
        let state = store.read_state(&room_record_key()).await.unwrap().unwrap();
        let room = store.room_recordings("anon/room").await.unwrap();
        let requests = relay.requests.lock().unwrap().clone();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert_eq!(state.state, RoomState::Finished);
        assert_eq!(room, [room_record_key()]);
        assert_eq!(requests, ["SUBSCRIBE_NAMESPACE", "PUBLISH_NAMESPACE"]);
    }

    #[test]
    fn visual_index_launch_skips_without_search_or_a_job_template() {
        // Arrange
        let mut without_search = bot_args(
            LauncherKind::Kubernetes,
            Some("/etc/recorder/transcribe-job.json"),
            None,
        );
        without_search.visual_index_job = Some("/etc/recorder/visual-index-job.json".to_string());
        let mut without_template = bot_args(
            LauncherKind::Kubernetes,
            Some("/etc/recorder/transcribe-job.json"),
            None,
        );
        without_template.search = crate::SearchArgs {
            search_qdrant_url: Some(Url::parse("http://qdrant.invalid").unwrap()),
            search_embedding_url: Some(Url::parse("http://embedding.invalid").unwrap()),
            search_qdrant_api_key: None,
        };
        let mut local = bot_args(LauncherKind::Local, None, None);
        local.search = without_template.search.clone();

        // Act
        let skipped_search = visual_index_launch(&without_search);
        let skipped_template = visual_index_launch(&without_template);
        let ready = visual_index_launch(&local);

        // Assert
        assert!(matches!(skipped_search, VisualIndexLaunch::Skipped));
        assert!(matches!(skipped_template, VisualIndexLaunch::Skipped));
        assert!(matches!(ready, VisualIndexLaunch::Ready { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_recording_launches_the_visual_index_job() {
        // Arrange
        let dir = scratch_dir();
        let store_url = Url::from_directory_path(dir.join("store")).unwrap();
        let store = RecordingStore::open(&store_url).unwrap();
        let args_file = dir.join("args.txt");
        let launcher = fake_job(&dir, &args_file);
        let mut job = recording_job(
            &dir,
            store.clone(),
            store_url.clone(),
            namespace_accepting_relay().await.url,
            JobLauncher::Local {
                program: PathBuf::from("unused"),
            },
            None,
        );
        job.visual_index = VisualIndexLaunch::Ready { launcher };
        let work_dir = dir.join("out").display().to_string();

        // Act
        let result = job.record().await;
        let args = wait_for_args(&args_file).await;

        // Assert
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok());
        assert_eq!(
            args,
            vec![
                "index-visual".to_string(),
                "--app".to_string(),
                "anon".to_string(),
                "--id".to_string(),
                "id".to_string(),
                "--store".to_string(),
                store_url.to_string(),
                "--work-dir".to_string(),
                work_dir,
            ]
        );
    }
}
