use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use moqt::{
    Session,
    executor::{self, AbortOnDrop},
};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::{bot_dispatcher_client::BotDispatcherClient, state_sync_task::now_ms};

const POLL_INTERVAL: Duration = Duration::from_secs(10);
/// A token from `temporary-apps` or `bot-dispatcher` is renewed this long before it expires.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);

/// Where the next token comes from.
#[derive(Clone)]
pub(crate) enum TokenRenewal {
    /// Whatever the file holds, re-read on every poll.
    File(PathBuf),
    /// A temporary app's token, renewed by `POST /tokens/refresh` on the
    /// temporary-apps service at this URL shortly before it expires.
    Issuer(String),
    /// The token `bot-dispatcher` signs for the recording it started, renewed shortly
    /// before it expires.
    BotDispatcher(Arc<BotDispatcherClient>),
}

impl TokenRenewal {
    /// `None` keeps `current`.
    async fn next(&self, current: &str) -> Result<Option<String>> {
        let renews_near_expiry = !matches!(self, Self::File(_));
        if renews_near_expiry && !expires_within(current, REFRESH_MARGIN, now_ms() / 1000) {
            return Ok(None);
        }
        let token = match self {
            Self::File(path) => read_token_file(path).await?,
            Self::Issuer(url) => refresh_at_issuer(url, current).await?,
            Self::BotDispatcher(dispatcher) => {
                // A `bot-dispatcher` without authorization signs none, and the relay asks for none.
                match dispatcher.token().await? {
                    Some(token) => token,
                    None => return Ok(None),
                }
            }
        };
        Ok((token != current).then_some(token))
    }
}

/// Lets a recording outlive the token it connected with.
pub(crate) struct TokenRefreshTask {
    _join_handle: AbortOnDrop,
}

impl TokenRefreshTask {
    /// `current` is the token in force, which the session's
    /// `AuthorizationTokenSource` sends on a connection opened after this one.
    pub(crate) fn run(
        session: Arc<Session>,
        renewal: TokenRenewal,
        app_id: String,
        current: Arc<Mutex<String>>,
    ) -> Self {
        let join_handle = executor::spawn("recorder-token-refresh", async move {
            let mut interval = tokio::time::interval(POLL_INTERVAL);
            loop {
                interval.tick().await;
                let in_force = current.lock().await.clone();
                let token = match renewal.next(&in_force).await {
                    Ok(Some(token)) => token,
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(
                            error = format!("{error:#}"),
                            "keeping the current authorization token"
                        );
                        continue;
                    }
                };
                match session
                    .subscriber()
                    .refresh_authorization_token(app_id.clone(), &token)
                    .await
                {
                    Ok(_) => {
                        tracing::info!("authorization token refreshed");
                        *current.lock().await = token;
                    }
                    Err(error) => tracing::warn!(%error, "authorization token refresh rejected"),
                }
            }
        })
        .abort_on_drop();
        Self {
            _join_handle: join_handle,
        }
    }
}

/// A token without a readable `exp` counts as expiring, so it is renewed.
fn expires_within(token: &str, margin: Duration, now: u64) -> bool {
    auth_token::decode_unverified_payload(token)
        .and_then(|claims| claims.get("exp").and_then(Value::as_u64))
        .is_none_or(|exp| exp <= now + margin.as_secs())
}

async fn refresh_at_issuer(url: &str, token: &str) -> Result<String> {
    let response = reqwest::Client::new()
        .post(format!("{}/tokens/refresh", url.trim_end_matches('/')))
        .timeout(Duration::from_secs(10))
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

/// The file holds one JWT; surrounding whitespace, such as a trailing newline,
/// is ignored.
pub(crate) async fn read_token_file(path: &Path) -> Result<String> {
    let content = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("cannot read the token file {}", path.display()))?;
    let token = content.trim();
    if token.is_empty() {
        bail!("token file {} is empty", path.display());
    }
    Ok(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_file(name: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("recorder-{name}-{}", std::process::id()));
        std::fs::write(&path, content).unwrap();
        path
    }

    fn token_expiring_at(exp: u64) -> String {
        auth_token::sign_token(&serde_json::json!({ "appId": "temp-a", "exp": exp }), "s").unwrap()
    }

    #[test]
    fn an_issuer_token_is_renewed_only_within_the_margin() {
        // Arrange
        let margin = Duration::from_secs(300);

        // Act / Assert
        assert!(!expires_within(&token_expiring_at(1_000), margin, 600));
        assert!(expires_within(&token_expiring_at(1_000), margin, 700));
        assert!(expires_within("not-a-jwt", margin, 0));
    }

    #[tokio::test]
    async fn reads_the_trimmed_token() {
        // Arrange
        let path = token_file("token-trimmed", "  jwt-value\n");

        // Act
        let token = read_token_file(&path).await;

        // Assert
        assert_eq!(token.unwrap(), "jwt-value");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn rejects_an_empty_file() {
        // Arrange
        let path = token_file("token-empty", " \n");

        // Act
        let token = read_token_file(&path).await;

        // Assert
        assert!(token.is_err());
        std::fs::remove_file(path).unwrap();
    }
}
