use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use moq_wasm::Version;
use url::Url;

use crate::track::{FullTrackName, Namespace};

#[derive(Parser, Debug)]
#[command(about = "MoQT CLI: publish/subscribe media over MoQT")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
    #[command(flatten)]
    pub telemetry: TelemetryArgs,
}

impl Command {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Publish(_) => "publish",
            Self::Subscribe(_) => "subscribe",
        }
    }

    pub fn relay(&self) -> &RelayArgs {
        match self {
            Self::Publish(args) => &args.relay,
            Self::Subscribe(args) => &args.relay,
        }
    }
}

const LOCAL_TELEMETRY_URL: &str = "http://localhost:8095";
const CLOUD_TELEMETRY_URL: &str = "https://observability.moqt.research.skyway.io";
const LOCAL_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

#[derive(Args, Debug)]
pub struct TelemetryArgs {
    /// Observability server that receives the CLI's logs. Defaults to the
    /// local one for a local relay and the deployed one otherwise
    #[arg(long, env = "MOQT_TELEMETRY_URL", global = true)]
    pub telemetry: Option<Url>,
    /// Do not send the CLI's logs to an observability server
    #[arg(long, global = true, conflicts_with = "telemetry")]
    pub no_telemetry: bool,
}

impl TelemetryArgs {
    /// The observability server's origin; the SDK appends its report path.
    pub fn server_url(&self, relay: &Url) -> Option<String> {
        if self.no_telemetry {
            return None;
        }
        let base = match &self.telemetry {
            Some(url) => url.as_str().trim_end_matches('/').to_string(),
            None if LOCAL_HOSTS.contains(&relay.host_str().unwrap_or_default()) => {
                LOCAL_TELEMETRY_URL.to_string()
            }
            None => CLOUD_TELEMETRY_URL.to_string(),
        };
        Some(base)
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Publish(PublishArgs),
    Subscribe(SubscribeArgs),
}

#[derive(Args, Clone, Debug)]
pub struct RelayArgs {
    #[arg(long = "relay")]
    pub url: Url,
    #[arg(long)]
    pub insecure: bool,
    /// Authorization token (JWT) presented to the relay in CLIENT_SETUP
    #[arg(long, env = "MOQT_AUTH_TOKEN", conflicts_with = "auth_token_file")]
    pub auth_token: Option<String>,
    /// File holding the authorization token; re-read while connected so a
    /// rewritten token is sent to the relay before the current one expires
    #[arg(long, env = "MOQT_AUTH_TOKEN_FILE")]
    pub auth_token_file: Option<PathBuf>,
    /// MoQT drafts offered to the relay, comma-separated and most preferred
    /// first, each draft-14, draft-18 or draft-23; draft-18, then draft-14, when
    /// omitted
    #[arg(long, env = "MOQT_VERSIONS", value_delimiter = ',')]
    pub versions: Vec<Version>,
}

#[derive(Args, Debug)]
pub struct PublishArgs {
    #[command(flatten)]
    pub relay: RelayArgs,
    /// Namespace of the broadcast, e.g. `anon/tokyo/cam01`
    #[arg(long)]
    pub namespace: Namespace,
    /// Codec of the Annex-B elementary stream on stdin
    #[arg(long, value_enum, default_value_t)]
    pub codec: Codec,
}

#[derive(ValueEnum, Clone, Copy, Debug, Default)]
pub enum Codec {
    #[default]
    H264,
    H265,
}

impl Codec {
    /// The WebCodecs codec string the SDK takes; the parameter sets in the
    /// stream give the rest.
    pub fn codec_family(self) -> &'static str {
        match self {
            Self::H264 => "avc1",
            Self::H265 => "hvc1",
        }
    }
}

#[derive(Args, Debug)]
pub struct SubscribeArgs {
    #[command(flatten)]
    pub relay: RelayArgs,
    #[arg(long)]
    pub track: FullTrackName,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};
    use moq_wasm::Version;
    use url::Url;

    use super::{Cli, Command, TelemetryArgs};

    fn offered_versions(args: &[&str]) -> Vec<Version> {
        let cli = Cli::try_parse_from(
            [
                "moq-cli",
                "subscribe",
                "--relay",
                "moqt://localhost:4433",
                "--track",
                "a/b",
            ]
            .into_iter()
            .chain(args.iter().copied()),
        )
        .unwrap();
        let Command::Subscribe(subscribe) = cli.command else {
            panic!("expected the subscribe command");
        };
        subscribe.relay.versions
    }

    #[test]
    fn the_relay_is_offered_the_versions_given_in_their_order() {
        // Act / Assert
        assert_eq!(
            offered_versions(&["--versions", "draft-18,draft-14"]),
            [Version::Draft18, Version::Draft14]
        );
    }

    #[test]
    fn the_help_names_every_draft_that_can_be_offered() {
        // Act
        let help = Cli::command()
            .find_subcommand_mut("subscribe")
            .unwrap()
            .render_long_help()
            .to_string();

        // Assert
        for draft in ["draft-14", "draft-18", "draft-23"] {
            assert!(help.contains(draft), "{draft} is missing from: {help}");
        }
    }

    fn server_url(telemetry: Option<&str>, no_telemetry: bool, relay: &str) -> Option<String> {
        let args = TelemetryArgs {
            telemetry: telemetry.map(|url| Url::parse(url).unwrap()),
            no_telemetry,
        };
        args.server_url(&Url::parse(relay).unwrap())
    }

    #[test]
    fn a_local_relay_reports_to_the_local_server() {
        // Act / Assert
        assert_eq!(
            server_url(None, false, "moqt://127.0.0.1:4433").as_deref(),
            Some("http://localhost:8095")
        );
    }

    #[test]
    fn a_cloud_relay_reports_to_the_deployed_server() {
        // Act / Assert
        assert_eq!(
            server_url(None, false, "https://relay-1.moqt.research.skyway.io:443").as_deref(),
            Some("https://observability.moqt.research.skyway.io")
        );
    }

    #[test]
    fn a_configured_server_overrides_the_default() {
        // Act / Assert
        assert_eq!(
            server_url(
                Some("http://obs.example:8095/"),
                false,
                "moqt://localhost:4433"
            )
            .as_deref(),
            Some("http://obs.example:8095")
        );
    }

    #[test]
    fn no_telemetry_sends_nothing() {
        // Act / Assert
        assert_eq!(server_url(None, true, "moqt://localhost:4433"), None);
    }
}
