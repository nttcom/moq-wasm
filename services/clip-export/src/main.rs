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

use crate::{clip::Relays, server::ClipExportServer};

/// Composites a highlight out of cameras' HTJ2K `full` tracks on a relay,
/// encodes it to H.264 and plays it once as a live broadcast, on the same
/// relay or on `--publish-url`.
#[derive(Parser, Debug)]
struct Args {
    /// Address the HTTP API listens on
    #[arg(long, default_value = "127.0.0.1:8090")]
    http_addr: String,

    /// MoQ server URL the cameras' `full` tracks are FETCHed from
    /// (`moqt://` for QUIC, `https://` for WebTransport)
    #[arg(long)]
    moqt_url: String,

    /// MoQ server URL the clips are played on, such as a cloud relay the
    /// editor reads while the cameras' relay stays on site; `--moqt-url` by
    /// default
    #[arg(long)]
    publish_url: Option<String>,

    /// Skip TLS certificate verification (INSECURE, local development only)
    #[arg(long)]
    insecure_skip_tls_verify: bool,

    /// Namespace the clips are published under, as `<namespace>/<id>`
    #[arg(long, default_value = "anon/highlights")]
    namespace: String,

    /// Authorization token (JWT) presented to both relays in CLIENT_SETUP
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
    let fetch = MoqtTarget {
        url: args.moqt_url.clone(),
        auth_token: args.auth_token.clone(),
        verify_certificate: !args.insecure_skip_tls_verify,
    };
    let publish = MoqtTarget {
        url: args.publish_url.unwrap_or(args.moqt_url),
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
    let _server = ClipExportServer::run(listener, Relays { fetch, publish }, namespace);
    tracing::info!(http_addr = %args.http_addr, "clip-export listening");

    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = terminate.recv() => {}
    }
    tracing::info!("clip-export shutting down");
    Ok(())
}
