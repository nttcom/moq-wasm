mod api_auth;
mod api_server;
mod archive;
mod archive_chunks;
mod archive_reader;
mod archive_receiver;
mod bot_dispatcher_client;
mod bot_job;
mod bot_recordings;
mod composite;
mod composite_job;
mod file_writer;
mod follow_ups;
mod index_job;
mod manifest;
mod pipeline;
mod record_job;
mod recorder;
mod recording;
mod recording_api;
mod recording_clock;
mod recordings;
mod relay;
mod replay;
mod replay_stream;
mod retry;
mod room_recording;
mod room_state;
mod scoped_credentials;
mod search_index;
mod search_retention;
mod serve;
mod state_sync_task;
mod store;
#[cfg(test)]
mod test_support;
mod token_renewal;
mod track_list;
mod transcribe;
mod transcribe_job;
mod transcript;
mod upload_task;
mod visual_index;
mod vod;
mod work_dir;

use std::{ffi::OsString, net::SocketAddr, path::PathBuf, process::ExitCode};

use anyhow::{Result, bail};
use clap::{Parser, ValueEnum};

use crate::{recording::Layout, search_index::SearchIndex, transcribe::valid_language};

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "Record an MSF broadcast from a MoQT relay into fragmented MP4",
    after_help = "`recorder serve` serves an HTTP API that lists and replays room recordings; see `recorder serve --help`."
)]
pub(crate) struct Args {
    /// MoQT relay URL (`moqt://` for QUIC, `https://` for WebTransport, `wss://` for WebSocket)
    #[arg(long, env = "MOQT_URL")]
    pub(crate) relay: String,

    /// Namespace of the broadcast, e.g. anon/live/test
    #[arg(long)]
    pub(crate) namespace: String,

    /// Name of the LOC video track listed in the catalog; without it the
    /// recorder picks the main source's by `--max-video-height`
    #[arg(long)]
    pub(crate) video_track: Option<String>,

    /// Without `--video-track`, record the main source's tallest video track
    /// at most this high, or the shortest one when all are taller
    #[arg(
        long,
        value_name = "PIXELS",
        default_value_t = 720,
        conflicts_with = "video_track"
    )]
    pub(crate) max_video_height: u32,

    /// Name of the LOC audio track listed in the catalog; defaults to the
    /// main source's decodable audio track with the highest bitrate
    #[arg(long)]
    pub(crate) audio_track: Option<String>,

    /// Print the catalog's LOC tracks and exit instead of recording
    #[arg(long)]
    pub(crate) list_tracks: bool,

    /// Output file; defaults to `<namespace>-<Unix seconds>.mp4` in the current
    /// directory. With `--layout per-track` each track goes to `<stem>-<track>.mp4`
    #[arg(long)]
    pub(crate) output: Option<PathBuf>,

    /// Record LOC objects and catalog updates as a JSON Lines archive
    #[arg(long, conflicts_with_all = ["segment_seconds", "from_cache", "list_tracks"])]
    pub(crate) archive: bool,

    /// Whether the video and the audio share one file or each track gets its own
    #[arg(long, value_enum, default_value_t = Layout::Combined)]
    pub(crate) layout: Layout,

    /// Start with what the relay or the publisher still caches, then continue live
    #[arg(long)]
    pub(crate) from_cache: bool,

    /// Start a new numbered file at the first keyframe (audio frame in an
    /// audio-only file) after this many seconds
    #[arg(long, value_name = "SECONDS")]
    pub(crate) segment_seconds: Option<u64>,

    /// Upload every closed file to this object store location, e.g.
    /// gs://bucket/prefix, and delete the local file once it is uploaded.
    /// Credentials come from the environment
    #[arg(long, env = "RECORDER_UPLOAD_URL", value_name = "URL")]
    pub(crate) upload: Option<url::Url>,

    /// Authorization token (JWT) presented to the relay in CLIENT_SETUP
    #[arg(long, env = "MOQT_AUTH_TOKEN", conflicts_with = "auth_token_file")]
    pub(crate) auth_token: Option<String>,

    /// File holding the authorization token; re-read while recording so a
    /// rewritten token is sent to the relay before the current one expires
    #[arg(long, env = "MOQT_AUTH_TOKEN_FILE")]
    pub(crate) auth_token_file: Option<PathBuf>,

    /// Skip TLS certificate verification (INSECURE, local development only)
    #[arg(long)]
    pub(crate) insecure_skip_tls_verify: bool,
}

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

/// Serve an HTTP API that lists and replays room recordings, and creates,
/// keeps the state of and finishes those of `recorder bot`
#[derive(Parser, Debug)]
#[command(name = "recorder serve", bin_name = "recorder serve", version)]
pub(crate) struct ServeArgs {
    /// Address the HTTP API listens on
    #[arg(long, default_value = "127.0.0.1:8096")]
    pub(crate) listen: SocketAddr,

    /// Address the routes `recorder bot` calls are served on; without it they
    /// do not exist, and no follow-up job is started. Keep it off any public
    /// Ingress.
    #[arg(long, value_name = "ADDR")]
    pub(crate) bot_listen: Option<SocketAddr>,

    /// Origin of a page allowed to call the API (CORS); repeat for several
    #[arg(
        long = "allowed-origin",
        value_name = "ORIGIN",
        default_values_t = ["http://localhost:5173".to_string(), "http://127.0.0.1:5173".to_string()]
    )]
    pub(crate) allowed_origins: Vec<String>,

    /// VTS verification endpoint for the bearer token every request carries
    #[arg(
        long,
        env = "AUTH_VTS_URL",
        required_unless_present = "insecure_skip_auth"
    )]
    pub(crate) auth_vts_url: Option<String>,

    /// Accept every request without verifying its token, and replay with the
    /// token it carries or none (INSECURE, local development only)
    #[arg(long, conflicts_with = "auth_vts_url")]
    pub(crate) insecure_skip_auth: bool,

    /// Recordings that may be replayed at once
    #[arg(long, default_value_t = 4)]
    pub(crate) max_replays: usize,

    /// Recordings of one app that may be replayed at once; half of
    /// `--max-replays`, rounded up, when not set; all temporary apps count as
    /// one app
    #[arg(long)]
    pub(crate) max_replays_per_app: Option<usize>,

    /// Object store holding the recordings and their state, e.g.
    /// gs://bucket/prefix or file:///directory
    #[arg(long, env = "RECORDER_STORE_URL", value_name = "URL")]
    pub(crate) store: url::Url,

    /// Temporary-apps service that renews temporary app tokens: a replay of
    /// a temporary app's room (`temp-…` root) renews the caller's token there
    /// instead of ending when it expires
    #[arg(long, env = "TEMPORARY_APPS_URL")]
    pub(crate) temporary_apps_url: Option<String>,

    /// MoQT relay URL a replay publishes through
    #[arg(long, env = "MOQT_URL")]
    pub(crate) relay: String,

    /// Skip TLS certificate verification (INSECURE, local development only)
    #[arg(long)]
    pub(crate) insecure_skip_tls_verify: bool,

    #[command(flatten)]
    pub(crate) search: SearchArgs,

    /// Days to keep search passages before deleting them
    #[arg(
        long,
        env = "RECORDER_SEARCH_RETENTION_DAYS",
        value_name = "DAYS",
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub(crate) search_retention_days: u64,

    /// Run a bot recording's composite, transcribe and visual index jobs as
    /// child processes of this binary, as Cloud Run Jobs or as Kubernetes Jobs
    #[arg(long, value_enum, default_value_t = LauncherKind::Local)]
    pub(crate) launcher: LauncherKind,

    /// The job running `recorder composite`: for `cloud-run` the job as
    /// `projects/<project>/locations/<region>/jobs/<job>`, for `kubernetes`
    /// the file holding its Job manifest in JSON
    #[arg(long, env = "RECORDER_COMPOSITE_JOB")]
    pub(crate) composite_job: Option<String>,

    /// The job running `recorder transcribe`: for `cloud-run` the job as
    /// `projects/<project>/locations/<region>/jobs/<job>`, for `kubernetes`
    /// the file holding its Job manifest in JSON
    #[arg(long, env = "RECORDER_TRANSCRIBE_JOB")]
    pub(crate) transcribe_job: Option<String>,

    /// The job running `recorder index-visual`: for `cloud-run` the job as
    /// `projects/<project>/locations/<region>/jobs/<job>`, for `kubernetes`
    /// the file holding its Job manifest in JSON
    #[arg(long, env = "RECORDER_VISUAL_INDEX_JOB")]
    pub(crate) visual_index_job: Option<String>,

    /// OpenAI-compatible speech recognition service base URL the transcribe job uses
    #[arg(long, env = "RECORDER_ASR_URL")]
    pub(crate) asr_url: Option<String>,

    /// Authorize to the speech recognition service with a Google ID token from
    /// the metadata server (Cloud Run)
    #[arg(long, env = "RECORDER_ASR_IDENTITY_TOKEN")]
    pub(crate) asr_identity_token: bool,

    /// Directory the jobs download a recording's files to
    #[arg(long, default_value = "recordings")]
    pub(crate) work_dir: PathBuf,
}

/// Record a room as the bot `bot-dispatcher` started, then exit
/// (docs/architecture/bot-dispatcher/architecture.md)
#[derive(Parser, Debug)]
#[command(name = "recorder bot", bin_name = "recorder bot", version)]
pub(crate) struct BotArgs {
    /// Type `bot-dispatcher` started the bot as, the name in its types file
    #[arg(long)]
    pub(crate) bot_type: String,

    /// Id `bot-dispatcher` gave the bot
    #[arg(long)]
    pub(crate) bot_id: String,

    /// URL of `bot-dispatcher`, which signs the bot's token and takes its heartbeats
    #[arg(long)]
    pub(crate) bot_dispatcher_url: String,

    /// URL of the `--bot-listen` address of `recorder serve`, which creates
    /// the recording, writes its state, hands out its storage token and starts
    /// its follow-up jobs once it ends
    #[arg(long)]
    pub(crate) recorder_url: String,

    /// The room: every broadcast under this prefix is recorded
    #[arg(long)]
    pub(crate) namespace_prefix: String,

    /// Stop once no participant has been in the room for this many seconds,
    /// counted from the start too
    #[arg(long, value_name = "SECONDS")]
    pub(crate) grace_seconds: u64,

    /// Stop after this many seconds
    #[arg(long, value_name = "SECONDS")]
    pub(crate) max_seconds: u64,

    /// `layout`, `composite`, `format`, `transcribe` and `transcribe_language` of the recording, as a JSON object
    #[arg(long, value_name = "JSON")]
    pub(crate) options: Option<String>,

    /// Object store the files are uploaded to, the one `recorder serve` uses,
    /// e.g. gs://bucket/prefix or file:///directory. A gs:// store is written
    /// with the token `recorder serve` hands out, never with this process's own
    /// account
    #[arg(long, env = "RECORDER_STORE_URL", value_name = "URL")]
    pub(crate) store: url::Url,

    /// Directory the files are written to until they are uploaded
    #[arg(long, default_value = "recordings")]
    pub(crate) output_dir: PathBuf,

    #[command(flatten)]
    pub(crate) room: RoomArgs,
}

/// Composite one room recording into one MP4, then exit
#[derive(Parser, Debug)]
#[command(name = "recorder composite", bin_name = "recorder composite", version)]
pub(crate) struct CompositeArgs {
    /// App of the recording, the first element of its room
    #[arg(long)]
    pub(crate) app: String,

    /// Id of the recording; the store holds its manifest
    #[arg(long)]
    pub(crate) id: String,

    /// Object store holding the recordings and their state, e.g.
    /// gs://bucket/prefix or file:///directory
    #[arg(long, env = "RECORDER_STORE_URL", value_name = "URL")]
    pub(crate) store: url::Url,

    /// Directory the recording's files are downloaded to while compositing
    #[arg(long, default_value = "composites")]
    pub(crate) work_dir: PathBuf,
}

/// Transcribe the camera audio of one room recording, then exit
#[derive(Parser, Debug)]
#[command(
    name = "recorder transcribe",
    bin_name = "recorder transcribe",
    version
)]
pub(crate) struct TranscribeArgs {
    /// App of the recording, the first element of its room
    #[arg(long)]
    pub(crate) app: String,

    /// Id of the recording; the store holds its manifest
    #[arg(long)]
    pub(crate) id: String,

    /// Object store holding the recordings and their state, e.g.
    /// gs://bucket/prefix or file:///directory
    #[arg(long, env = "RECORDER_STORE_URL", value_name = "URL")]
    pub(crate) store: url::Url,

    /// Directory the recording's files are downloaded to while transcribing
    #[arg(long, default_value = "transcripts")]
    pub(crate) work_dir: PathBuf,

    /// OpenAI-compatible speech recognition service base URL
    #[arg(long, env = "RECORDER_ASR_URL")]
    pub(crate) asr_url: String,

    /// Model name sent to the speech recognition service and stored in transcript.json
    #[arg(long, default_value = "cohere-transcribe-2")]
    pub(crate) asr_model: String,

    /// ISO 639-1 language code sent to the speech recognition service;
    /// defaults to the recording's transcribe_language
    #[arg(long, value_parser = parse_language)]
    pub(crate) asr_language: Option<String>,

    /// Authorize to the speech recognition service with a Google ID token from
    /// the metadata server (Cloud Run)
    #[arg(long)]
    pub(crate) asr_identity_token: bool,

    #[command(flatten)]
    pub(crate) search: SearchArgs,
}

fn parse_language(value: &str) -> Result<String, String> {
    if valid_language(value) {
        Ok(value.to_string())
    } else {
        Err(transcribe::LANGUAGE_ERROR.to_string())
    }
}

#[derive(clap::Args, Debug)]
#[group(skip)]
pub(crate) struct IndexTarget {
    /// App of the recording, the first element of its room
    #[arg(long)]
    pub(crate) app: String,

    /// Id of the recording; the store holds its manifest
    #[arg(long, conflicts_with = "all", required_unless_present = "all")]
    pub(crate) id: Option<String>,

    /// Index every finished recording of the app
    #[arg(long, conflicts_with = "id")]
    pub(crate) all: bool,

    /// Object store holding the recordings and their state, e.g.
    /// gs://bucket/prefix or file:///directory
    #[arg(long, env = "RECORDER_STORE_URL", value_name = "URL")]
    pub(crate) store: url::Url,
}

/// Index one or all finished recordings of an app for search, then exit
#[derive(Parser, Debug)]
#[command(name = "recorder index", bin_name = "recorder index", version)]
pub(crate) struct IndexArgs {
    #[command(flatten)]
    pub(crate) target: IndexTarget,

    #[command(flatten)]
    pub(crate) search: SearchArgs,
}

/// Index the video frames of one or all finished recordings for search, then exit
#[derive(Parser, Debug)]
#[command(
    name = "recorder index-visual",
    bin_name = "recorder index-visual",
    version
)]
pub(crate) struct VisualIndexArgs {
    #[command(flatten)]
    pub(crate) target: IndexTarget,

    /// Directory the recording's files are downloaded to while indexing
    #[arg(long, default_value = "visual-index")]
    pub(crate) work_dir: PathBuf,

    #[command(flatten)]
    pub(crate) search: SearchArgs,
}

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct SearchArgs {
    /// Qdrant URL of the recording search index; set with --search-embedding-url
    #[arg(long, env = "RECORDER_SEARCH_QDRANT_URL", value_name = "URL")]
    pub(crate) search_qdrant_url: Option<url::Url>,

    /// Base URL of the embedding server; set with --search-qdrant-url
    #[arg(long, env = "RECORDER_SEARCH_EMBEDDING_URL", value_name = "URL")]
    pub(crate) search_embedding_url: Option<url::Url>,

    /// API key of the Qdrant server
    #[arg(
        long,
        env = "RECORDER_SEARCH_QDRANT_API_KEY",
        value_name = "KEY",
        hide_env_values = true
    )]
    pub(crate) search_qdrant_api_key: Option<String>,
}

impl SearchArgs {
    /// Both URLs enable the index, neither disables it, and one alone is a
    /// startup error.
    pub(crate) fn to_index(&self) -> Result<Option<SearchIndex>> {
        match (&self.search_qdrant_url, &self.search_embedding_url) {
            (Some(qdrant), Some(embedding)) => Ok(Some(SearchIndex::new(
                qdrant.clone(),
                embedding.clone(),
                self.search_qdrant_api_key.clone(),
            )?)),
            (None, None) => Ok(None),
            _ => bail!("--search-qdrant-url and --search-embedding-url must be set together"),
        }
    }
}

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct RoomArgs {
    /// MoQT relay URL the recording connects to
    #[arg(long, env = "MOQT_URL")]
    pub(crate) relay: String,

    /// Start a new numbered file after this many seconds
    #[arg(long, value_name = "SECONDS")]
    pub(crate) segment_seconds: Option<u64>,

    /// Record the tallest video track of each recorded source at most this
    /// high, or the shortest one when all are taller
    #[arg(long, value_name = "PIXELS", default_value_t = 720)]
    pub(crate) max_video_height: u32,

    /// Skip TLS certificate verification (INSECURE, local development only)
    #[arg(long)]
    pub(crate) insecure_skip_tls_verify: bool,
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let _telemetry = telemetry_otlp::init(telemetry_otlp::TelemetryConfig {
        service_name: "recorder",
        service_version: env!("CARGO_PKG_VERSION"),
        default_directives: &[
            "recorder=info",
            "moqt=info",
            "msf=info",
            "mediapack=info",
            "transcode=info",
        ],
        log_output: telemetry_otlp::LogOutput::Stderr,
        ..Default::default()
    })?;
    match run(std::env::args_os().collect()).await {
        Ok(()) => Ok(ExitCode::SUCCESS),
        // clap's own text and exit code, printed here rather than by clap,
        // which would exit before the telemetry guard drops.
        Err(error) => match error.downcast::<clap::Error>() {
            Ok(parse_error) => {
                parse_error.print()?;
                Ok(if parse_error.use_stderr() {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                })
            }
            Err(error) => Err(error),
        },
    }
}

/// An error its mode has logged with more than `run` knows, so `run` does not
/// log it again.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct Logged(pub(crate) anyhow::Error);

/// Runs the mode the command line names and logs the error it returns, which a
/// Job would otherwise report only to stderr. A command line that does not
/// parse returns clap's error, as do `--help` and `--version`, which are not
/// logged.
async fn run(args: Vec<OsString>) -> Result<()> {
    // One parser per mode instead of clap subcommands: with subcommands, a
    // recording flag filled from an environment variable (`MOQT_URL`) counts
    // as given, so clap parses the recording mode, ignores the mode name and
    // asks for `--namespace`.
    let recorder_mode = args
        .get(1)
        .and_then(|mode| mode.to_str())
        .filter(|mode| {
            [
                "serve",
                "bot",
                "composite",
                "transcribe",
                "index",
                "index-visual",
            ]
            .contains(mode)
        })
        .unwrap_or("record");
    let mode_args = || args.iter().skip(1);
    let mut bot_id = None;
    let mut app_id = None;
    let mut recording_id = None;
    let result: Result<()> = async {
        match recorder_mode {
            "serve" => serve::serve(ServeArgs::try_parse_from(mode_args())?).await,
            "bot" => {
                let args = BotArgs::try_parse_from(mode_args())?;
                bot_id = Some(args.bot_id.clone());
                bot_job::run(args).await
            }
            "composite" => {
                let args = CompositeArgs::try_parse_from(mode_args())?;
                app_id = Some(args.app.clone());
                recording_id = Some(args.id.clone());
                composite_job::run(args).await
            }
            "transcribe" => {
                let args = TranscribeArgs::try_parse_from(mode_args())?;
                app_id = Some(args.app.clone());
                recording_id = Some(args.id.clone());
                transcribe_job::run(args).await
            }
            "index" => {
                let args = IndexArgs::try_parse_from(mode_args())?;
                app_id = Some(args.target.app.clone());
                recording_id = args.target.id.clone();
                index_job::run(args).await
            }
            "index-visual" => {
                let args = VisualIndexArgs::try_parse_from(mode_args())?;
                app_id = Some(args.target.app.clone());
                recording_id = args.target.id.clone();
                index_job::run_visual(args).await
            }
            _ => record_job::run(Args::try_parse_from(&args)?).await,
        }
    }
    .await;
    if let Err(error) = &result
        && !error.is::<Logged>()
        && error
            .downcast_ref::<clap::Error>()
            .is_none_or(clap::Error::use_stderr)
    {
        tracing::error!(
            recorder_mode,
            bot_id = bot_id.as_deref(),
            app_id = app_id.as_deref(),
            recording_id = recording_id.as_deref(),
            error = format!("{error:#}"),
            "recorder failed"
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::*;
    use crate::test_support::{ErrorLogs, scratch_dir};
    use telemetry_otlp::testing::CapturedLogs;

    fn command_line(args: &[&str]) -> Vec<OsString> {
        std::iter::once("recorder")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect()
    }

    /// A `file://` URL no store can be opened at, since its parent is a file.
    fn unwritable_store(dir: &std::path::Path) -> Url {
        let file = dir.join("file");
        std::fs::write(&file, "").unwrap();
        Url::from_directory_path(file.join("store")).unwrap()
    }

    #[tokio::test]
    async fn a_job_that_fails_before_its_work_logs_the_reason_once() {
        // Arrange
        let dir = scratch_dir();
        let store = unwritable_store(&dir);
        let command_line = command_line(&[
            "composite",
            "--app",
            "anon",
            "--id",
            "1",
            "--store",
            store.as_str(),
        ]);
        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = run(command_line).await;

        // Assert
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
        assert_eq!(
            errors.take(),
            [("recorder failed".to_string(), Some("1".to_string()))]
        );
    }

    #[tokio::test]
    async fn a_command_line_that_does_not_parse_is_logged_once() {
        // Arrange: `composite` without its --id
        let command_line = command_line(&["composite", "--app", "anon"]);
        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = run(command_line).await;

        // Assert
        let parse_error = result.unwrap_err().downcast::<clap::Error>().unwrap();
        assert!(parse_error.use_stderr());
        assert_eq!(errors.take(), [("recorder failed".to_string(), None)]);
    }

    #[tokio::test]
    async fn asking_for_help_or_the_version_is_not_a_failure() {
        for flag in ["--help", "--version"] {
            // Arrange
            let command_line = command_line(&["composite", flag]);
            let (errors, _guard) = ErrorLogs::capture();

            // Act
            let result = run(command_line).await;

            // Assert
            let answer = result.unwrap_err().downcast::<clap::Error>().unwrap();
            assert!(!answer.use_stderr(), "{flag}");
            assert_eq!(errors.take(), [], "{flag}");
        }
    }

    #[tokio::test]
    async fn a_backfill_of_an_app_that_fails_names_the_app() {
        for mode in ["index", "index-visual"] {
            // Arrange: no search index is configured
            let command_line =
                command_line(&[mode, "--app", "app-1", "--all", "--store", "memory:///"]);
            let (logs, _guard) = CapturedLogs::start();

            // Act
            let result = run(command_line).await;

            // Assert
            assert!(result.is_err(), "{mode}");
            let logs = logs.text();
            assert!(logs.contains("recorder failed"), "{logs}");
            assert!(logs.contains(r#"app_id="app-1""#), "{logs}");
        }
    }

    #[tokio::test]
    async fn a_failure_its_job_has_logged_is_not_logged_again() {
        // Arrange: a recording without a manifest
        let dir = scratch_dir();
        let store = Url::from_directory_path(dir.join("store")).unwrap();
        let work_dir = dir.join("work");
        let command_line = command_line(&[
            "composite",
            "--app",
            "anon",
            "--id",
            "1",
            "--store",
            store.as_str(),
            "--work-dir",
            work_dir.to_str().unwrap(),
        ]);
        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = run(command_line).await;

        // Assert
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
        assert_eq!(
            errors.take(),
            [("compositing failed".to_string(), Some("1".to_string()))]
        );
    }

    #[test]
    fn search_args_require_both_urls_or_neither() {
        // Arrange
        let url = url::Url::parse("http://127.0.0.1:6333").unwrap();
        let neither = SearchArgs {
            search_qdrant_url: None,
            search_embedding_url: None,
            search_qdrant_api_key: None,
        };
        let only_one = SearchArgs {
            search_qdrant_url: Some(url.clone()),
            search_embedding_url: None,
            search_qdrant_api_key: None,
        };
        let both = SearchArgs {
            search_qdrant_url: Some(url.clone()),
            search_embedding_url: Some(url),
            search_qdrant_api_key: Some("key".to_string()),
        };

        // Act / Assert
        assert!(neither.to_index().unwrap().is_none());
        assert!(only_one.to_index().is_err());
        assert!(both.to_index().unwrap().is_some());
    }
}
