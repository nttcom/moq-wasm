use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::Context;
use auth_token::{ANONYMOUS_APP_ID, TEMPORARY_APP_ID_PREFIX};
use http_server::{
    HttpServer, JsonResponse, allow_any_origin, empty_response, error_response, healthz_response,
    json_response, query_params,
};
use hyper::{
    Method, Request, StatusCode,
    body::Incoming,
    header::{ACCESS_CONTROL_MAX_AGE, HeaderValue},
};
use serde_json::json;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, SemaphorePermit},
};
use tracing::Instrument;

use crate::{
    app_scope::AppScope,
    app_verifier::AppVerifier,
    browser_json::snapshots_for_browser,
    clickhouse::ClickHouse,
    client_telemetry::ClientTelemetry,
    namespaces::{NamespaceQuery, published_namespaces},
    schema::RETENTION_DAYS,
    series::{self, SeriesQuery, SeriesTarget},
    snapshot_history::{RELAY_SILENCE, latest_snapshots, snapshots_at},
    token_bucket::TokenBucket,
    usage::{UsageQuery, usage},
    viewer::{viewer_app, viewer_demos},
};

const DEFAULT_POINTS: u64 = 90;
const MAX_POINTS: u64 = 300;
const MAX_SPAN_MS: u64 = RETENTION_DAYS as u64 * 86_400_000;
// One budget for the statistics reads of all clients together: they cost egress and ClickHouse
// load, and anyone may send them as `anon`. The burst covers the observability page, which reads one
// series per track of the selected client at once.
const READ_BURST: f64 = 100.0;
const READS_PER_SECOND: f64 = 10.0;
/// Statistics requests answered at once for viewers anyone can become.
pub const MAX_OPEN_APP_REQUESTS: usize = 16;
/// How long such a request waits for its turn before it is refused.
const OPEN_APP_WAIT: Duration = Duration::from_secs(5);

pub struct ApiState {
    pub clickhouse: ClickHouse,
    pub verifier: Option<Arc<AppVerifier>>,
    pub client_telemetry: Option<ClientTelemetry>,
    pub open_app_permits: Semaphore,
}

pub struct ApiServer {
    pub http: HttpServer,
}

impl ApiServer {
    pub fn run(listener: TcpListener, state: ApiState) -> Self {
        let read_budget = TokenBucket::new(READ_BURST, READS_PER_SECOND);
        Self::run_with_read_budget(listener, state, read_budget)
    }

    pub(crate) fn run_with_read_budget(
        listener: TcpListener,
        state: ApiState,
        read_budget: TokenBucket,
    ) -> Self {
        let state = Arc::new(state);
        let read_budget = Arc::new(Mutex::new(read_budget));
        Self {
            http: HttpServer::run(listener, move |request, peer| {
                handle(request, peer.ip(), state.clone(), read_budget.clone())
            }),
        }
    }
}

async fn handle(
    request: Request<Incoming>,
    peer: IpAddr,
    state: Arc<ApiState>,
    read_budget: Arc<Mutex<TokenBucket>>,
) -> JsonResponse {
    let span = tracing::info_span!(
        "observability.request",
        "http.request.method" = %request.method(),
        "url.path" = request.uri().path(),
        "http.response.status_code" = tracing::field::Empty,
    );
    telemetry_otlp::continue_trace_from(&span, request.headers());
    let response = route(request, peer, &state, &read_budget)
        .instrument(span.clone())
        .await;
    span.record("http.response.status_code", response.status().as_u16());
    allow_any_origin(response, "GET, POST", "authorization")
}

async fn route(
    request: Request<Incoming>,
    peer: IpAddr,
    state: &ApiState,
    read_budget: &Mutex<TokenBucket>,
) -> JsonResponse {
    let scope = match (request.method(), request.uri().path()) {
        (&Method::POST, "/api/client-telemetry") => {
            return client_telemetry(request, peer, state).await;
        }
        (&Method::OPTIONS, _) => return preflight(),
        (&Method::GET, "/healthz") => return healthz_response(),
        (&Method::GET, "/api/snapshots" | "/api/series" | "/api/namespaces" | "/api/usage") => {
            viewer_app(request.headers(), state.verifier.as_deref())
                .await
                .map(AppScope::App)
        }
        (&Method::GET, "/api/demo-usage") => {
            viewer_demos(request.headers(), state.verifier.as_deref())
                .await
                .map(|()| AppScope::Demos)
        }
        _ => return error_response(StatusCode::NOT_FOUND, "not_found"),
    };
    let scope = match scope {
        Ok(scope) => scope,
        Err(refusal) => {
            let (status, code) = refusal.response();
            return error_response(status, code);
        }
    };
    // Taken only after authorization, so refused tokens cannot use up everyone's reads.
    // A refusal is not logged, so that a flood does not grow the logs.
    if !read_budget
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .try_take()
    {
        return error_response(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    }
    // Taken after a read of the budget, which bounds how many requests wait here.
    let _permit = match &scope {
        AppScope::App(app_id) if is_open_app(app_id) => {
            match open_app_permit(&state.open_app_permits).await {
                Some(permit) => Some(permit),
                None => return error_response(StatusCode::SERVICE_UNAVAILABLE, "stats_busy"),
            }
        }
        _ => None,
    };
    let params = query_params(request.uri().query());
    let response = match scope {
        AppScope::Demos => app_usage(state, &params, AppScope::Demos).await,
        AppScope::App(app_id) => match request.uri().path() {
            "/api/snapshots" => snapshots(state, &params, &app_id).await,
            "/api/series" => series(state, &params, app_id).await,
            "/api/usage" => app_usage(state, &params, AppScope::App(app_id)).await,
            _ => namespaces(state, &params, app_id).await,
        },
    };
    request_result(response)
}

/// Whether anyone can read as this app, so its requests are bounded.
fn is_open_app(app_id: &str) -> bool {
    app_id == ANONYMOUS_APP_ID || app_id.starts_with(TEMPORARY_APP_ID_PREFIX)
}

async fn open_app_permit(permits: &Semaphore) -> Option<SemaphorePermit<'_>> {
    tokio::time::timeout(OPEN_APP_WAIT, permits.acquire())
        .await
        .ok()?
        .ok()
}

enum Failure {
    /// The message only repeats the caller's input, so the caller may read it.
    Parameter(anyhow::Error),
    Backend(anyhow::Error),
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::Backend(error)
    }
}

fn request_result(response: Result<JsonResponse, Failure>) -> JsonResponse {
    response.unwrap_or_else(|failure| match failure {
        Failure::Parameter(error) => {
            tracing::debug!(?error, "request refused");
            error_response(StatusCode::BAD_REQUEST, &format!("{error:#}"))
        }
        Failure::Backend(error) => {
            tracing::warn!(?error, "request failed");
            error_response(StatusCode::SERVICE_UNAVAILABLE, "stats_unavailable")
        }
    })
}

fn preflight() -> JsonResponse {
    let mut response = empty_response(StatusCode::NO_CONTENT);
    response
        .headers_mut()
        .insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    response
}

async fn client_telemetry(
    request: Request<Incoming>,
    peer: IpAddr,
    state: &ApiState,
) -> JsonResponse {
    let Some(client_telemetry) = &state.client_telemetry else {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    };
    let (parts, body) = request.into_parts();
    match client_telemetry.receive(peer, &parts.headers, body).await {
        Ok(()) => json_response(StatusCode::ACCEPTED, &json!({ "status": "accepted" })),
        Err(rejection) => error_response(rejection.status(), &rejection.code()),
    }
}

fn required<'a>(params: &'a HashMap<String, String>, name: &str) -> anyhow::Result<&'a str> {
    params
        .get(name)
        .map(String::as_str)
        .with_context(|| format!("missing query parameter {name}"))
}

fn number(params: &HashMap<String, String>, name: &str) -> anyhow::Result<u64> {
    required(params, name)?
        .parse()
        .with_context(|| format!("query parameter {name} is not a number"))
}

async fn snapshots(
    state: &ApiState,
    params: &HashMap<String, String>,
    app_id: &str,
) -> Result<JsonResponse, Failure> {
    let body = match past_snapshot_times(params).map_err(Failure::Parameter)? {
        None => snapshots_for_browser(&latest_snapshots(&state.clickhouse).await?, app_id),
        Some((at_ms, previous_ms)) => {
            let past = snapshots_at(&state.clickhouse, at_ms, previous_ms).await?;
            json!({
                "snapshots": snapshots_for_browser(&past.snapshots, app_id),
                "previous": snapshots_for_browser(&past.previous, app_id),
            })
        }
    };
    Ok(json_response(StatusCode::OK, &body))
}

fn past_snapshot_times(params: &HashMap<String, String>) -> anyhow::Result<Option<(u64, u64)>> {
    if !params.contains_key("at") {
        return Ok(None);
    }
    let at_ms = number(params, "at")?;
    let previous_ms = number(params, "previous")?;
    anyhow::ensure!(previous_ms <= at_ms, "previous is after at");
    anyhow::ensure!(
        at_ms - previous_ms <= RELAY_SILENCE.as_millis() as u64,
        "previous is at most {} s before at",
        RELAY_SILENCE.as_secs()
    );
    Ok(Some((at_ms, previous_ms)))
}

fn time_range(params: &HashMap<String, String>) -> anyhow::Result<(u64, u64)> {
    let from_ms = number(params, "from")?;
    let to_ms = number(params, "to")?;
    anyhow::ensure!(from_ms <= to_ms, "from is after to");
    anyhow::ensure!(
        to_ms - from_ms <= MAX_SPAN_MS,
        "a range spans at most {RETENTION_DAYS} days"
    );
    Ok((from_ms, to_ms))
}

async fn namespaces(
    state: &ApiState,
    params: &HashMap<String, String>,
    app_id: String,
) -> Result<JsonResponse, Failure> {
    let (from_ms, to_ms) = time_range(params).map_err(Failure::Parameter)?;
    let query = NamespaceQuery {
        from_ms,
        to_ms,
        app_id,
    };
    let namespaces = published_namespaces(&state.clickhouse, &query).await?;
    Ok(json_response(StatusCode::OK, &namespaces))
}

pub fn series_query(
    params: &HashMap<String, String>,
    app_id: String,
) -> anyhow::Result<SeriesQuery> {
    let relay_id = || required(params, "relay_id").map(str::to_string);
    let target = match required(params, "target")? {
        "relay" => SeriesTarget::Relay {
            relay_id: relay_id()?,
        },
        "session" => SeriesTarget::Session {
            relay_id: relay_id()?,
            session_id: number(params, "session_id")?,
        },
        "track" => SeriesTarget::Track {
            relay_id: relay_id()?,
            publisher_session_id: number(params, "publisher_session_id")?,
            namespace: required(params, "namespace")?.to_string(),
            name: required(params, "name")?.to_string(),
        },
        "subscription" => SeriesTarget::Subscription {
            relay_id: relay_id()?,
            subscriber_session_id: number(params, "subscriber_session_id")?,
            request_id: number(params, "request_id")?,
        },
        other => anyhow::bail!("unknown series target {other:?}"),
    };
    let (from_ms, to_ms) = time_range(params)?;
    let points = points(params)?;
    Ok(SeriesQuery {
        scope: AppScope::App(app_id),
        target,
        from_ms,
        to_ms,
        points,
    })
}

async fn series(
    state: &ApiState,
    params: &HashMap<String, String>,
    app_id: String,
) -> Result<JsonResponse, Failure> {
    let query = series_query(params, app_id).map_err(Failure::Parameter)?;
    let series = series::query(&state.clickhouse, &query).await?;
    Ok(json_response(StatusCode::OK, &series))
}

fn points(params: &HashMap<String, String>) -> anyhow::Result<u64> {
    let points = params
        .get("points")
        .map(|points| points.parse())
        .transpose()
        .context("query parameter points is not a number")?
        .unwrap_or(DEFAULT_POINTS);
    anyhow::ensure!(
        (1..=MAX_POINTS).contains(&points),
        "points must be between 1 and {MAX_POINTS}"
    );
    Ok(points)
}

fn usage_query(params: &HashMap<String, String>, scope: AppScope) -> anyhow::Result<UsageQuery> {
    let (from_ms, to_ms) = time_range(params)?;
    Ok(UsageQuery {
        scope,
        from_ms,
        to_ms,
        points: points(params)?,
    })
}

async fn app_usage(
    state: &ApiState,
    params: &HashMap<String, String>,
    scope: AppScope,
) -> Result<JsonResponse, Failure> {
    let query = usage_query(params, scope).map_err(Failure::Parameter)?;
    let usage = usage(&state.clickhouse, &query).await?;
    Ok(json_response(StatusCode::OK, &usage))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use http_server::testing::StubServer;
    use hyper::StatusCode;
    use tokio::{sync::Semaphore, task::JoinSet};

    use super::{
        ApiState, MAX_OPEN_APP_REQUESTS, open_app_permit, past_snapshot_times, series_query,
    };
    use crate::{
        app_verifier::AppVerifier,
        series::{SeriesQuery, SeriesTarget},
        test_support::{
            api_server, api_server_with_read_budget, clickhouse, vts_answer, vts_relay_answer,
        },
        token_bucket::TokenBucket,
    };

    async fn get(url: &str, token: Option<&str>) -> StatusCode {
        let mut request = reqwest::Client::new().get(url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request.send().await.unwrap().status()
    }

    #[tokio::test]
    async fn a_stats_request_with_a_token_short_of_its_whole_app_reads_nothing() {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, vts_answer("app-1", Some("room"))).await;
        let verifier = Arc::new(AppVerifier::new(format!("{}/verify", vts.url())));
        let (url, _api) = api_server(|clickhouse| ApiState {
            clickhouse,
            verifier: Some(verifier),
            client_telemetry: None,
            open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
        })
        .await;

        // Act / Assert
        for path in [
            "/api/snapshots",
            "/api/series",
            "/api/namespaces",
            "/api/usage",
            "/api/demo-usage",
        ] {
            assert_eq!(
                get(&format!("{url}{path}"), Some("jwt")).await,
                StatusCode::FORBIDDEN
            );
        }
    }

    #[tokio::test]
    async fn demo_usage_without_a_token_is_unauthorized() {
        // Arrange
        let (url, _api) = api_server(|clickhouse| ApiState {
            clickhouse,
            verifier: None,
            client_telemetry: None,
            open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
        })
        .await;

        // Act / Assert
        assert_eq!(
            get(&format!("{url}/api/demo-usage?from=0&to=1"), None).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn demo_usage_with_a_whole_app_client_token_is_forbidden() {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, vts_answer("app-1", Some(""))).await;
        let verifier = Arc::new(AppVerifier::new(format!("{}/verify", vts.url())));
        let (url, _api) = api_server(|clickhouse| ApiState {
            clickhouse,
            verifier: Some(verifier),
            client_telemetry: None,
            open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
        })
        .await;

        // Act / Assert
        assert_eq!(
            get(&format!("{url}/api/demo-usage?from=0&to=1"), Some("jwt")).await,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn demo_usage_with_a_relay_token_passes_authorization() {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, vts_relay_answer("relay")).await;
        let verifier = Arc::new(AppVerifier::new(format!("{}/verify", vts.url())));
        let (url, _api) = api_server(|clickhouse| ApiState {
            clickhouse,
            verifier: Some(verifier),
            client_telemetry: None,
            open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
        })
        .await;

        // Act
        let status = get(&format!("{url}/api/demo-usage?from=0&to=1"), Some("jwt")).await;

        // Assert: authorization passed and the unreachable ClickHouse failed the query
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn all_stats_reads_share_one_budget_and_past_it_are_rate_limited() {
        // Arrange: a budget of 2 reads that never refills
        let (url, _api) =
            api_server_with_read_budget(TokenBucket::new(2.0, 0.0), |clickhouse| ApiState {
                clickhouse,
                verifier: None,
                client_telemetry: None,
                open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
            })
            .await;

        // Act / Assert: an admitted read fails on the unreachable ClickHouse
        for path in ["/api/snapshots", "/api/usage?from=0&to=1"] {
            assert_eq!(
                get(&format!("{url}{path}"), None).await,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        let refused = reqwest::get(format!("{url}/api/namespaces")).await.unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.headers()["access-control-allow-origin"], "*");
        assert_eq!(refused.text().await.unwrap(), r#"{"error":"rate_limited"}"#);
        assert_eq!(get(&format!("{url}/healthz"), None).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn unauthorized_reads_leave_the_read_budget_untouched() {
        // Arrange: a budget of 1 read that never refills
        let (url, _api) =
            api_server_with_read_budget(TokenBucket::new(1.0, 0.0), |clickhouse| ApiState {
                clickhouse,
                verifier: None,
                client_telemetry: None,
                open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
            })
            .await;

        // Act / Assert
        for _ in 0..2 {
            assert_eq!(
                get(&format!("{url}/api/demo-usage"), None).await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            get(&format!("{url}/api/snapshots"), None).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            get(&format!("{url}/api/snapshots"), None).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn anonymous_and_temporary_apps_are_refused_without_a_permit() {
        // Arrange
        let store = StubServer::run(StatusCode::OK, "").await;
        let vts = StubServer::run(StatusCode::OK, vts_answer("temp-1", Some(""))).await;
        let verifier = Arc::new(AppVerifier::new(format!("{}/verify", vts.url())));
        let no_permits = Semaphore::new(0);
        no_permits.close();
        let (url, _api) = api_server(|_| ApiState {
            clickhouse: clickhouse(store.url()),
            verifier: Some(verifier),
            client_telemetry: None,
            open_app_permits: no_permits,
        })
        .await;
        let url = format!("{url}/api/usage?from=0&to=1");

        // Act / Assert: nothing reaches ClickHouse
        for token in [None, Some("jwt")] {
            let mut request = reqwest::Client::new().get(&url);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(response.text().await.unwrap().contains("stats_busy"));
        }
        assert!(store.requests().is_empty());
    }

    #[tokio::test]
    async fn anonymous_requests_past_the_permits_wait_for_their_turn() {
        // Arrange
        let store = StubServer::run(StatusCode::OK, "").await;
        let (url, _api) = api_server(|_| ApiState {
            clickhouse: clickhouse(store.url()),
            verifier: None,
            client_telemetry: None,
            open_app_permits: Semaphore::new(1),
        })
        .await;
        let url = format!("{url}/api/usage?from=0&to=1");

        // Act
        let mut requests = JoinSet::new();
        for _ in 0..20 {
            let url = url.clone();
            requests.spawn(async move { get(&url, None).await });
        }
        let statuses = requests.join_all().await;

        // Assert
        assert_eq!(statuses, [StatusCode::OK; 20]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_does_not_wait_for_its_turn_forever() {
        // Arrange
        let permits = Semaphore::new(0);

        // Act
        let permit = open_app_permit(&permits).await;

        // Assert
        assert!(permit.is_none());
    }

    #[tokio::test]
    async fn registered_and_relay_apps_need_no_permit() {
        // Arrange
        let store = StubServer::run(StatusCode::OK, "").await;
        let app_vts = StubServer::run(StatusCode::OK, vts_answer("app-1", Some(""))).await;
        let relay_vts = StubServer::run(StatusCode::OK, vts_relay_answer("relay")).await;

        // Act / Assert
        for (vts, path) in [
            (&app_vts, "snapshots"),
            (&relay_vts, "demo-usage?from=0&to=1"),
        ] {
            let verifier = Arc::new(AppVerifier::new(format!("{}/verify", vts.url())));
            let (url, _api) = api_server(|_| ApiState {
                clickhouse: clickhouse(store.url()),
                verifier: Some(verifier),
                client_telemetry: None,
                open_app_permits: Semaphore::new(0),
            })
            .await;
            assert_eq!(
                get(&format!("{url}/api/{path}"), Some("jwt")).await,
                StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn a_clickhouse_failure_is_unavailable_and_says_nothing_about_it() {
        // Arrange
        let store = StubServer::run(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Code: 60. DB::Exception: Unknown table (version 26.10)",
        )
        .await;
        let (url, _api) = api_server(|_| ApiState {
            clickhouse: clickhouse(store.url()),
            verifier: None,
            client_telemetry: None,
            open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
        })
        .await;

        // Act
        let failed = reqwest::get(format!("{url}/api/usage?from=0&to=1"))
            .await
            .unwrap();

        // Assert: a bad parameter still answers 400 with its reason
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = failed.text().await.unwrap();
        assert!(body.contains("stats_unavailable"), "{body}");
        assert!(!body.contains("DB::Exception"), "{body}");
        assert!(!body.contains("version"), "{body}");
        let refused = reqwest::get(format!("{url}/api/usage?to=1")).await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let body = refused.text().await.unwrap();
        assert!(body.contains("missing query parameter from"), "{body}");
    }

    #[tokio::test]
    async fn a_page_may_send_its_token_from_any_origin() {
        // Arrange
        let (url, _api) = api_server(|clickhouse| ApiState {
            clickhouse,
            verifier: None,
            client_telemetry: None,
            open_app_permits: Semaphore::new(MAX_OPEN_APP_REQUESTS),
        })
        .await;

        // Act
        let response = reqwest::Client::new()
            .request(reqwest::Method::OPTIONS, format!("{url}/api/snapshots"))
            .header("origin", "https://example.com")
            .header("access-control-request-headers", "authorization")
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let headers = response.headers();
        assert_eq!(headers["access-control-allow-origin"], "*");
        assert_eq!(headers["access-control-allow-headers"], "authorization");
    }

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn a_track_series_is_identified_by_its_publisher_and_full_name() {
        // Arrange
        let params = params(&[
            ("relay_id", "relay-a"),
            ("target", "track"),
            ("publisher_session_id", "7"),
            ("namespace", "app/live"),
            ("name", "video"),
            ("from", "0"),
            ("to", "60000"),
        ]);

        // Act
        let query = series_query(&params, "app".to_string()).unwrap();

        // Assert
        assert_eq!(
            query.target,
            SeriesTarget::Track {
                relay_id: "relay-a".to_string(),
                publisher_session_id: 7,
                namespace: "app/live".to_string(),
                name: "video".to_string(),
            }
        );
        assert_eq!(query.points, 90);
    }

    #[test]
    fn a_series_without_a_relay_id_is_rejected_with_the_same_error_for_every_target() {
        // Arrange
        let params = params(&[
            ("session_id", "1"),
            ("publisher_session_id", "7"),
            ("namespace", "app/live"),
            ("name", "video"),
            ("subscriber_session_id", "1"),
            ("request_id", "2"),
            ("from", "0"),
            ("to", "60000"),
        ]);

        // Act / Assert
        for target in ["relay", "session", "track", "subscription"] {
            let mut params = params.clone();
            params.insert("target".to_string(), target.to_string());
            let error = series_query(&params, "app".to_string()).unwrap_err();
            assert_eq!(error.to_string(), "missing query parameter relay_id");
        }
    }

    fn relay_series(from: &str, to: &str, points: &str) -> anyhow::Result<SeriesQuery> {
        series_query(
            &params(&[
                ("relay_id", "relay-a"),
                ("target", "relay"),
                ("from", from),
                ("to", to),
                ("points", points),
            ]),
            "app".to_string(),
        )
    }

    #[test]
    fn a_series_longer_than_the_retention_is_rejected() {
        // Act / Assert
        assert!(relay_series("0", "604800000", "90").is_ok());
        assert!(relay_series("0", "604800001", "90").is_err());
    }

    #[test]
    fn more_points_than_the_maximum_are_rejected() {
        // Act / Assert
        assert!(relay_series("0", "60000", "300").is_ok());
        assert!(relay_series("0", "60000", "301").is_err());
        assert!(relay_series("0", "60000", "0").is_err());
    }

    #[test]
    fn a_range_ending_before_it_starts_is_rejected() {
        // Act / Assert
        assert!(relay_series("60000", "0", "90").is_err());
    }

    #[test]
    fn a_session_series_without_its_id_is_rejected() {
        // Arrange
        let params = params(&[
            ("relay_id", "relay-a"),
            ("target", "session"),
            ("from", "0"),
            ("to", "1"),
        ]);

        // Act / Assert
        assert!(series_query(&params, "app".to_string()).is_err());
    }

    #[test]
    fn a_past_lookup_needs_a_previous_time_within_the_relay_silence() {
        // Act / Assert
        assert_eq!(past_snapshot_times(&params(&[])).unwrap(), None);
        assert_eq!(
            past_snapshot_times(&params(&[("at", "60000"), ("previous", "58000")])).unwrap(),
            Some((60000, 58000))
        );
        assert!(past_snapshot_times(&params(&[("at", "60000")])).is_err());
        assert!(past_snapshot_times(&params(&[("at", "60000"), ("previous", "60001")])).is_err());
        assert!(past_snapshot_times(&params(&[("at", "60000"), ("previous", "49999")])).is_err());
    }
}
