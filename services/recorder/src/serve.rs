use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result, ensure};
use auth_token::VtsClient;
use google_cloud::{MetadataToken, ObjectTokens};
use http_server::HttpServer;
use job_launcher::JobLauncher;
use tokio::{net::TcpListener, sync::OwnedRwLockWriteGuard};

use crate::{
    LauncherKind, ServeArgs, api_server,
    bot_recordings::BotRecordings,
    follow_ups::{FollowUps, TranscribeLaunch, VisualIndexLaunch},
    recordings::{Recordings, ReplayConfig},
    search_index::SearchIndex,
    search_retention::SearchRetentionTask,
    store::{RecordingStore, gcs_bucket},
};

pub(crate) async fn serve(args: ServeArgs) -> Result<()> {
    check_replay_limits(&args)?;
    let store = RecordingStore::open(&args.store)?;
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
    let api = RecorderApi::run(args, store, search, listener, bot);
    tracing::info!(listen_address = %listen, "recording API listening");
    http_server::shutdown_signal().await?;
    tracing::info!("shutting down");
    // Held to the end, so that no later finish starts jobs a shutdown could cut.
    let _drained = api.stop().await;
    drop(retention);
    Ok(())
}

/// Zero would refuse every replay, and more than `--max-replays` never applies.
fn check_replay_limits(args: &ServeArgs) -> Result<()> {
    if let Some(per_app) = args.max_replays_per_app {
        ensure!(
            (1..=args.max_replays).contains(&per_app),
            "--max-replays-per-app is not between 1 and --max-replays"
        );
    }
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

pub(crate) fn recordings(args: &ServeArgs, store: RecordingStore) -> Recordings {
    let replay_config = ReplayConfig {
        relay: args.relay.clone(),
        verify_certificate: !args.insecure_skip_tls_verify,
        max_replays: args.max_replays,
        max_replays_per_app: args
            .max_replays_per_app
            .unwrap_or(args.max_replays.div_ceil(2)),
        temporary_apps_url: args.temporary_apps_url.clone(),
    };
    Recordings::new(store, vts_client(args), replay_config)
}

/// Fails when the composite job of `--launcher` cannot be prepared.
pub(crate) fn follow_ups(args: &ServeArgs, store: RecordingStore) -> Result<FollowUps> {
    Ok(FollowUps {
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

/// The recording API and, on its own listener, the routes `recorder bot` calls.
/// They serve until `stop`.
pub(crate) struct RecorderApi {
    public: HttpServer,
    pub(crate) bot: Option<(HttpServer, Arc<BotRecordings>)>,
}

impl RecorderApi {
    pub(crate) fn run(
        args: ServeArgs,
        store: RecordingStore,
        search: Option<Arc<SearchIndex>>,
        listener: TcpListener,
        bot: Option<(TcpListener, FollowUps, Option<ObjectTokens>)>,
    ) -> Self {
        let bot = bot.map(|(listener, follow_ups, tokens)| {
            let vts = vts_client(&args);
            let bots = BotRecordings::new(store.clone(), vts, follow_ups, search.clone(), tokens);
            let bots = Arc::new(bots);
            (api_server::run_bot(listener, Arc::clone(&bots)), bots)
        });
        let recordings = Arc::new(recordings(&args, store));
        Self {
            public: api_server::run(listener, recordings, args.allowed_origins, search),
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
    use crate::test_support::serve_args;

    #[test]
    fn a_replay_limit_per_app_outside_1_to_max_replays_is_refused() {
        // Arrange
        let args = [None, Some(0), Some(1), Some(2), Some(3)].map(|per_app| {
            let mut args = serve_args(2, None);
            args.max_replays_per_app = per_app;
            args
        });

        // Act
        let accepted = args.map(|args| check_replay_limits(&args).is_ok());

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
