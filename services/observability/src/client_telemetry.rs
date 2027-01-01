mod otlp_export;
mod rate_limiter;
mod report;

use std::{net::IpAddr, sync::Arc};

use auth_token::{ANONYMOUS_APP_ID, AuthorizeError, unix_now_ms};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::{HeaderMap, StatusCode, body::Incoming};

use rate_limiter::RateLimiter;
use report::{bound_record_times, parse_report};
use telemetry::client_report::ClientReport;

use crate::{app_verifier::AppVerifier, config::OtlpEndpoints, otlp};

const MAX_BODY_BYTES: usize = 64 * 1024;

pub struct ClientTelemetry {
    http: reqwest::Client,
    verifier: Option<Arc<AppVerifier>>,
    endpoints: OtlpEndpoints,
    trusted_proxy_hops: usize,
    rate_limiter: RateLimiter,
}

#[derive(Debug)]
pub(crate) enum Rejection {
    RateLimited,
    TooLarge,
    Invalid(anyhow::Error),
    Token(AuthorizeError),
    CollectorUnavailable,
}

impl Rejection {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Token(error) => error.http_error().0,
            Self::CollectorUnavailable => StatusCode::BAD_GATEWAY,
        }
    }

    pub(crate) fn code(&self) -> String {
        match self {
            Self::RateLimited => "rate_limited".to_string(),
            Self::TooLarge => "too_large".to_string(),
            Self::Invalid(error) => format!("invalid_report: {error:#}"),
            Self::Token(error) => error.http_error().1.to_string(),
            Self::CollectorUnavailable => "collector_unavailable".to_string(),
        }
    }
}

impl ClientTelemetry {
    pub fn new(
        verifier: Option<Arc<AppVerifier>>,
        endpoints: OtlpEndpoints,
        trusted_proxy_hops: usize,
    ) -> Option<Self> {
        if endpoints.logs.is_none() && endpoints.metrics.is_none() && endpoints.traces.is_none() {
            return None;
        }
        Some(Self {
            http: reqwest::Client::new(),
            verifier,
            endpoints,
            trusted_proxy_hops,
            rate_limiter: RateLimiter::new(),
        })
    }

    pub(crate) async fn receive(
        &self,
        peer: IpAddr,
        headers: &HeaderMap,
        body: Incoming,
    ) -> Result<(), Rejection> {
        if !self.rate_limiter.allow(http_server::client_key(
            headers,
            peer,
            self.trusted_proxy_hops,
        )) {
            return Err(Rejection::RateLimited);
        }
        let body = match Limited::new(body, MAX_BODY_BYTES).collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(error) if error.downcast_ref::<LengthLimitError>().is_some() => {
                return Err(Rejection::TooLarge);
            }
            Err(error) => return Err(Rejection::Invalid(anyhow::anyhow!(error))),
        };
        let mut report = parse_report(&body).map_err(Rejection::Invalid)?;
        bound_record_times(&mut report, unix_now_ms());
        let app_id = self.app_id(report.token.as_deref()).await?;
        self.export(&report, &app_id).await
    }

    async fn app_id(&self, token: Option<&str>) -> Result<String, Rejection> {
        let (Some(verifier), Some(token)) = (&self.verifier, token) else {
            return Ok(ANONYMOUS_APP_ID.to_string());
        };
        let verified = verifier.verify(token).await.map_err(Rejection::Token)?;
        Ok(verified.app_id)
    }

    async fn export(&self, report: &ClientReport, app_id: &str) -> Result<(), Rejection> {
        let logs = self.forward(
            self.endpoints.logs.as_deref(),
            otlp_export::logs_request(report, app_id),
        );
        let metrics = self.forward(
            self.endpoints.metrics.as_deref(),
            otlp_export::metrics_request(report, app_id),
        );
        let traces = self.forward(
            self.endpoints.traces.as_deref(),
            otlp_export::traces_request(report, app_id),
        );
        let (logs, metrics, traces) = tokio::join!(logs, metrics, traces);
        logs.and(metrics).and(traces).map_err(|error| {
            tracing::warn!(%error, app_id, "client telemetry was not exported");
            Rejection::CollectorUnavailable
        })
    }

    async fn forward(
        &self,
        endpoint: Option<&str>,
        request: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        match (endpoint, request) {
            (Some(endpoint), Some(request)) => {
                otlp::post(&self.http, endpoint, request.to_string()).await
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use http_server::{
        HttpServer,
        testing::{REFUSED_URL, StubServer},
    };
    use hyper::StatusCode;
    use serde_json::{Value, json};

    use super::{ClientTelemetry, MAX_BODY_BYTES, unix_now_ms};
    use crate::{
        api_server::{ApiLimits, ApiState},
        app_verifier::AppVerifier,
        config::OtlpEndpoints,
        test_support::{api_server, vts_answer},
    };

    struct Observability {
        url: String,
        _api: HttpServer,
    }

    async fn collector() -> StubServer {
        StubServer::run(StatusCode::OK, "").await
    }

    fn forwarded(collector: &StubServer) -> Vec<(String, String)> {
        collector
            .requests()
            .into_iter()
            .map(|request| {
                let body = String::from_utf8(request.body.to_vec()).unwrap();
                (request.uri, body)
            })
            .collect()
    }

    async fn observability(
        collector: &StubServer,
        vts_verify_url: Option<String>,
    ) -> Observability {
        observability_behind(collector, vts_verify_url, 2).await
    }

    async fn observability_behind(
        collector: &StubServer,
        vts_verify_url: Option<String>,
        trusted_proxy_hops: usize,
    ) -> Observability {
        let verifier = vts_verify_url.map(|url| Arc::new(AppVerifier::new(url)));
        let client_telemetry = ClientTelemetry::new(
            verifier.clone(),
            OtlpEndpoints {
                logs: Some(format!("{}/v1/logs", collector.url())),
                metrics: Some(format!("{}/v1/metrics", collector.url())),
                traces: Some(format!("{}/v1/traces", collector.url())),
            },
            trusted_proxy_hops,
        );
        let (url, api) = api_server(|clickhouse| ApiState {
            clickhouse,
            verifier,
            client_telemetry,
            limits: ApiLimits::default(),
        })
        .await;
        Observability {
            url: format!("{url}/api/client-telemetry"),
            _api: api,
        }
    }

    fn report(token: Option<&str>) -> Value {
        json!({
            "token": token,
            "clientId": "c1",
            "page": "live-viewer",
            "logs": [{ "timeMs": 1, "level": "warn", "target": "moqt", "message": "m" }],
            "stats": [{ "timeMs": 1, "values": { "bufferMs": 100 } }],
            "spans": [{
                "traceId": "0123456789abcdef0123456789abcdef",
                "spanId": "0123456789abcdef",
                "name": "moqt.subscriber.subscribe",
                "startTimeMs": 1,
                "endTimeMs": 2,
            }],
        })
    }

    async fn answer(observability: &Observability, body: String) -> reqwest::Response {
        reqwest::Client::new()
            .post(&observability.url)
            .header("content-type", "text/plain")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn post(observability: &Observability, body: String) -> StatusCode {
        answer(observability, body).await.status()
    }

    #[tokio::test]
    async fn an_anonymous_report_is_forwarded_as_anon_logs_metrics_and_traces() {
        // Arrange
        let collector = collector().await;
        let observability = observability(&collector, None).await;

        // Act
        let status = post(&observability, report(None).to_string()).await;

        // Assert: the report is answered only after all three are forwarded
        assert_eq!(status, StatusCode::ACCEPTED);
        let mut forwarded = forwarded(&collector);
        forwarded.sort();
        assert_eq!(forwarded.len(), 3);
        assert_eq!(forwarded[0].0, "/v1/logs");
        assert_eq!(forwarded[1].0, "/v1/metrics");
        assert_eq!(forwarded[2].0, "/v1/traces");
        assert!(forwarded.iter().all(|(_, body)| body.contains("\"anon\"")));
    }

    #[tokio::test]
    async fn a_verified_token_names_the_app_of_the_report() {
        // Arrange
        let collector = collector().await;
        let vts = StubServer::run(StatusCode::OK, vts_answer("app-1", None)).await;
        let observability = observability(&collector, Some(format!("{}/verify", vts.url()))).await;

        // Act
        let status = post(&observability, report(Some("jwt")).to_string()).await;

        // Assert
        assert_eq!(status, StatusCode::ACCEPTED);
        let (_, body) = &forwarded(&collector)[0];
        assert!(body.contains("\"app-1\""), "{body}");
    }

    #[tokio::test]
    async fn a_rejected_token_forwards_nothing() {
        // Arrange
        let collector = collector().await;
        let vts = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"bad"}"#).await;
        let observability = observability(&collector, Some(format!("{}/verify", vts.url()))).await;

        // Act
        let response = answer(&observability, report(Some("jwt")).to_string()).await;

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.text().await.unwrap(),
            r#"{"error":"invalid_token"}"#
        );
        assert!(collector.requests().is_empty());
    }

    #[tokio::test]
    async fn a_token_that_cannot_be_verified_while_the_vts_is_down_forwards_nothing() {
        // Arrange
        let collector = collector().await;
        let observability = observability(&collector, Some(format!("{REFUSED_URL}/verify"))).await;

        // Act
        let response = answer(&observability, report(Some("jwt")).to_string()).await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.text().await.unwrap(),
            r#"{"error":"vts_unavailable"}"#
        );
        assert!(collector.requests().is_empty());
    }

    fn times(value: &Value, times: &mut Vec<u64>) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    if name.ends_with("TimeUnixNano") || name == "timeUnixNano" {
                        times.push(value.as_str().unwrap().parse::<u64>().unwrap() / 1_000_000);
                    } else {
                        self::times(value, times);
                    }
                }
            }
            Value::Array(values) => values.iter().for_each(|value| self::times(value, times)),
            _ => {}
        }
    }

    #[tokio::test]
    async fn record_times_over_a_day_off_the_server_s_clock_are_forwarded_as_the_receive_time() {
        // Arrange: 100 logs each on a day of its own, and records dated 1970 and 2100
        const DAY_MS: u64 = 86_400_000;
        const IN_2100_MS: u64 = 4_102_444_800_000;
        let collector = collector().await;
        let observability = observability(&collector, None).await;
        let now_ms = unix_now_ms();
        let logs: Vec<Value> = (2..=101)
            .map(|days| json!({ "timeMs": now_ms - days * DAY_MS, "level": "warn", "target": "moqt", "message": "m" }))
            .collect();
        let body = json!({
            "clientId": "c1",
            "page": "p",
            "logs": logs,
            "stats": [{ "timeMs": IN_2100_MS, "values": { "bufferMs": 100 } }],
            "publisherStats": [{ "timeMs": 1, "audio": { "encodedKbps": 64 } }],
            "spans": [{
                "traceId": "0123456789abcdef0123456789abcdef",
                "spanId": "0123456789abcdef",
                "name": "s",
                "startTimeMs": 1,
                "endTimeMs": IN_2100_MS,
            }],
        });

        // Act
        let status = post(&observability, body.to_string()).await;

        // Assert
        assert_eq!(status, StatusCode::ACCEPTED);
        let mut forwarded_times = Vec::new();
        for (_, body) in forwarded(&collector) {
            times(&serde_json::from_str(&body).unwrap(), &mut forwarded_times);
        }
        assert_eq!(forwarded_times.len(), 104);
        let off: Vec<u64> = forwarded_times
            .into_iter()
            .filter(|time_ms| time_ms.abs_diff(now_ms) > DAY_MS)
            .collect();
        assert!(
            off.is_empty(),
            "{} times are off: {:?}",
            off.len(),
            &off[..off.len().min(3)]
        );
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_too_large() {
        // Arrange
        let collector = collector().await;
        let observability = observability(&collector, None).await;

        // Act
        let status = post(&observability, "x".repeat(MAX_BODY_BYTES + 1)).await;

        // Assert
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_client_past_its_burst_is_rate_limited() {
        // Arrange
        let collector = collector().await;
        let observability = observability(&collector, None).await;
        let body = json!({ "clientId": "c1", "page": "p" }).to_string();
        let mut statuses = Vec::new();

        // Act
        for _ in 0..11 {
            statuses.push(post(&observability, body.clone()).await);
        }

        // Assert
        assert!(
            statuses[..10]
                .iter()
                .all(|status| *status == StatusCode::ACCEPTED)
        );
        assert_eq!(statuses[10], StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn without_a_trusted_proxy_a_forwarded_address_does_not_escape_the_limit() {
        // Arrange
        let collector = collector().await;
        let observability = observability_behind(&collector, None, 0).await;
        let body = json!({ "clientId": "c1", "page": "p" }).to_string();
        let mut statuses = Vec::new();

        // Act
        for n in 0..11 {
            let response = reqwest::Client::new()
                .post(&observability.url)
                .header("x-forwarded-for", format!("198.51.100.{n}, 203.0.113.1"))
                .body(body.clone())
                .send()
                .await
                .unwrap();
            statuses.push(response.status());
        }

        // Assert
        assert_eq!(statuses[10], StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn without_an_otlp_endpoint_there_is_no_receiver() {
        // Act
        let client_telemetry = ClientTelemetry::new(None, OtlpEndpoints::default(), 2);

        // Assert
        assert!(client_telemetry.is_none());
    }
}
