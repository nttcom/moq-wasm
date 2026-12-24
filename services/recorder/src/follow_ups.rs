//! The jobs `recorder serve` starts once a bot's recording ends.

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use clap::ValueEnum;
use google_cloud::MetadataToken;
use job_launcher::JobLauncher;
use url::Url;

use crate::{
    ServeArgs,
    room_state::{JobState, RoomRecord, RoomState},
    store::{RecordingKey, RecordingStore},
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

pub(crate) struct FollowUps {
    store: RecordingStore,
    store_url: Url,
    work_dir: PathBuf,
    composite: JobLauncher,
    transcribe: TranscribeLaunch,
    visual_index: VisualIndexLaunch,
}

enum TranscribeLaunch {
    Ready {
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

fn transcribe_launch(args: &ServeArgs) -> TranscribeLaunch {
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
            asr_url,
            asr_identity_token: args.asr_identity_token,
            launcher,
        },
        Err(error) => {
            TranscribeLaunch::Failed(format!("cannot prepare the transcribe job: {error:#}"))
        }
    }
}

fn visual_index_launch(args: &ServeArgs) -> VisualIndexLaunch {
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

impl FollowUps {
    /// Fails when the composite job of `--launcher` cannot be prepared.
    pub(crate) fn from_args(args: &ServeArgs, store: RecordingStore) -> Result<Self> {
        Ok(Self {
            store,
            store_url: args.store.clone(),
            work_dir: args.work_dir.clone(),
            composite: launcher(
                args.launcher,
                args.composite_job.as_deref(),
                "composite-job",
            )?,
            transcribe: transcribe_launch(args),
            visual_index: visual_index_launch(args),
        })
    }

    /// Starts the jobs of a recording whose final state `record` holds. Without
    /// a finished recording in the store, it only writes that they are skipped.
    /// One that cannot start is written to its state and does not hold up the
    /// others. Returns whether there is a recording to index for search.
    pub(crate) async fn launch(&self, key: &RecordingKey, record: &RoomRecord) -> bool {
        if let Some(reason) = self.nothing_to_process(key, record).await {
            self.skip(key, record, reason).await;
            return false;
        }
        if record.composite {
            self.launch_composite(key).await;
        }
        if let Some(model) = &record.transcribe
            && let Err(error) = self.launch_transcribe(key, record, model).await
        {
            tracing::error!(
                recording_id = key.id(),
                error = format!("{error:#}"),
                "cannot write the transcript state"
            );
        }
        self.launch_visual_index(key).await;
        true
    }

    /// Why no job has anything to work on, if so.
    async fn nothing_to_process(&self, key: &RecordingKey, record: &RoomRecord) -> Option<String> {
        if record.state != RoomState::Finished {
            return Some("the recording failed".to_string());
        }
        match self.store.has_manifest(key).await {
            Ok(true) => None,
            Ok(false) => Some("the recording has no manifest".to_string()),
            Err(error) => Some(format!("cannot check the recording's manifest: {error:#}")),
        }
    }

    async fn skip(&self, key: &RecordingKey, record: &RoomRecord, reason: String) {
        let id = key.id();
        tracing::warn!(recording_id = id, error = %reason, "follow-up jobs skipped");
        let skipped = JobState::Skipped(reason);
        if record.composite {
            self.write_composite_state(key, &skipped).await;
        }
        if record.transcribe.is_some()
            && let Err(error) = self.store.write_transcript_state(key, &skipped).await
        {
            tracing::error!(
                recording_id = id,
                error = format!("{error:#}"),
                "cannot write the transcript state"
            );
        }
    }

    async fn write_composite_state(&self, key: &RecordingKey, state: &JobState) {
        if let Err(error) = self.store.write_composite(key, state).await {
            tracing::error!(
                recording_id = key.id(),
                error = format!("{error:#}"),
                "cannot write the composite state"
            );
        }
    }

    fn job_command(&self, name: &str, key: &RecordingKey) -> Vec<String> {
        vec![
            name.to_string(),
            "--app".to_string(),
            key.app().to_string(),
            "--id".to_string(),
            key.id().to_string(),
            "--store".to_string(),
            self.store_url.to_string(),
            "--work-dir".to_string(),
            self.work_dir.display().to_string(),
        ]
    }

    async fn launch_composite(&self, key: &RecordingKey) {
        let id = key.id();
        let command = self.job_command("composite", key);
        match self.composite.launch(id, command, Vec::new()).await {
            Ok(()) => {
                tracing::info!(recording_id = id, "composite job launched");
            }
            Err(error) => {
                tracing::error!(
                    recording_id = id,
                    error = format!("{error:#}"),
                    "cannot launch the composite job"
                );
                let failed =
                    JobState::Failed(format!("cannot launch the composite job: {error:#}"));
                self.write_composite_state(key, &failed).await;
            }
        }
    }

    async fn launch_transcribe(
        &self,
        key: &RecordingKey,
        record: &RoomRecord,
        model: &str,
    ) -> Result<()> {
        let id = key.id();
        match &self.transcribe {
            TranscribeLaunch::Skipped(reason) => {
                tracing::warn!(
                    recording_id = id,
                    "transcription skipped because it is not configured"
                );
                self.store
                    .write_transcript_state(key, &JobState::Skipped(reason.clone()))
                    .await
            }
            TranscribeLaunch::Failed(error) => {
                self.store
                    .write_transcript_state(key, &JobState::Failed(error.clone()))
                    .await
            }
            TranscribeLaunch::Ready {
                asr_url,
                asr_identity_token,
                launcher,
            } => {
                self.store
                    .write_transcript_state(key, &JobState::Waiting)
                    .await?;
                let mut command = self.job_command("transcribe", key);
                command.extend([
                    "--asr-url".to_string(),
                    asr_url.clone(),
                    "--asr-model".to_string(),
                    model.to_string(),
                    "--asr-language".to_string(),
                    record.transcribe_language.clone(),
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
                                key,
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

    async fn launch_visual_index(&self, key: &RecordingKey) {
        let id = key.id();
        match &self.visual_index {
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
                let command = self.job_command("index-visual", key);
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
}

#[cfg(test)]
impl FollowUps {
    /// Replaces the programs that a `local` launcher runs, which is this binary.
    pub(crate) fn with_programs(
        mut self,
        composite: PathBuf,
        transcribe: PathBuf,
        visual_index: PathBuf,
    ) -> Self {
        self.composite = JobLauncher::Local { program: composite };
        if let TranscribeLaunch::Ready { launcher, .. } = &mut self.transcribe {
            *launcher = JobLauncher::Local {
                program: transcribe,
            };
        }
        if let VisualIndexLaunch::Ready { launcher } = &mut self.visual_index {
            *launcher = JobLauncher::Local {
                program: visual_index,
            };
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::serve_args;

    #[test]
    fn transcribe_launch_skips_missing_configuration() {
        // Arrange
        let mut without_url = serve_args(1, None);
        without_url.launcher = LauncherKind::Kubernetes;
        without_url.transcribe_job = Some("/etc/recorder/transcribe-job.json".to_string());
        let mut without_job = serve_args(1, None);
        without_job.launcher = LauncherKind::Kubernetes;
        without_job.asr_url = Some("http://asr.invalid".to_string());
        let mut local = serve_args(1, None);
        local.asr_url = Some("http://asr.invalid".to_string());
        local.asr_identity_token = true;

        // Act
        let missing_asr_url = transcribe_launch(&without_url);
        let missing_job = transcribe_launch(&without_job);
        let local = transcribe_launch(&local);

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

    #[test]
    fn visual_index_launch_skips_without_search_or_a_job_template() {
        // Arrange
        let search = crate::SearchArgs {
            search_qdrant_url: Some(Url::parse("http://qdrant.invalid").unwrap()),
            search_embedding_url: Some(Url::parse("http://embedding.invalid").unwrap()),
            search_qdrant_api_key: None,
        };
        let mut without_search = serve_args(1, None);
        without_search.launcher = LauncherKind::Kubernetes;
        without_search.visual_index_job = Some("/etc/recorder/visual-index-job.json".to_string());
        let mut without_template = serve_args(1, None);
        without_template.launcher = LauncherKind::Kubernetes;
        without_template.search = search.clone();
        let mut local = serve_args(1, None);
        local.search = search;

        // Act
        let skipped_search = visual_index_launch(&without_search);
        let skipped_template = visual_index_launch(&without_template);
        let ready = visual_index_launch(&local);

        // Assert
        assert!(matches!(skipped_search, VisualIndexLaunch::Skipped));
        assert!(matches!(skipped_template, VisualIndexLaunch::Skipped));
        assert!(matches!(ready, VisualIndexLaunch::Ready { .. }));
    }
}
