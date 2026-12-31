use std::sync::Arc;

use anyhow::Result;
use auth_token::{renew_temporary_app_token, temporary_app_id, unix_now};
use moqt::{
    CertificateVerification, ClientConfig, RefreshToken, TokenKeeper,
    client::{ConnectError, Session},
};

#[derive(Clone, Debug)]
pub(crate) struct RelayTarget {
    pub(crate) url: String,
    pub(crate) auth_token: Option<String>,
    pub(crate) verify_certificate: bool,
    pub(crate) temporary_apps_url: Option<String>,
}

pub(crate) struct RelaySession {
    pub(crate) session: Arc<Session>,
    _token_keeper: Option<TokenKeeper>,
}

/// Why a stream did not publish through the relay.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PublishError {
    /// The relay refused the stream's token at CLIENT_SETUP or its namespace
    /// at PUBLISH_NAMESPACE, so it refuses the same stream again.
    #[error(transparent)]
    Refused(anyhow::Error),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

pub(crate) enum SessionToken {
    /// `--auth-token`, or none when it is unset.
    Default,
    /// A JWT the stream carried in place of `--auth-token`.
    Carried(String),
    Signed {
        token: String,
        refresh: RefreshToken,
    },
}

impl RelayTarget {
    pub(crate) async fn connect(&self, token: SessionToken) -> Result<RelaySession, PublishError> {
        let (token, refresh) = match token {
            SessionToken::Default => (self.auth_token.clone(), None),
            SessionToken::Carried(token) => (Some(token), None),
            SessionToken::Signed { token, refresh } => (Some(token), Some(refresh)),
        };
        let config = ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                self.verify_certificate,
            ),
            authorization_token: token.clone().map(Into::into),
            implementation: concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"))
                .to_string(),
            ..ClientConfig::default()
        };
        let session = Session::connect(&self.url, &config)
            .await
            .map_err(|error| match error {
                ConnectError::Unauthorized(error) => {
                    PublishError::Refused(error.context("connect to relay"))
                }
                error => {
                    PublishError::Failed(anyhow::Error::from(error).context("connect to relay"))
                }
            })?;
        let token_keeper = token
            .as_deref()
            .and_then(|token| refresh.or_else(|| self.refresh_for(token)))
            .map(|refresh| session.keep_token_fresh(refresh, auth_token::token_claims_reader()))
            .transpose()?;
        Ok(RelaySession {
            session: Arc::new(session),
            _token_keeper: token_keeper,
        })
    }

    fn refresh_for(&self, token: &str) -> Option<RefreshToken> {
        let url = self.renewal_url(token)?.to_string();
        Some(RefreshToken::new(move |current| {
            let url = url.clone();
            async move { renew_temporary_app_token(&url, &current).await }
        }))
    }

    fn renewal_url(&self, token: &str) -> Option<&str> {
        temporary_app_id(token, unix_now()).ok()?;
        self.temporary_apps_url.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use auth_token::sign_token;

    use super::*;
    use crate::test_support::{TEST_TIMEOUT, TestRelay, token_values};

    const TEMPORARY_APPS_URL: &str = "http://temporary-apps.invalid";

    fn token(app_id: &str) -> String {
        let claims = serde_json::json!({ "appId": app_id, "exp": unix_now() + 3600 });
        sign_token(&claims, "s").unwrap()
    }

    #[test]
    fn only_a_temporary_app_token_is_renewed_and_only_with_a_url() {
        // Arrange
        let target = |temporary_apps_url: Option<&str>| RelayTarget {
            url: String::new(),
            auth_token: None,
            verify_certificate: false,
            temporary_apps_url: temporary_apps_url.map(str::to_string),
        };
        let renewing = target(Some(TEMPORARY_APPS_URL));

        // Act / Assert
        assert_eq!(
            renewing.renewal_url(&token("temp-a")),
            Some(TEMPORARY_APPS_URL)
        );
        assert_eq!(renewing.renewal_url(&token("app-1")), None);
        assert_eq!(renewing.renewal_url("not-a-jwt"), None);
        assert_eq!(target(None).renewal_url(&token("temp-a")), None);
    }

    #[tokio::test]
    async fn the_stream_s_token_replaces_the_auth_token_in_client_setup() {
        // Arrange
        let mut relay = TestRelay::spawn("stream-token");
        let target = RelayTarget {
            auth_token: Some("flag".to_string()),
            ..relay.target()
        };

        // Act
        let _session = target
            .connect(SessionToken::Carried("stream".to_string()))
            .await
            .unwrap();
        let tokens = tokio::time::timeout(TEST_TIMEOUT, &mut relay.authorization_tokens)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(token_values(&tokens), [b"stream".as_slice()]);
    }

    #[tokio::test]
    async fn without_a_stream_token_client_setup_carries_the_auth_token() {
        // Arrange
        let mut relay = TestRelay::spawn("flag-token");
        let target = RelayTarget {
            auth_token: Some("flag".to_string()),
            ..relay.target()
        };

        // Act
        let _session = target.connect(SessionToken::Default).await.unwrap();
        let tokens = tokio::time::timeout(TEST_TIMEOUT, &mut relay.authorization_tokens)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(token_values(&tokens), [b"flag".as_slice()]);
    }
}
