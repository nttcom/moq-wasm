mod cli;
mod publish;
mod subscribe;
mod track;
mod transport;

use anyhow::Result;
use clap::Parser;
use moq_wasm::telemetry::{self, TelemetryOptions};
use tracing_subscriber::{
    EnvFilter, Layer, filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt,
};

use cli::{Cli, Command};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()));
    let telemetry_options = cli
        .telemetry
        .server_url(&cli.command.relay().url)
        .map(|url| TelemetryOptions {
            url,
            page: cli.command.name().to_string(),
        });
    let (telemetry_layer, telemetry) = match telemetry_options {
        Some(options) => {
            let (layer, telemetry) = telemetry::layer(options);
            (Some(layer.with_filter(LevelFilter::INFO)), Some(telemetry))
        }
        None => (None, None),
    };
    tracing_subscriber::registry()
        .with(stderr_layer)
        .with(telemetry_layer)
        .init();

    let result = run(cli.command).await;
    if let Err(error) = &result {
        tracing::error!(error = format!("{error:#}"), "moq-cli failed");
    }
    if let Some(telemetry) = telemetry {
        telemetry.flush().await;
    }
    if result.is_err() {
        // A pending blocking read on stdin would otherwise keep the runtime
        // from shutting down until stdin delivers data or EOF.
        std::process::exit(1);
    }
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Publish(args) => publish::run(args).await,
        Command::Subscribe(args) => subscribe::run(args).await,
    }
}
