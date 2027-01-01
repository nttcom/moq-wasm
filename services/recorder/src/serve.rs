use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use auth_token::{AppLimit, VtsClient};
use google_cloud::{MetadataToken, ObjectTokens};
use http_server::HttpServer;
use job_launcher::JobLauncher;
use tokio::{net::TcpListener, sync::OwnedRwLockWriteGuard};

use crate::{
    LauncherKind, ServeArgs, api_server,
    bot_recordings::BotRecordings,
    follow_ups::{FollowUps, TranscribeLaunch},
    recordings::{Recordings, ReplayConfig},
    search_index::SearchIndex,
    search_retention::SearchRetentionTask,
    store::{RecordingStore, gcs_bucket},
};

pub(crate) async fn serve(args: ServeArgs) -> Result<()> {
    let store = RecordingStore::open(&args.store)?;
    let recordings = recordings(&args, store.clone())?;
    let search = args.search.to_index()?.map(Arc::new);
    let listen = args.listen;
    let retention = search
        .as_ref()
        .map(|search| SearchRetentionTask::run(Arc::clone(search), args.search_retention_days));
    let listener = bind(listen).await?;
    let mut bot = None;
    if let Some(address) = args.bot_listen {
        let follow_ups = follow_ups(&args, store.clone())?;
        // Other stores are written by the bot directly.
        let tokens = gcs_bucket(&args.store)
            .map(|bucket| ObjectTokens::new(reqwest::Client::new(), bucket.to_string()));
        bot = Some((bind(address).await?, follow_ups, tokens));
        tracing::info!(listen_address = %address, "recording bot API listening");
    }
    let api = RecorderApi::run(args, recordings, store, search, listener, bot);
    tracing::info!(listen_address = %listen, "recording API listening");
    http_server::shutdown_signal().await?;
    tracing::info!("shutting down");
    // Held to the end, so that no later finish starts jobs a shutdown could cut.
    let _drained = api.stop().await;
    drop(retention);
    Ok(())
}

async fn bind(address: SocketAddr) -> Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on {address}"))
}

/// The client of `--auth-vts-url`, or `None` with `--insecure-skip-auth`.
fn vts_client(args: &ServeArgs) -> Option<VtsClient> {
    (!args.insecure_skip_auth).then(|| {
        // clap requires `--auth-vts-url` unless `--insecure-skip-auth`.
        let url = args
            .auth_vts_url
            .clone()
            .expect("--auth-vts-url without --insecure-skip-auth");
        VtsClient::new(url)
    })
}

/// Fails when `--max-replays-per-app` is out of range.
pub(crate) fn recordings(args: &ServeArgs, store: RecordingStore) -> Result<Recordings> {
    let replay_config = ReplayConfig {
        relay: args.relay.clone(),
        verify_certificate: !args.insecure_skip_tls_verify,
        // Zero would refuse every replay, and more than `--max-replays` never applies.
        replay_limit: AppLimit::new(args.max_replays, args.max_replays_per_app)
            .context("--max-replays-per-app is not between 1 and --max-replays")?,
        temporary_apps_url: args.temporary_apps_url.clone(),
    };
    Ok(Recordings::new(store, vts_client(args), replay_config))
}

/// Fails when a job of `--launcher` cannot be prepared: the composite job, and
/// the transcribe and visual index jobs that are not skipped.
pub(crate) fn follow_ups(args: &ServeArgs, store: RecordingStore) -> Result<FollowUps> {
    Ok(FollowUps {
        store,
        store_url: args.store.clone(),
        work_dir: args.work_dir.clone(),
        composite: launcher(
            args.launcher,
            args.composite_job.as_deref(),
            "composite-job",
        )
        .context("cannot prepare the composite job")?,
        transcribe: transcribe_launch(args)?,
        visual_index: visual_index_launch(args)?,
    })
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

fn transcribe_launch(args: &ServeArgs) -> Result<TranscribeLaunch> {
    let Some(asr_url) = args.asr_url.clone() else {
        return Ok(TranscribeLaunch::Skipped(
            "--asr-url is not configured".to_string(),
        ));
    };
    if args.launcher != LauncherKind::Local && args.transcribe_job.is_none() {
        return Ok(TranscribeLaunch::Skipped(
            "--transcribe-job is not configured".to_string(),
        ));
    }
    let launcher = launcher(
        args.launcher,
        args.transcribe_job.as_deref(),
        "transcribe-job",
    )
    .context("cannot prepare the transcribe job")?;
    Ok(TranscribeLaunch::Ready {
        asr_url,
        asr_identity_token: args.asr_identity_token,
        launcher,
    })
}

fn visual_index_launch(args: &ServeArgs) -> Result<Option<JobLauncher>> {
    if args.search.search_qdrant_url.is_none() || args.search.search_embedding_url.is_none() {
        return Ok(None);
    }
    if args.launcher != LauncherKind::Local && args.visual_index_job.is_none() {
        return Ok(None);
    }
    let launcher = launcher(
        args.launcher,
        args.visual_index_job.as_deref(),
        "visual-index-job",
    )
    .context("cannot prepare the visual index job")?;
    Ok(Some(launcher))
}

/// The recording API and, on its own listener, the routes `recorder bot` calls.
/// They serve until `stop`.
pub(crate) struct RecorderApi {
    public: HttpServer,
    pub(crate) bot: Option<(HttpServer, Arc<BotRecordings>)>,
}

impl RecorderApi {
    pub(crate) fn run(
        args: ServeArgs,
        recordings: Recordings,
        store: RecordingStore,
        search: Option<Arc<SearchIndex>>,
        listener: TcpListener,
        bot: Option<(TcpListener, FollowUps, Option<ObjectTokens>)>,
    ) -> Self {
        let bot = bot.map(|(listener, follow_ups, tokens)| {
            let vts = vts_client(&args);
            let bots = BotRecordings::new(store, vts, follow_ups, search.clone(), tokens);
            let bots = Arc::new(bots);
            (api_server::run_bot(listener, Arc::clone(&bots)), bots)
        });
        Self {
            public: api_server::run(listener, Arc::new(recordings), args.allowed_origins, search),
            bot,
        }
    }

    /// Drains the requests in progress, then waits for the finishes under way to
    /// start their jobs.
    pub(crate) async fn stop(self) -> Option<OwnedRwLockWriteGuard<()>> {
        let bot = async {
            let (server, bots) = self.bot?;
            server.drain().await;
            Some(bots.drain().await)
        };
        tokio::join!(self.public.drain(), bot).1
    }
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::*;
    use crate::test_support::{scratch_dir, serve_args};

    #[test]
    fn a_replay_limit_per_app_outside_1_to_max_replays_is_refused() {
        // Arrange
        let args = [None, Some(0), Some(1), Some(2), Some(3)].map(|per_app| {
            let mut args = serve_args(2, None);
            args.max_replays_per_app = per_app;
            args
        });

        // Act
        let store = RecordingStore::open(&args[0].store).unwrap();
        let accepted = args.map(|args| recordings(&args, store.clone()).is_ok());

        // Assert
        assert_eq!(accepted, [true, false, true, true, false]);
    }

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
        let missing_asr_url = transcribe_launch(&without_url).unwrap();
        let missing_job = transcribe_launch(&without_job).unwrap();
        let local = transcribe_launch(&local).unwrap();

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
        let skipped_search = visual_index_launch(&without_search).unwrap();
        let skipped_template = visual_index_launch(&without_template).unwrap();
        let ready = visual_index_launch(&local).unwrap();

        // Assert
        assert!(skipped_search.is_none());
        assert!(skipped_template.is_none());
        assert!(ready.is_some());
    }

    #[test]
    fn a_job_manifest_that_is_not_json_fails_follow_ups() {
        // Arrange: the composite job, which is prepared first, has a good manifest
        let dir = scratch_dir();
        let manifest = dir.join("job.json");
        let job = r#"{"metadata":{},"spec":{"template":{"spec":{"containers":[{}]}}}}"#;
        std::fs::write(&manifest, job).unwrap();
        let broken = dir.join("broken.json");
        std::fs::write(&broken, "not JSON").unwrap();
        let kubernetes = || {
            let mut args = serve_args(1, None);
            args.launcher = LauncherKind::Kubernetes;
            args.composite_job = Some(manifest.display().to_string());
            args
        };
        let mut transcribe = kubernetes();
        transcribe.asr_url = Some("http://asr.invalid".to_string());
        transcribe.transcribe_job = Some(broken.display().to_string());
        let mut visual_index = kubernetes();
        visual_index.search = crate::SearchArgs {
            search_qdrant_url: Some(Url::parse("http://qdrant.invalid").unwrap()),
            search_embedding_url: Some(Url::parse("http://embedding.invalid").unwrap()),
            search_qdrant_api_key: None,
        };
        visual_index.visual_index_job = Some(broken.display().to_string());
        let store = RecordingStore::open(&transcribe.store).unwrap();

        // Act
        let [transcribe, visual_index] = [transcribe, visual_index].map(|args| {
            let error = follow_ups(&args, store.clone()).err();
            format!("{:#}", error.expect("follow_ups failed"))
        });

        // Assert
        let cause = format!("{} is not a JSON Job manifest", broken.display());
        assert!(
            transcribe.starts_with(&format!("cannot prepare the transcribe job: {cause}")),
            "{transcribe}"
        );
        assert!(
            visual_index.starts_with(&format!("cannot prepare the visual index job: {cause}")),
            "{visual_index}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
