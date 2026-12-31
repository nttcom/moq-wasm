use std::time::{Duration, SystemTime};

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use telemetry_otlp::{Dependency, Outcome, counted_dependency_call};

use crate::{Access, ClaimError, ClaimPolicy, SignedToken};

const VERIFY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VtsVerifyError {
    #[error("token rejected: {0}")]
    Unauthorized(String),
    #[error("VTS unavailable: {0:#}")]
    Unavailable(#[source] anyhow::Error),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuthorizeError {
    #[error("no token")]
    MissingToken,
    #[error(transparent)]
    Verify(#[from] VtsVerifyError),
    /// The lifetime or a namespace claim fails `SignedToken::check`.
    #[error("invalid claims: {0}")]
    InvalidClaims(#[source] ClaimError),
    /// A relay token, or a claim for the access that does not cover the
    /// namespace prefix.
    #[error("forbidden")]
    Forbidden,
}

impl AuthorizeError {
    pub fn http_error(&self) -> (StatusCode, &'static str) {
        match self {
            Self::MissingToken => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Verify(VtsVerifyError::Unauthorized(_)) => {
                (StatusCode::UNAUTHORIZED, "invalid_token")
            }
            Self::Verify(VtsVerifyError::Unavailable(_)) => {
                (StatusCode::SERVICE_UNAVAILABLE, "vts_unavailable")
            }
            Self::InvalidClaims(_) => (StatusCode::UNAUTHORIZED, "invalid_token_lifetime"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
        }
    }
}

/// The HTTP answer to a request a service refuses: the status and the `error`
/// code of its body. `From<AuthorizeError>` takes them from
/// `AuthorizeError::http_error`.
#[derive(Debug, PartialEq, Eq)]
pub struct Rejection {
    pub status: StatusCode,
    pub error: &'static str,
}

impl From<AuthorizeError> for Rejection {
    fn from(authorize_error: AuthorizeError) -> Self {
        let (status, error) = authorize_error.http_error();
        Self { status, error }
    }
}

#[derive(Serialize)]
struct VerifyRequest<'a> {
    token: &'a str,
}

#[derive(Deserialize)]
struct VerifyErrorResponse {
    error: String,
}

/// Verifies a client token against the VTS `POST /verify` endpoint.
///
/// The VTS checks only the signature; callers must apply `SignedToken::check`
/// with their own `ClaimPolicy` and authorization rules.
pub struct VtsClient {
    http: reqwest::Client,
    verify_url: String,
}

impl VtsClient {
    pub fn new(verify_url: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            verify_url,
        }
    }

    pub async fn verify(&self, token: &str) -> Result<SignedToken, VtsVerifyError> {
        counted_dependency_call(
            Dependency::Vts,
            self.request_verification(token),
            |verified| match verified {
                Ok(_) => Outcome::Ok,
                Err(VtsVerifyError::Unauthorized(_)) => Outcome::Refused,
                Err(VtsVerifyError::Unavailable(_)) => Outcome::Error,
            },
        )
        .await
    }

    async fn request_verification(&self, token: &str) -> Result<SignedToken, VtsVerifyError> {
        let response = self
            .http
            .post(&self.verify_url)
            .timeout(VERIFY_TIMEOUT)
            .headers(telemetry_otlp::current_trace_headers())
            .json(&VerifyRequest { token })
            .send()
            .await
            .map_err(|error| VtsVerifyError::Unavailable(error.into()))?;
        match response.status() {
            StatusCode::OK => response
                .json::<SignedToken>()
                .await
                .map_err(|error| VtsVerifyError::Unavailable(error.into())),
            StatusCode::UNAUTHORIZED => {
                let reason = response
                    .json::<VerifyErrorResponse>()
                    .await
                    .map(|body| body.error)
                    .unwrap_or_else(|_| "unauthorized".to_string());
                Err(VtsVerifyError::Unauthorized(reason))
            }
            status => Err(VtsVerifyError::Unavailable(anyhow::anyhow!(
                "unexpected VTS status {status}"
            ))),
        }
    }

    /// Verifies `token` and checks its lifetime and claim syntax under
    /// `policy`, without checking what the token may access.
    ///
    /// Fails with `MissingToken` when `token` is `None` (before calling the
    /// VTS), `Verify` with the error of `verify`, and `InvalidClaims` when
    /// `SignedToken::check` fails.
    pub async fn authenticate(
        &self,
        token: Option<&str>,
        policy: ClaimPolicy,
    ) -> Result<SignedToken, AuthorizeError> {
        let token = token.ok_or(AuthorizeError::MissingToken)?;
        let verified = self.verify(token).await?;
        verified
            .check(policy, SystemTime::now())
            .map_err(AuthorizeError::InvalidClaims)?;
        Ok(verified)
    }

    /// `authenticate`, then fails with `Forbidden` unless
    /// `SignedToken::permits(access, namespace_prefix)`.
    pub async fn authorize(
        &self,
        token: Option<&str>,
        access: Access,
        namespace_prefix: &str,
        policy: ClaimPolicy,
    ) -> Result<SignedToken, AuthorizeError> {
        let verified = self.authenticate(token, policy).await?;
        if !verified.permits(access, namespace_prefix) {
            return Err(AuthorizeError::Forbidden);
        }
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use http_server::testing::{REFUSED_URL, StubServer};
    use hyper::StatusCode;
    use serde_json::json;
    use telemetry_otlp::testing::take_dependency_calls;

    use super::*;

    #[tokio::test]
    async fn authenticate_checks_the_lifetime_but_not_the_scope() {
        // Arrange
        let now = crate::unix_now();
        let token = |exp: u64| {
            json!({ "appId": "APP", "isRelay": false, "claims": { "appId": "APP", "iat": now, "exp": exp } })
                .to_string()
        };
        let unscoped = StubServer::run(StatusCode::OK, token(now + 60)).await;
        let long_lived = StubServer::run(StatusCode::OK, token(now + 3600)).await;
        let authenticate = |server: &StubServer| {
            let client = VtsClient::new(format!("{}/verify", server.url()));
            async move {
                client
                    .authenticate(Some("jwt"), ClaimPolicy::SHORT_LIVED)
                    .await
            }
        };

        // Act
        let unscoped = authenticate(&unscoped).await;
        let long_lived = authenticate(&long_lived).await;

        // Assert
        assert_eq!(unscoped.unwrap().app_id, "APP");
        assert!(matches!(
            long_lived,
            Err(AuthorizeError::InvalidClaims(ClaimError::TtlTooLong))
        ));
    }

    #[tokio::test]
    async fn a_verification_given_up_before_the_vts_answers_is_counted_as_an_error() {
        // Arrange: a server that accepts the connection and never answers
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/verify", listener.local_addr().unwrap());
        let client = VtsClient::new(url);
        take_dependency_calls();

        // Act
        let answered = tokio::time::timeout(Duration::from_millis(100), client.verify("jwt")).await;

        // Assert
        assert!(answered.is_err());
        assert_eq!(take_dependency_calls(), [(Dependency::Vts, Outcome::Error)]);
    }

    #[test]
    fn each_authorization_failure_keeps_its_status_and_error() {
        // Act / Assert
        assert_eq!(
            [
                AuthorizeError::MissingToken,
                VtsVerifyError::Unauthorized("bad".to_string()).into(),
                VtsVerifyError::Unavailable(anyhow::anyhow!("down")).into(),
                AuthorizeError::InvalidClaims(ClaimError::Expired),
                AuthorizeError::Forbidden,
            ]
            .map(|error| error.http_error()),
            [
                (StatusCode::UNAUTHORIZED, "unauthorized"),
                (StatusCode::UNAUTHORIZED, "invalid_token"),
                (StatusCode::SERVICE_UNAVAILABLE, "vts_unavailable"),
                (StatusCode::UNAUTHORIZED, "invalid_token_lifetime"),
                (StatusCode::FORBIDDEN, "forbidden"),
            ]
        );
    }

    #[tokio::test]
    async fn authorize_without_a_token_fails_before_calling_the_vts() {
        // Arrange
        let server = StubServer::run(StatusCode::OK, "{}").await;
        let client = VtsClient::new(format!("{}/verify", server.url()));

        // Act
        let error = client
            .authorize(None, Access::Bots, "APP/room", ClaimPolicy::SHORT_LIVED)
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, AuthorizeError::MissingToken));
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn authorize_returns_the_verified_token_or_the_vts_failure() {
        // Arrange
        let now = crate::unix_now();
        let body = json!({
            "appId": "APP",
            "isRelay": false,
            "claims": { "appId": "APP", "calls": "room", "iat": now, "exp": now + 60 },
        })
        .to_string();
        let ok = StubServer::run(StatusCode::OK, body).await;
        let rejecting = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"bad"}"#).await;
        let failing = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, "{}").await;
        let authorize = |server: &StubServer| {
            let client = VtsClient::new(format!("{}/verify", server.url()));
            async move {
                client
                    .authorize(
                        Some("jwt"),
                        Access::Calls,
                        "APP/room/phone",
                        ClaimPolicy::SHORT_LIVED,
                    )
                    .await
            }
        };

        // Act
        let verified = authorize(&ok).await;
        let unauthorized = authorize(&rejecting).await;
        let unavailable = authorize(&failing).await;

        // Assert
        assert_eq!(verified.unwrap().app_id, "APP");
        assert!(
            matches!(unauthorized, Err(AuthorizeError::Verify(VtsVerifyError::Unauthorized(ref reason))) if reason == "bad")
        );
        assert!(matches!(
            unavailable,
            Err(AuthorizeError::Verify(VtsVerifyError::Unavailable(_)))
        ));
    }

    #[tokio::test]
    async fn authorize_reports_a_vts_failure_with_its_message_and_cause() {
        // Arrange
        let rejecting = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"bad"}"#).await;
        let failing = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, "{}").await;
        let authorize = |server: &StubServer| {
            let client = VtsClient::new(format!("{}/verify", server.url()));
            async move {
                let error = client
                    .authorize(
                        Some("jwt"),
                        Access::Calls,
                        "APP/room",
                        ClaimPolicy::SHORT_LIVED,
                    )
                    .await
                    .unwrap_err();
                let cause = error.source().map(ToString::to_string);
                (error.to_string(), cause)
            }
        };

        // Act
        let unauthorized = authorize(&rejecting).await;
        let unavailable = authorize(&failing).await;

        // Assert
        assert_eq!(unauthorized, ("token rejected: bad".to_string(), None));
        let cause = "unexpected VTS status 500 Internal Server Error".to_string();
        assert_eq!(
            unavailable,
            (format!("VTS unavailable: {cause}"), Some(cause))
        );
    }

    #[tokio::test]
    async fn verifies_a_signed_token_from_a_200_response() {
        // Arrange
        let body = r#"{"appId":"app-1","isRelay":false,"claims":{"appId":"app-1","subscribe":"","iat":100,"exp":200}}"#;
        let server = StubServer::run(StatusCode::OK, body).await;
        let client = VtsClient::new(format!("{}/verify", server.url()));

        // Act
        let signed = client.verify("jwt-token").await.unwrap();

        // Assert
        assert_eq!(signed.app_id, "app-1");
        assert!(!signed.is_relay);
        assert_eq!(signed.claims.subscribe.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn maps_401_responses_to_unauthorized_with_reason_or_fallback() {
        // Arrange
        let with_reason =
            StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"invalid signature"}"#).await;
        let without_json = StubServer::run(StatusCode::UNAUTHORIZED, "denied").await;
        let client_reason = VtsClient::new(format!("{}/verify", with_reason.url()));
        let client_fallback = VtsClient::new(format!("{}/verify", without_json.url()));

        // Act
        let err_reason = client_reason.verify("bad").await.unwrap_err();
        let err_fallback = client_fallback.verify("bad").await.unwrap_err();

        // Assert
        assert!(
            matches!(err_reason, VtsVerifyError::Unauthorized(ref reason) if reason == "invalid signature")
        );
        assert!(
            matches!(err_fallback, VtsVerifyError::Unauthorized(ref reason) if reason == "unauthorized")
        );
    }

    #[tokio::test]
    async fn each_verification_is_counted_by_its_result() {
        // Arrange
        let body =
            r#"{"appId":"app-1","isRelay":false,"claims":{"appId":"app-1","iat":100,"exp":200}}"#;
        let ok = StubServer::run(StatusCode::OK, body).await;
        let rejecting = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"bad"}"#).await;
        take_dependency_calls();

        // Act
        for url in [ok.url(), rejecting.url(), REFUSED_URL] {
            let _ = VtsClient::new(format!("{url}/verify")).verify("jwt").await;
        }

        // Assert
        assert_eq!(
            take_dependency_calls(),
            [Outcome::Ok, Outcome::Refused, Outcome::Error]
                .map(|outcome| (Dependency::Vts, outcome))
        );
    }

    #[tokio::test]
    async fn maps_non_401_errors_and_unreachable_vts_to_unavailable() {
        // Arrange
        let server_error = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, "{}").await;
        let client_500 = VtsClient::new(format!("{}/verify", server_error.url()));
        let client_unreachable = VtsClient::new(format!("{REFUSED_URL}/verify"));

        // Act
        let err_500 = client_500.verify("jwt").await.unwrap_err();
        let err_unreachable = client_unreachable.verify("jwt").await.unwrap_err();

        // Assert
        assert!(matches!(err_500, VtsVerifyError::Unavailable(_)));
        assert!(matches!(err_unreachable, VtsVerifyError::Unavailable(_)));
    }
}
