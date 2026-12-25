use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use anyhow::bail;
use app_registry::{DocumentStore, Location, LocationVariables, RegistryStore};
use console::{ConsoleServer, ConsoleState, Identity, IdentitySettings, Projects};
use google_cloud::GOOGLE_IAP_KEYS_URL;
use reqwest::Url;
use telemetry_otlp::non_empty_env;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = telemetry_otlp::init(telemetry_otlp::TelemetryConfig {
        service_name: "console",
        service_version: env!("CARGO_PKG_VERSION"),
        default_directives: &["console=info", "app_registry=info", "auth_token=info"],
        ..Default::default()
    })?;

    let port: u16 = non_empty_env("PORT")
        .unwrap_or_else(|| "8080".to_owned())
        .parse()
        .context("PORT must be a port number")?;
    let identity = Identity::new(
        IdentitySettings {
            iap_audience: non_empty_env("CONSOLE_IAP_AUDIENCE"),
            development_sub: non_empty_env("CONSOLE_DEV_SUB"),
            development_email: non_empty_env("CONSOLE_DEV_EMAIL"),
            on_cloud_run: non_empty_env("K_SERVICE").is_some(),
        },
        Url::parse(GOOGLE_IAP_KEYS_URL).expect("GOOGLE_IAP_KEYS_URL is a valid URL"),
    )?;
    let location = Location::from_env(&LocationVariables {
        file: "CONSOLE_REGISTRY_FILE",
        bucket: "CONSOLE_REGISTRY_BUCKET",
        object: "CONSOLE_REGISTRY_OBJECT",
    })?
    .context("set CONSOLE_REGISTRY_FILE or CONSOLE_REGISTRY_BUCKET")?;
    let projects = DocumentStore::<Projects>::new(projects_location(&location)?)?;
    let store = RegistryStore::new(location)?;
    let apps = store.load().await?;
    projects.load().await?;
    tracing::info!(app_count = apps.len(), "registry loaded");

    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    let static_dir = non_empty_env("CONSOLE_STATIC_DIR").map(PathBuf::from);
    let relay_url = non_empty_env("CONSOLE_RELAY_URL");
    let mut state = ConsoleState::new(identity, store, projects, static_dir, relay_url);
    if let Some(observability_url) = non_empty_env("CONSOLE_OBSERVABILITY_URL") {
        state = state.with_observability(&observability_url)?;
    }
    if let Some(recorder_url) = non_empty_env("CONSOLE_RECORDER_URL") {
        state = state.with_recorder(&recorder_url)?;
    }
    if let Some(connect_src) = non_empty_env("CONSOLE_RELAY_CONNECT_SRC") {
        state = state.with_relay_connect_src(&connect_src)?;
    }
    if let Some(ingest_host) = non_empty_env("CONSOLE_INGEST_HOST") {
        state = state.with_ingest_host(ingest_host);
    }
    let server = ConsoleServer::run(listener, Arc::new(state));
    tracing::info!(listen_port = port, "console listening");

    http_server::shutdown_signal().await?;
    tracing::info!("console shutting down");
    server.http.drain().await;
    Ok(())
}

/// `CONSOLE_PROJECTS_OBJECT` (default `projects.json`) in the registry's bucket, or
/// `CONSOLE_PROJECTS_FILE` beside a registry file. Never the registry itself, which other services
/// parse as an array of apps.
fn projects_location(registry: &Location) -> anyhow::Result<Location> {
    let projects = match registry {
        Location::CloudStorage { bucket, .. } => Location::CloudStorage {
            bucket: bucket.clone(),
            object: non_empty_env("CONSOLE_PROJECTS_OBJECT")
                .unwrap_or_else(|| "projects.json".to_owned()),
        },
        Location::File(_) => Location::File(PathBuf::from(
            non_empty_env("CONSOLE_PROJECTS_FILE")
                .context("set CONSOLE_PROJECTS_FILE with CONSOLE_REGISTRY_FILE")?,
        )),
    };
    if projects.same_document(registry)? {
        bail!("CONSOLE_PROJECTS_OBJECT or CONSOLE_PROJECTS_FILE must not name the registry");
    }
    Ok(projects)
}
