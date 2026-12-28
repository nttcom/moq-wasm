//! Test client for moq-interop-runner
//! (<https://github.com/englishm/moq-interop-runner>). It follows the
//! runner's test client interface: options or `RELAY_URL` / `TESTCASE` /
//! `TLS_DISABLE_VERIFY` / `VERBOSE`, TAP version 14 on stdout, and exit code
//! 0 (all passed), 1 (a test failed) or 127 (unknown test).

mod scenarios;

use std::{
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

use clap::Parser;
use moqt::{CertificateVerification, ClientConfig, DEFAULT_VERSIONS, Version};

use crate::scenarios::{Relay, SCENARIOS};

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(version)]
struct Args {
    /// `moqt://` for raw QUIC, `https://` for WebTransport.
    #[arg(
        short,
        long,
        env = "RELAY_URL",
        default_value = "https://localhost:4443"
    )]
    relay: String,
    /// Runs this test only; all tests when omitted.
    #[arg(short, long, env = "TESTCASE")]
    test: Option<String>,
    #[arg(short, long)]
    list: bool,
    #[arg(short, long, env = "VERBOSE", value_parser = flag)]
    verbose: bool,
    #[arg(long, env = "TLS_DISABLE_VERIFY", value_parser = flag)]
    tls_disable_verify: bool,
    /// MoQT drafts offered to the relay, comma-separated and most preferred
    /// first, each draft-18 or draft-23; draft-18 when omitted.
    #[arg(long, env = "MOQT_VERSIONS", value_delimiter = ',')]
    versions: Option<Vec<Version>>,
}

/// The runner sets these variables to `1`/`0` or `true`/`false`, possibly
/// empty.
fn flag(value: &str) -> Result<bool, String> {
    match value {
        "" | "0" | "false" => Ok(false),
        "1" | "true" => Ok(true),
        other => Err(format!("expected 1, 0, true or false, got {other:?}")),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    if args.list {
        for scenario in SCENARIOS {
            println!("{}", scenario.name);
        }
        return ExitCode::SUCCESS;
    }
    let selected: Vec<_> = match &args.test {
        Some(name) => match SCENARIOS.iter().find(|scenario| scenario.name == name) {
            Some(scenario) => vec![scenario],
            None => {
                eprintln!("unknown test: {name}");
                return ExitCode::from(127);
            }
        },
        None => SCENARIOS.iter().collect(),
    };
    // Logs go to stderr so stdout stays TAP.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(if args.verbose {
            "interop_client=debug,moqt=info"
        } else {
            "off"
        })
        .init();

    let relay = Arc::new(Relay::new(
        args.relay.clone(),
        ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                !args.tls_disable_verify,
            ),
            follow_go_away: false,
            versions: args.versions.unwrap_or(DEFAULT_VERSIONS.to_vec()),
            ..ClientConfig::default()
        },
    ));
    println!("TAP version 14");
    println!("# interop-client v{}", env!("CARGO_PKG_VERSION"));
    println!("# Relay: {}", args.relay);
    println!("1..{}", selected.len());
    let mut failed = false;
    for (index, scenario) in selected.iter().enumerate() {
        let number = index + 1;
        let started = Instant::now();
        let outcome = tokio::time::timeout(scenario.timeout, (scenario.run)(relay.clone()))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "timed out after {} ms",
                    scenario.timeout.as_millis()
                ))
            });
        let duration_ms = started.elapsed().as_millis();
        // Bounded: a close waits for the peer to acknowledge and the connection to drain.
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, relay.close_opened()).await;
        match outcome {
            Ok(()) => {
                println!("ok {number} - {}", scenario.name);
                println!("  ---\n  duration_ms: {duration_ms}\n  ...");
            }
            Err(error) => {
                failed = true;
                println!("not ok {number} - {}", scenario.name);
                println!(
                    "  ---\n  duration_ms: {duration_ms}\n  message: {:?}\n  ...",
                    // A Debug string is a double-quoted YAML scalar.
                    format!("{error:#}")
                );
            }
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
