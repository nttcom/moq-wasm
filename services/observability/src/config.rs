use anyhow::Context;
use telemetry_otlp::non_empty_env;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickHouseConfig {
    pub url: String,
    pub database: String,
    pub user: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OtlpEndpoints {
    pub logs: Option<String>,
    pub metrics: Option<String>,
    pub traces: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservabilityConfig {
    pub clickhouse: ClickHouseConfig,
    pub http_port: u16,
    pub otlp: OtlpEndpoints,
    pub vts_verify_url: Option<String>,
    /// Proxies in front of the server that append to `X-Forwarded-For`.
    pub trusted_proxy_hops: usize,
}

impl ObservabilityConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let http_port = non_empty_env("OBSERVABILITY_HTTP_PORT")
            .map(|port| port.parse::<u16>())
            .transpose()
            .context("OBSERVABILITY_HTTP_PORT must be a port number")?
            .unwrap_or(8095);
        // The Google Cloud load balancer appends `<client>, <load balancer>`, hence 2.
        let trusted_proxy_hops = non_empty_env("OBSERVABILITY_TRUSTED_PROXY_HOPS")
            .map(|hops| hops.parse())
            .transpose()
            .context("OBSERVABILITY_TRUSTED_PROXY_HOPS must be a number")?
            .unwrap_or(2);
        Ok(Self {
            clickhouse: ClickHouseConfig {
                url: non_empty_env("CLICKHOUSE_URL")
                    .unwrap_or_else(|| "http://127.0.0.1:8123".to_string()),
                database: non_empty_env("CLICKHOUSE_DATABASE")
                    .unwrap_or_else(|| "observability".to_string()),
                user: non_empty_env("CLICKHOUSE_USER"),
                password: non_empty_env("CLICKHOUSE_PASSWORD"),
            },
            http_port,
            otlp: OtlpEndpoints {
                logs: non_empty_env("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"),
                metrics: non_empty_env("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"),
                traces: non_empty_env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
            },
            vts_verify_url: non_empty_env("AUTH_VTS_URL"),
            trusted_proxy_hops,
        })
    }
}
