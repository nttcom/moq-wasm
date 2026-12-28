use http_server::HttpServer;
use telemetry::relay_stats::{ProcessStats, RelaySnapshot};
use tokio::net::TcpListener;

use crate::{
    api_server::{self, ApiState},
    clickhouse::ClickHouse,
    config::ClickHouseConfig,
    token_bucket::TokenBucket,
};

pub(crate) async fn api_server(state: impl FnOnce(ClickHouse) -> ApiState) -> (String, HttpServer) {
    let (listener, url, clickhouse) = api_server_parts().await;
    (url, api_server::run(listener, state(clickhouse)))
}

pub(crate) async fn api_server_with_read_budget(
    read_budget: TokenBucket,
    state: impl FnOnce(ClickHouse) -> ApiState,
) -> (String, HttpServer) {
    let (listener, url, clickhouse) = api_server_parts().await;
    let api = api_server::run_with_read_budget(listener, state(clickhouse), read_budget);
    (url, api)
}

async fn api_server_parts() -> (TcpListener, String, ClickHouse) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url, clickhouse("http://127.0.0.1:1"))
}

pub(crate) fn clickhouse(url: &str) -> ClickHouse {
    ClickHouse::new(ClickHouseConfig {
        url: url.to_string(),
        database: "observability".to_string(),
        user: None,
        password: None,
    })
}

pub(crate) fn snapshot(timestamp_ms: u64) -> RelaySnapshot {
    RelaySnapshot {
        relay_id: "relay-a".to_string(),
        timestamp_ms,
        process: ProcessStats::default(),
        sessions: vec![],
        tracks: vec![],
        subscriptions: vec![],
    }
}

pub(crate) fn vts_answer(app_id: &str, subscribe: Option<&str>) -> String {
    vts_answer_for(app_id, false, subscribe)
}

pub(crate) fn vts_relay_answer(app_id: &str) -> String {
    vts_answer_for(app_id, true, None)
}

fn vts_answer_for(app_id: &str, is_relay: bool, subscribe: Option<&str>) -> String {
    let now = auth_token::unix_now();
    serde_json::json!({
        "appId": app_id,
        "isRelay": is_relay,
        "claims": { "appId": app_id, "subscribe": subscribe, "iat": now - 60, "exp": now + 3600 },
    })
    .to_string()
}
