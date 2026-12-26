use std::sync::Arc;

use observability::{
    api_server::{ApiServer, ApiState, MAX_OPEN_APP_REQUESTS},
    app_verifier::AppVerifier,
    clickhouse::ClickHouse,
    client_telemetry::ClientTelemetry,
    config::ObservabilityConfig,
    schema,
};
use tokio::{net::TcpListener, sync::Semaphore};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = telemetry_otlp::init(telemetry_otlp::TelemetryConfig {
        service_name: "observability",
        service_version: env!("CARGO_PKG_VERSION"),
        default_directives: &["observability=info"],
        ..Default::default()
    })?;
    let config = ObservabilityConfig::from_env()?;
    let clickhouse = ClickHouse::new(config.clickhouse.clone());
    schema::apply(&clickhouse).await?;

    let verifier = config
        .vts_verify_url
        .clone()
        .map(|url| Arc::new(AppVerifier::new(url)));
    let client_telemetry = ClientTelemetry::new(
        verifier.clone(),
        config.otlp.clone(),
        config.trusted_proxy_hops,
    );
    let listener = TcpListener::bind(("0.0.0.0", config.http_port)).await?;
    let api = ApiServer::run(
        listener,
        ApiState {
            clickhouse,
            verifier,
            client_telemetry,
            open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
        },
    );
    tracing::info!(
        listen_port = config.http_port,
        otlp_metrics = config.otlp.metrics.is_some(),
        otlp_logs = config.otlp.logs.is_some(),
        otlp_traces = config.otlp.traces.is_some(),
        token_verification = config.vts_verify_url.is_some(),
        "observability started"
    );

    http_server::shutdown_signal().await?;
    tracing::info!("observability shutting down");
    api.http.drain().await;
    Ok(())
}
