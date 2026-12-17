use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use auth_token::{decode_unverified_claims, renew_temporary_app_token, temporary_app_id, unix_now};
use moqt::{
    CertificateVerification, ClientConfig, RefreshToken, TokenClaims, TokenClaimsReader,
    TokenKeeper, client::Session,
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

impl RelayTarget {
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
            .and_then(|token| self.refresh_for(token))
            .map(|refresh| {
                session.keep_token_fresh(refresh, TokenClaimsReader::new(read_token_claims))
            })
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

fn read_token_claims(token: &str) -> Option<TokenClaims> {
    decode_unverified_claims(token).map(|claims| TokenClaims {
        app_id: claims.app_id,
        expires_at: claims.exp.map(Duration::from_secs),
    })
}

#[cfg(test)]
mod tests {
    use auth_token::sign_token;
    use moqt::AuthorizationToken;

    use super::*;
    use crate::test_support::{TEST_TIMEOUT, TestRelay};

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
