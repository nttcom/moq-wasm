mod camera_uplink;
mod location_keeper;
mod track_copy;

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result, bail};
use clap::Parser;
use moqt::{CertificateVerification, ClientConfig, client::Session};
use tokio::signal::unix::{SignalKind, signal};

use crate::camera_uplink::CameraUplink;

/// Forwards each camera's proxy and media timeline from the on-site relay to
/// the cloud relay at the same locations, so an editor on the cloud relay
/// cuts on the proxy and `clip-export` on site renders from the full track.
#[derive(Parser, Debug)]
struct Args {
    /// The on-site relay the cameras publish to (`moqt://` for QUIC,
    /// `https://` for WebTransport)
    #[arg(long)]
    source_url: String,

    /// The cloud relay the editor reads
    #[arg(long)]
    target_url: String,

    /// Authorization token (JWT) presented to both relays, which take the
    /// cameras' namespace alike
    #[arg(long, env = "MOQT_AUTH_TOKEN")]
    auth_token: Option<String>,

    /// Skip TLS certificate verification of both relays (INSECURE, local
    /// development only)
    #[arg(long)]
    insecure_skip_tls_verify: bool,

    /// Prefix of the camera broadcasts, each forwarded under the same
    /// namespace
    #[arg(long)]
    namespace: String,
}

/// What the editor reads of a camera.
const TRACKS: [&str; 2] = ["proxy", "full_timeline"];

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let _telemetry = telemetry_otlp::init(telemetry_otlp::TelemetryConfig {
        service_name: "uplink",
        service_version: env!("CARGO_PKG_VERSION"),
        default_directives: &["uplink=info", "moqt=info"],
        log_output: telemetry_otlp::LogOutput::Stdout,
        ..Default::default()
    })?;
    let verify = !args.insecure_skip_tls_verify;
    let source = connect(&args.source_url, args.auth_token.clone(), verify)
        .await
        .context("connect to the source relay")?;
    let target = connect(&args.target_url, args.auth_token.clone(), verify)
        .await
        .context("connect to the target relay")?;
    let prefix: Vec<String> = args
        .namespace
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    tracing::info!(track_namespace_prefix = %prefix.join("/"), "uplink started");

    let mut terminate = signal(SignalKind::terminate())?;
    let result = tokio::select! {
        result = forward(source.clone(), target.clone(), &prefix) => result,
        close = source.closed() => Err(anyhow::anyhow!("the source relay closed the session: {close:?}")),
        close = target.closed() => Err(anyhow::anyhow!("the target relay closed the session: {close:?}")),
        result = tokio::signal::ctrl_c() => result.map_err(Into::into),
        _ = terminate.recv() => Ok(()),
    };
    tracing::info!("uplink shutting down");
    source.close().await;
    target.close().await;
    result
}

async fn connect(url: &str, auth_token: Option<String>, verify: bool) -> Result<Arc<Session>> {
    let config = ClientConfig {
        certificate_verification: CertificateVerification::native_roots_or_disabled(verify),
        authorization_token: auth_token.map(Into::into),
        ..ClientConfig::default()
    };
    Ok(Arc::new(Session::connect(url, &config).await?))
}

/// Forwards each namespace published under `prefix` while it is published.
async fn forward(source: Arc<Session>, target: Arc<Session>, prefix: &[String]) -> Result<()> {
    let watch = source.watch_namespaces(prefix).await?;
    let mut cameras: HashMap<Vec<String>, CameraUplink> = HashMap::new();
    while let Some(event) = watch.next().await {
        // A camera published again comes from a restarted publisher, whose
        // tracks are subscribed anew.
        if let Some(camera) = cameras.remove(&event.namespace) {
            camera.stop().await;
        }
        if event.active {
            let camera =
                CameraUplink::start(source.clone(), target.clone(), event.namespace.clone())
                    .await?;
            cameras.insert(event.namespace, camera);
        }
    }
    bail!("the source relay ended the namespace subscription")
}
