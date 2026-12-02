use std::sync::Arc;

use anyhow::{Context, Result};
use moqt::{CertificateVerification, ClientConfig, TokenKeeper, client::Session};

use crate::token_renewal::TokenRenewal;

/// The relay that streams and cameras publish to.
#[derive(Clone, Debug)]
pub(crate) struct RelayTarget {
    pub(crate) url: String,
    pub(crate) auth_token: Option<String>,
    pub(crate) verify_certificate: bool,
    pub(crate) token_renewal: TokenRenewal,
}

/// A relay session, with the keeper renewing its token while it lives.
pub(crate) struct RelaySession {
    pub(crate) session: Arc<Session>,
    _token_keeper: Option<TokenKeeper>,
}

impl RelayTarget {
    /// Connects presenting `token`, or `--auth-token` without one, and keeps
    /// the token fresh when `TokenRenewal` renews it.
    pub(crate) async fn connect(&self, token: Option<String>) -> Result<RelaySession> {
        let token = token.or_else(|| self.auth_token.clone());
        let config = ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                self.verify_certificate,
            ),
            authorization_token: token.clone().map(Into::into),
            ..ClientConfig::default()
        };
        let session = Session::connect(&self.url, &config)
            .await
            .context("connect to relay")?;
        let token_keeper = token
            .as_deref()
            .and_then(|token| self.token_renewal.refresh_for(token))
            .map(|refresh| session.keep_token_fresh(refresh))
            .transpose()?;
        Ok(RelaySession {
            session: Arc::new(session),
            _token_keeper: token_keeper,
        })
    }
}

#[cfg(test)]
mod tests {
    use moqt::AuthorizationToken;

    use super::*;
    use crate::test_support::{TEST_TIMEOUT, TestRelay};

    fn token_values(tokens: &[AuthorizationToken]) -> Vec<&[u8]> {
        tokens
            .iter()
            .filter_map(|token| match token {
                AuthorizationToken::UseValue { token_value, .. } => Some(token_value.as_ref()),
                _ => None,
            })
            .collect()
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
        let _session = target.connect(Some("stream".to_string())).await.unwrap();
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
        let _session = target.connect(None).await.unwrap();
        let tokens = tokio::time::timeout(TEST_TIMEOUT, &mut relay.authorization_tokens)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(token_values(&tokens), [b"flag".as_slice()]);
    }
}
