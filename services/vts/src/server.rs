use std::sync::Arc;

use http_server::{
    HttpServer, JsonResponse, error_response, healthz_response, json_response, read_json,
};
use hyper::{Method, Request, StatusCode, body::Incoming};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tracing::Instrument;

use crate::{
    registry::Registry,
    verify::{RejectReason, VerifiedToken, verify_token},
};

pub struct Secrets {
    pub registry: Arc<Registry>,
    pub temporary_app_secret: Option<String>,
}

pub fn run(listener: TcpListener, secrets: Arc<Secrets>) -> HttpServer {
    HttpServer::run(listener, move |request, _peer| {
        handle(request, secrets.clone())
    })
}

#[derive(Deserialize)]
struct VerifyRequest {
    token: String,
}

async fn handle(request: Request<Incoming>, secrets: Arc<Secrets>) -> JsonResponse {
    let (head, body) = request.into_parts();
    let span = tracing::info_span!(
        "vts.request",
        "http.request.method" = %head.method,
        "url.path" = head.uri.path(),
        "http.response.status_code" = tracing::field::Empty,
        app_id = tracing::field::Empty,
        is_relay = tracing::field::Empty,
        outcome = tracing::field::Empty,
    );
    telemetry_otlp::continue_trace_from(&span, &head.headers);
    let response = async {
        match (head.method, head.uri.path()) {
            (Method::GET, "/healthz") => healthz_response(),
            (Method::POST, "/verify") => verify(body, &secrets).await,
            _ => error_response(StatusCode::NOT_FOUND, "not_found"),
        }
    }
    .instrument(span.clone())
    .await;
    span.record("http.response.status_code", response.status().as_u16());
    response
}

async fn verify(body: Incoming, secrets: &Secrets) -> JsonResponse {
    let Some(request) = read_json::<VerifyRequest, _>(body).await else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let result = verify_against_registry(&request.token, secrets).await;
    let span = tracing::Span::current();
    match result {
        Ok(verified) => {
            span.record("app_id", verified.app_id.as_str());
            span.record("is_relay", verified.is_relay);
            span.record("outcome", "verified");
            tracing::info!(app_id = %verified.app_id, is_relay = verified.is_relay, "verify ok");
            json_response(
                StatusCode::OK,
                &json!({
                    "appId": verified.app_id,
                    "isRelay": verified.is_relay,
                    "claims": verified.claims,
                }),
            )
        }
        Err(reason) => {
            span.record("outcome", reason.as_str());
            tracing::info!(outcome = reason.as_str(), "verify rejected");
            error_response(StatusCode::UNAUTHORIZED, reason.as_str())
        }
    }
}

/// Reads the registry only when the list in memory may be why the token was rejected, so that a
/// new app or a rotated secret works at once.
async fn verify_against_registry(
    token: &str,
    secrets: &Secrets,
) -> Result<VerifiedToken, RejectReason> {
    let temporary_app_secret = secrets.temporary_app_secret.as_deref();
    match verify_token(token, &secrets.registry.apps(), temporary_app_secret) {
        Err(RejectReason::UnknownApp | RejectReason::InvalidSignature) => {
            let apps = secrets.registry.refresh().await;
            verify_token(token, &apps, temporary_app_secret)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use app_registry::testing::TemporaryRegistryFile;
    use serde_json::Value;

    use super::*;
    use crate::test_support::{
        APP_SECRET, TEMPORARY_APP_ID, TEMPORARY_SECRET, app_claims, capture_recorded_fields,
        temporary_app_claims, test_apps_json, token,
    };

    struct TestServer {
        base_url: String,
        registry_file: TemporaryRegistryFile,
        registry: Arc<Registry>,
        _server: HttpServer,
    }

    async fn start_server() -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let registry_file = TemporaryRegistryFile::new();
        registry_file.write(&test_apps_json());
        let registry = Arc::new(Registry::load(registry_file.store()).await.unwrap());
        TestServer {
            base_url,
            registry_file,
            registry: registry.clone(),
            _server: run(
                listener,
                Arc::new(Secrets {
                    registry,
                    temporary_app_secret: Some(TEMPORARY_SECRET.into()),
                }),
            ),
        }
    }

    fn url(server: &TestServer, path: &str) -> String {
        format!("{}{path}", server.base_url)
    }

    async fn post_verify(server: &TestServer, body: impl Into<reqwest::Body>) -> reqwest::Response {
        reqwest::Client::new()
            .post(url(server, "/verify"))
            .body(body)
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn post_verify_returns_200_with_the_claims_for_a_valid_token() {
        // Arrange
        let server = start_server().await;
        let claims = app_claims();
        let body = json!({ "token": token(&claims, APP_SECRET) }).to_string();

        // Act
        let response = post_verify(&server, body).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "appId": "APP", "isRelay": false, "claims": claims })
        );
    }

    #[tokio::test]
    async fn post_verify_returns_200_for_a_temporary_app_token() {
        // Arrange
        let server = start_server().await;
        let body = json!({ "token": token(&temporary_app_claims(), TEMPORARY_SECRET) }).to_string();

        // Act
        let response = post_verify(&server, body).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.json::<Value>().await.unwrap();
        assert_eq!(
            (&body["appId"], &body["isRelay"]),
            (&json!(TEMPORARY_APP_ID), &json!(false))
        );
    }

    #[tokio::test]
    async fn post_verify_returns_401_with_the_reason_for_a_rejected_token() {
        // Arrange
        let server = start_server().await;
        let body = json!({ "token": token(&app_claims(), "wrong") }).to_string();

        // Act
        let response = post_verify(&server, body).await;

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "error": "invalid_signature" })
        );
    }

    #[tokio::test]
    async fn post_verify_records_the_app_on_the_request_span_for_a_valid_token() {
        // Arrange
        let (recorded, _guard) = capture_recorded_fields();
        let server = start_server().await;
        let signed = token(&app_claims(), APP_SECRET);
        let body = json!({ "token": signed }).to_string();

        // Act
        post_verify(&server, body).await;

        // Assert
        let fields = recorded.of("vts.request");
        assert_eq!(fields["app_id"], "APP");
        assert_eq!(fields["is_relay"], "false");
        assert_eq!(fields["outcome"], "verified");
        assert!(fields.values().all(|value| !value.contains(&signed)));
    }

    #[tokio::test]
    async fn post_verify_records_the_reason_on_the_request_span_for_a_rejected_token() {
        // Arrange
        let (recorded, _guard) = capture_recorded_fields();
        let server = start_server().await;
        let body = json!({ "token": token(&app_claims(), "wrong") }).to_string();

        // Act
        post_verify(&server, body).await;

        // Assert
        let fields = recorded.of("vts.request");
        assert_eq!(fields["outcome"], "invalid_signature");
        assert!(!fields.contains_key("app_id"));
        assert!(!fields.contains_key("is_relay"));
    }

    #[tokio::test]
    async fn post_verify_uses_the_registry_in_memory_for_a_valid_token() {
        // Arrange
        let server = start_server().await;
        let body = json!({ "token": token(&app_claims(), APP_SECRET) }).to_string();
        server.registry_file.write("[]");

        // Act
        let before_refresh = post_verify(&server, body.clone()).await;
        server.registry.refresh().await;
        let after_refresh = post_verify(&server, body).await;

        // Assert
        assert_eq!(before_refresh.status(), StatusCode::OK);
        assert_eq!(after_refresh.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            after_refresh.json::<Value>().await.unwrap(),
            json!({ "error": "unknown_app" })
        );
    }

    #[tokio::test]
    async fn post_verify_accepts_an_app_added_after_start_on_its_first_request() {
        // Arrange
        let server = start_server().await;
        server
            .registry_file
            .write(r#"[{ "appId": "NEW", "secret": "new-secret", "isRelay": false }]"#);
        let claims = json!({ "appId": "NEW" });
        let body = json!({ "token": token(&claims, "new-secret") }).to_string();

        // Act
        let response = post_verify(&server, body).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn post_verify_accepts_a_secret_rotated_after_start_on_its_first_request() {
        // Arrange
        let server = start_server().await;
        server
            .registry_file
            .write(r#"[{ "appId": "APP", "secret": "rotated", "isRelay": false }]"#);
        let body = json!({ "token": token(&app_claims(), "rotated") }).to_string();

        // Act
        let response = post_verify(&server, body).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn post_verify_returns_400_when_the_body_has_no_token() {
        // Arrange
        let server = start_server().await;

        // Act
        let response = post_verify(&server, "{}").await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn post_verify_returns_400_for_a_non_json_body() {
        // Arrange
        let server = start_server().await;

        // Act
        let response = post_verify(&server, "token=abc").await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn post_verify_returns_400_for_a_body_over_the_size_limit() {
        // Arrange
        let server = start_server().await;
        let body = json!({ "token": "a".repeat(http_server::MAX_JSON_BODY_BYTES) }).to_string();

        // Act
        let response = post_verify(&server, body).await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn get_healthz_returns_200() {
        // Arrange
        let server = start_server().await;

        // Act
        let response = reqwest::get(url(&server, "/healthz")).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_routes_return_404() {
        // Arrange
        let server = start_server().await;

        // Act
        let response = reqwest::get(url(&server, "/verify")).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
