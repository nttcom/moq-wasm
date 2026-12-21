use std::{
    path::{Path, PathBuf},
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
    bot_dispatcher_client::{BotDispatcherClient, BotState},
    recorder::{BroadcastOptions, Content},
    recordings::recording_id,
    relay::ServiceToken,
    room_recording::{RecordingLimits, RoomConfig, lock, record},
    room_state::{JobState, RecordingFormat, RecordingOptions, RoomRecord, RoomState},
    search_index::{SearchIndex, index_recording, indexable},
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
    let job = match prepare(args, &dispatcher).await {
        Ok(job) => job,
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
    key: RecordingKey,
    record_state: RoomRecord,
    room: RoomArgs,
    limits: RecordingLimits,
    token: ServiceToken,
    output_dir: PathBuf,
    dispatcher: Arc<BotDispatcherClient>,
    search: Option<SearchIndex>,
}

async fn prepare(args: BotArgs, dispatcher: &Arc<BotDispatcherClient>) -> Result<RecordingJob> {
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
    let token = dispatcher
        .token()
        .await
        .context("cannot get a token from bot-dispatcher")?;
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
    let launcher = composite_launcher(&args)?;
    Ok(RecordingJob {
        store,
        store_url: args.store,
        launcher,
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
    })
}

fn composite_launcher(args: &BotArgs) -> Result<JobLauncher> {
    Ok(match args.launcher {
        LauncherKind::Local => JobLauncher::Local {
            program: std::env::current_exe().context("cannot find the recorder binary")?,
        },
        LauncherKind::CloudRun => JobLauncher::CloudRun {
            job: args
                .composite_job
                .clone()
                .context("--launcher cloud-run needs --composite-job")?,
            client: reqwest::Client::new(),
            metadata_token: Arc::new(MetadataToken::new(reqwest::Client::new())),
        },
        LauncherKind::Kubernetes => {
            let path = args
                .composite_job
                .as_deref()
                .context("--launcher kubernetes needs --composite-job")?;
            let manifest = std::fs::read(path).with_context(|| format!("cannot read {path}"))?;
            JobLauncher::kubernetes(
                serde_json::from_slice(&manifest)
                    .with_context(|| format!("{path} is not a JSON Job manifest"))?,
            )?
        }
    })
}

impl RecordingJob {
    async fn record(self) -> Result<()> {
        let RoomRecord {
            id,
            namespace_prefix: prefix,
            layout,
            format,
            composite,
            ..
        } = self.record_state.clone();
        let record_state = Arc::new(Mutex::new(self.record_state));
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
            token: self.token,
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
        let result = record(config, stop, &record_state).await;
        sync.finish().await;
        let final_state = match &result {
            Ok(_) => RoomState::Finished,
            Err(error) => {
                tracing::error!(error = format!("{error:#}"), "room recording failed");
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
        if let Some(search) = &self.search
            && indexable(&finished)
        {
            let error = match tokio::time::timeout(
                Duration::from_secs(600),
                index_recording(&self.store, &self.key, search),
            )
            .await
            {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(_) => Some("search indexing timed out after 600 seconds".to_string()),
            };
            if let Some(error) = error {
                tracing::error!(recording_id = %id, error = %error, "search indexing failed");
            }
        }
        if composite {
            let composite = match &result {
                Ok(()) => {
                    launch_composite(&self.launcher, &self.key, &self.store_url, &self.output_dir)
                        .await
                }
                Err(_) => Some(JobState::Skipped("the recording failed".to_string())),
            };
            if let Some(composite) = composite {
                self.store.write_composite(&self.key, &composite).await?;
            }
        }
        result
    }
}

async fn launch_composite(
    launcher: &JobLauncher,
    key: &RecordingKey,
    store_url: &Url,
    work_dir: &Path,
) -> Option<JobState> {
    let id = key.id();
    let command = vec![
        "composite".to_string(),
        "--app".to_string(),
        key.app().to_string(),
        "--id".to_string(),
        id.to_string(),
        "--store".to_string(),
        store_url.to_string(),
        "--work-dir".to_string(),
        work_dir.display().to_string(),
    ];
    match launcher.launch(id, command, Vec::new()).await {
        Ok(()) => {
            tracing::info!(recording_id = id, "composite job launched");
            None
        }
        Err(error) => {
            tracing::error!(
                error = format!("{error:#}"),
                "cannot launch the composite job"
            );
            Some(JobState::Failed(format!(
                "cannot launch the composite job: {error:#}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{room_record, room_record_key, scratch_dir, unreachable_dispatcher};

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

        // Act
        let result = job.record().await;

        // Assert
        let written = store.read_state(&room_record_key()).await.unwrap().unwrap();
        let composite = store.read_composite(&room_record_key()).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(matches!(written.state, RoomState::Failed(_)));
        assert!((before..=now_ms()).contains(&written.updated_at_ms));
        assert!(matches!(composite, Some(JobState::Skipped(_))));
        assert!(result.is_err());
    }
}
