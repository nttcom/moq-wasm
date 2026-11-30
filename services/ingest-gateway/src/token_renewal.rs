use std::{sync::Arc, time::Duration};

use auth_token::{renew_temporary_app_token, temporary_app_id, unix_now};
use broadcast::{RelayConnection, TokenRefreshTask};
use moqt::{
    Session,
    executor::{self, AbortOnDrop},
};
use tokio::sync::Mutex;

const POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Renews temporary app tokens at the temporary-apps service when its URL is
/// configured; other tokens are presented unchanged until they expire.
#[derive(Clone, Debug)]
pub(crate) struct TokenRenewal {
    temporary_apps_url: Option<String>,
}

impl TokenRenewal {
    pub(crate) fn new(temporary_apps_url: Option<String>) -> Self {
        Self { temporary_apps_url }
    }

    fn url_for(&self, token: &str) -> Option<String> {
        temporary_app_id(token, unix_now()).ok()?;
        self.temporary_apps_url.clone()
    }

    /// Renews `token` for `connection` until the returned task is dropped;
    /// `None` when `token` is not renewable.
    pub(crate) fn run_for_connection(
        &self,
        connection: &RelayConnection,
        token: &str,
    ) -> Option<TokenRefreshTask> {
        let url = self.url_for(token)?;
        Some(TokenRefreshTask::run(connection.clone(), move |current| {
            let url = url.clone();
            async move { renew_temporary_app_token(&url, &current).await }
        }))
    }

    /// Renews `token` for `session` and stores each renewed token in `current`,
    /// which the session's CLIENT_SETUP reads; `None` when `token` is not
    /// renewable.
    pub(crate) fn run_for_session(
        &self,
        session: Arc<Session>,
        token: &str,
        current: Arc<Mutex<String>>,
    ) -> Option<SessionTokenRefreshTask> {
        let url = self.url_for(token)?;
        Some(SessionTokenRefreshTask::run(session, current, url))
    }
}

/// `broadcast::TokenRefreshTask` for a session that no `RelayConnection`
/// owns, such as the one `pull` shares between the camera's broadcast and its
/// command subscription.
pub(crate) struct SessionTokenRefreshTask {
    _join_handle: AbortOnDrop,
}

impl SessionTokenRefreshTask {
    fn run(session: Arc<Session>, current: Arc<Mutex<String>>, url: String) -> Self {
        let join_handle = executor::spawn("ingest-gateway-token-refresh", async move {
            loop {
                executor::sleep(POLL_INTERVAL).await;
                let in_force = current.lock().await.clone();
                let token = match renew_temporary_app_token(&url, &in_force).await {
                    Ok(token) if token != in_force => token,
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(error = %format!("{error:#}"), "cannot renew the authorization token");
                        continue;
                    }
                };
                let Ok(app_id) = temporary_app_id(&token, unix_now()) else {
                    tracing::warn!("the temporary-apps service answered with an unusable token");
                    continue;
                };
                match session
                    .subscriber()
                    .refresh_authorization_token(app_id, &token)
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

#[cfg(test)]
mod tests {
    use auth_token::sign_token;

    use super::*;

    const URL: &str = "http://temporary-apps.invalid";

    fn token(app_id: &str) -> String {
        let claims = serde_json::json!({ "appId": app_id, "exp": unix_now() + 3600 });
        sign_token(&claims, "s").unwrap()
    }

    #[test]
    fn only_a_temporary_app_token_is_renewed_and_only_with_a_url() {
        // Arrange
        let renewal = TokenRenewal::new(Some(URL.to_string()));
        let without_url = TokenRenewal::new(None);

        // Act / Assert
        assert_eq!(renewal.url_for(&token("temp-a")).as_deref(), Some(URL));
        assert_eq!(renewal.url_for(&token("app-1")), None);
        assert_eq!(renewal.url_for("not-a-jwt"), None);
        assert_eq!(without_url.url_for(&token("temp-a")), None);
    }
}
