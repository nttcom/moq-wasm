use std::sync::Arc;

use async_trait::async_trait;
use moqt::{AuthorizationToken, TerminationErrorCode};

use crate::{
    config::AuthConfig,
    modules::{
        auth::{
            token_parameter::{TokenParameterError, extract_token},
            token_verifier::{TokenVerifier, VerifyError},
            verified_token::VerifiedToken,
            vts_token_verifier::VtsTokenVerifier,
        },
        domain::session_peer::SessionPeer,
    },
};

pub(crate) struct SessionAuthenticator {
    pub(crate) verifier: Arc<dyn TokenVerifier>,
    /// `RELAY_AUTH_DISABLED`: every client session is unrestricted whatever
    /// token it sends.
    pub(crate) disabled: bool,
}

/// Rejects every token, so the inter-relay endpoint admits no relay.
struct AuthenticationDisabled;

#[async_trait]
impl TokenVerifier for AuthenticationDisabled {
    async fn verify(&self, _token: &str) -> Result<VerifiedToken, VerifyError> {
        Err(VerifyError::Unauthorized(
            "authentication is disabled".to_string(),
        ))
    }
}

#[derive(Debug)]
pub(crate) struct Rejected {
    pub(crate) code: TerminationErrorCode,
    pub(crate) reason: String,
}

impl SessionAuthenticator {
    /// `None` disables authentication.
    pub(crate) fn from_config(auth: Option<&AuthConfig>) -> anyhow::Result<Self> {
        let Some(auth) = auth else {
            return Ok(Self {
                verifier: Arc::new(AuthenticationDisabled),
                disabled: true,
            });
        };
        Ok(Self {
            verifier: Arc::new(VtsTokenVerifier::new(
                auth.verify_url.clone(),
                auth.claim_policy,
            )?),
            disabled: false,
        })
    }

    pub(crate) async fn authenticate(
        &self,
        authorization_tokens: &[AuthorizationToken],
        accepted_peer: &SessionPeer,
    ) -> Result<VerifiedToken, Rejected> {
        let relay_endpoint = matches!(accepted_peer, SessionPeer::Relay);
        if self.disabled && !relay_endpoint {
            return Ok(VerifiedToken::unrestricted());
        }
        let token = match extract_token(authorization_tokens) {
            Ok(token) => token,
            Err(TokenParameterError::Missing) if !relay_endpoint => {
                return Ok(VerifiedToken::anonymous());
            }
            Err(error) => {
                return Err(Rejected {
                    code: TerminationErrorCode::Unauthorized,
                    reason: error.to_string(),
                });
            }
        };
        let verified = self
            .verifier
            .verify(&token)
            .await
            .map_err(|error| match error {
                VerifyError::Unauthorized(reason) => Rejected {
                    code: TerminationErrorCode::Unauthorized,
                    reason,
                },
                VerifyError::Unavailable(source) => {
                    tracing::error!(error = %source, "token verification unavailable");
                    Rejected {
                        code: TerminationErrorCode::InternalError,
                        reason: "token verification unavailable".to_string(),
                    }
                }
            })?;
        if verified.is_relay != relay_endpoint {
            let reason = if verified.is_relay {
                "relay token presented on the client endpoint"
            } else {
                "client token presented on the inter-relay endpoint"
            };
            return Err(Rejected {
                code: TerminationErrorCode::Unauthorized,
                reason: reason.to_string(),
            });
        }
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use moqt::{AuthorizationToken, TerminationErrorCode};

    use super::SessionAuthenticator;
    use crate::modules::{
        auth::{
            test_support::{StubOutcome, StubVerifier, app_token, relay_token},
            verified_token::VerifiedToken,
        },
        domain::session_peer::SessionPeer,
    };

    fn authenticator(outcome: StubOutcome) -> SessionAuthenticator {
        SessionAuthenticator {
            verifier: Arc::new(StubVerifier(outcome)),
            disabled: false,
        }
    }

    fn jwt_tokens() -> Vec<AuthorizationToken> {
        vec![AuthorizationToken::use_value_utf8("jwt")]
    }

    #[tokio::test]
    async fn missing_token_on_client_endpoint_is_anonymous() {
        // Arrange
        let authenticator = authenticator(StubOutcome::Verified(app_token(Some(""), None)));

        // Act
        let token = authenticator
            .authenticate(&[], &SessionPeer::Client)
            .await
            .unwrap();

        // Assert
        assert_eq!(token, VerifiedToken::anonymous());
    }

    #[tokio::test]
    async fn disabled_authentication_ignores_the_client_token() {
        // Arrange
        let authenticator = SessionAuthenticator::from_config(None).unwrap();

        // Act
        let with_token = authenticator
            .authenticate(&jwt_tokens(), &SessionPeer::Client)
            .await
            .unwrap();
        let without_token = authenticator
            .authenticate(&[], &SessionPeer::Client)
            .await
            .unwrap();

        // Assert
        assert_eq!(with_token, VerifiedToken::unrestricted());
        assert_eq!(without_token, VerifiedToken::unrestricted());
    }

    #[tokio::test]
    async fn disabled_authentication_admits_no_relay() {
        // Arrange
        let authenticator = SessionAuthenticator::from_config(None).unwrap();

        // Act
        let rejected = authenticator
            .authenticate(&jwt_tokens(), &SessionPeer::Relay)
            .await
            .unwrap_err();

        // Assert
        assert_eq!(rejected.code, TerminationErrorCode::Unauthorized);
    }

    #[tokio::test]
    async fn missing_token_on_inter_relay_endpoint_is_unauthorized() {
        // Arrange
        let authenticator = authenticator(StubOutcome::Verified(app_token(Some(""), None)));

        // Act
        let rejected = authenticator
            .authenticate(&[], &SessionPeer::Relay)
            .await
            .unwrap_err();

        // Assert
        assert_eq!(rejected.code, TerminationErrorCode::Unauthorized);
    }

    #[tokio::test]
    async fn rejected_token_is_unauthorized_with_the_vts_reason() {
        // Arrange
        let authenticator = authenticator(StubOutcome::Unauthorized);

        // Act
        let rejected = authenticator
            .authenticate(&jwt_tokens(), &SessionPeer::Client)
            .await
            .unwrap_err();

        // Assert
        assert_eq!(rejected.code, TerminationErrorCode::Unauthorized);
        assert_eq!(rejected.reason, "invalid_signature");
    }

    #[tokio::test]
    async fn unavailable_verifier_is_an_internal_error() {
        // Arrange
        let authenticator = authenticator(StubOutcome::Unavailable);

        // Act
        let rejected = authenticator
            .authenticate(&jwt_tokens(), &SessionPeer::Client)
            .await
            .unwrap_err();

        // Assert
        assert_eq!(rejected.code, TerminationErrorCode::InternalError);
    }

    #[tokio::test]
    async fn relay_token_on_client_endpoint_is_unauthorized() {
        // Arrange
        let authenticator = authenticator(StubOutcome::Verified(relay_token()));

        // Act
        let rejected = authenticator
            .authenticate(&jwt_tokens(), &SessionPeer::Client)
            .await
            .unwrap_err();

        // Assert
        assert_eq!(rejected.code, TerminationErrorCode::Unauthorized);
    }

    #[tokio::test]
    async fn client_token_on_inter_relay_endpoint_is_unauthorized() {
        // Arrange
        let authenticator = authenticator(StubOutcome::Verified(app_token(Some(""), None)));

        // Act
        let rejected = authenticator
            .authenticate(&jwt_tokens(), &SessionPeer::Relay)
            .await
            .unwrap_err();

        // Assert
        assert_eq!(rejected.code, TerminationErrorCode::Unauthorized);
    }

    #[tokio::test]
    async fn matching_token_and_endpoint_returns_the_claims() {
        // Arrange
        let authenticator = authenticator(StubOutcome::Verified(app_token(Some(""), None)));

        // Act
        let token = authenticator
            .authenticate(&jwt_tokens(), &SessionPeer::Client)
            .await
            .unwrap();

        // Assert
        assert_eq!(token, app_token(Some(""), None));
    }
}
