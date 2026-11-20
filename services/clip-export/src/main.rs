mod clip;
mod export;
mod picture;
mod program;
mod render;
mod server;

use anyhow::Result;
use broadcast::MoqtTarget;
use clap::Parser;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

use crate::server::ClipExportServer;

/// Composites a highlight out of cameras' HTJ2K `full` tracks on a relay,
/// encodes it to H.264 and plays it once as a live broadcast.
#[derive(Parser, Debug)]
struct Args {
    /// Address the HTTP API listens on
    #[arg(long, default_value = "127.0.0.1:8090")]
    http_addr: String,

    /// MoQ server URL (`moqt://` for QUIC, `https://` for WebTransport)
    #[arg(long)]
    moqt_url: String,

    /// Skip TLS certificate verification (INSECURE, local development only)
    #[arg(long)]
    insecure_skip_tls_verify: bool,

    /// Namespace the clips are published under, as `<namespace>/<id>`
    #[arg(long, default_value = "anon/highlights")]
    namespace: String,

    /// Authorization token (JWT) presented to the relay in CLIENT_SETUP
    #[arg(long, env = "MOQT_AUTH_TOKEN")]
    auth_token: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let _telemetry = telemetry_otlp::init(telemetry_otlp::TelemetryConfig {
        service_name: "clip-export",
        service_version: env!("CARGO_PKG_VERSION"),
        default_directives: &["clip_export=info", "broadcast=info", "transcode=info"],
        log_output: telemetry_otlp::LogOutput::Stdout,
        ..Default::default()
    })?;
    let target = MoqtTarget {
        url: args.moqt_url.clone(),
        auth_token: args.auth_token,
        verify_certificate: !args.insecure_skip_tls_verify,
    };
    let listener = TcpListener::bind(&args.http_addr).await?;
    let namespace = args
        .namespace
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let _server = ClipExportServer::run(listener, target, namespace);
    tracing::info!(http_addr = %args.http_addr, "clip-export listening");

    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = terminate.recv() => {}
    }
    tracing::info!("clip-export shutting down");
    Ok(())
}
