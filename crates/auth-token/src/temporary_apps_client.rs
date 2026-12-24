use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The token that `POST /tokens/refresh` at `temporary_apps_url` signs for
/// another hour in place of `token`. Fails when the service is unreachable,
/// refuses the token, or answers without one.
pub async fn renew_temporary_app_token(temporary_apps_url: &str, token: &str) -> Result<String> {
    let response = reqwest::Client::new()
        .post(format!(
            "{}/tokens/refresh",
            temporary_apps_url.trim_end_matches('/')
        ))
        .timeout(REQUEST_TIMEOUT)
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .context("cannot reach the temporary-apps service")?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "the temporary-apps service answered {status}: {}",
            body["error"]
        );
    }
    body["token"]
        .as_str()
        .map(str::to_string)
        .context("the temporary-apps service answered without a token")
}

#[cfg(all(test, feature = "hmac"))]
mod tests {
    use http_server::testing::StubServer;
    use hyper::StatusCode;

    use super::*;
    use crate::{sign_token, unix_now};

    fn token_expiring_in(secs: u64) -> String {
        let claims = serde_json::json!({ "appId": "temp-a", "exp": unix_now() + secs });
        sign_token(&claims, "s").unwrap()
    }

    #[tokio::test]
    async fn a_token_is_replaced_by_the_one_the_service_signs() {
        // Arrange
        let server = StubServer::run(StatusCode::OK, r#"{"token":"renewed"}"#).await;
        let token = token_expiring_in(60);

        // Act
        let renewed = renew_temporary_app_token(&format!("{}/", server.url()), &token).await;

        // Assert
        assert_eq!(renewed.unwrap(), "renewed");
        assert_eq!(server.requests()[0].uri, "/tokens/refresh");
    }

    #[tokio::test]
    async fn a_refused_token_or_an_answer_without_a_token_fails() {
        // Arrange
        let refusing = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"expired"}"#).await;
        let empty = StubServer::run(StatusCode::OK, "{}").await;
        let token = token_expiring_in(60);

        // Act
        let refused = renew_temporary_app_token(refusing.url(), &token).await;
        let without_token = renew_temporary_app_token(empty.url(), &token).await;

        // Assert
        assert!(refused.is_err());
        assert!(without_token.is_err());
    }
}
