use std::sync::Arc;

use auth_token::{renew_temporary_app_token, temporary_app_id, unix_now};
use broadcast::{RelayConnection, TokenRefreshTask};
use moqt::Session;
use tokio::sync::Mutex;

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
    ) -> Option<TokenRefreshTask> {
        let url = self.url_for(token)?;
        Some(TokenRefreshTask::run_for_session(
            session,
            current,
            move |current| {
                let url = url.clone();
                async move { renew_temporary_app_token(&url, &current).await }
            },
        ))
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
