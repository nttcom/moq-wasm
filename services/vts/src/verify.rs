use app_registry::temporary_signing_secret;
use auth_token::{SignatureError, decode_unverified_payload, verify_signature};
use serde_json::{Map, Value};

use crate::registry::Registry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RejectReason {
    MalformedToken,
    UnknownApp,
    InvalidSignature,
}

impl From<SignatureError> for RejectReason {
    fn from(error: SignatureError) -> Self {
        match error {
            SignatureError::MalformedToken => Self::MalformedToken,
            _ => Self::InvalidSignature,
        }
    }
}

impl RejectReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::MalformedToken => "malformed_token",
            Self::UnknownApp => "unknown_app",
            Self::InvalidSignature => "invalid_signature",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VerifiedToken {
    pub(crate) app_id: String,
    pub(crate) is_relay: bool,
    pub(crate) claims: Map<String, Value>,
}

pub(crate) async fn verify_token(
    token: &str,
    registry: &Registry,
    temporary_secret: Option<&str>,
) -> Result<VerifiedToken, RejectReason> {
    let claims = decode_unverified_payload(token).ok_or(RejectReason::MalformedToken)?;
    let app_id = claims
        .get("appId")
        .and_then(Value::as_str)
        .filter(|app_id| !app_id.is_empty())
        .ok_or(RejectReason::MalformedToken)?;
    let apps;
    let signing = match temporary_signing_secret(app_id, temporary_secret) {
        Some(signing) => signing.map_err(|_| RejectReason::UnknownApp)?,
        None => {
            apps = registry.current().await;
            apps.signing_secret(app_id, None)
                .map_err(|_| RejectReason::UnknownApp)?
        }
    };
    verify_signature(token, signing.secret)?;
    Ok(VerifiedToken {
        app_id: app_id.to_owned(),
        is_relay: signing.is_relay,
        claims,
    })
}

#[cfg(test)]
mod tests {
    use app_registry::testing::TemporaryRegistryFile;
    use serde_json::json;

    use super::*;
    use crate::test_support::{
        APP_ID, APP_SECRET, NOW, RELAY_ID, RELAY_SECRET, TEMPORARY_APP_ID, TEMPORARY_SECRET,
        app_claims, temporary_app_claims, test_apps_json, token,
    };

    async fn test_registry(apps: &str) -> (Registry, TemporaryRegistryFile) {
        let file = TemporaryRegistryFile::new();
        file.write(apps);
        let registry = Registry::load(file.store()).await.unwrap();
        (registry, file)
    }

    #[tokio::test]
    async fn valid_token_yields_the_app_id_the_relay_flag_and_the_raw_claims() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let mut claims = app_claims();
        claims["publish"] = json!("site1/cam1");
        let signed = token(&claims, APP_SECRET);

        // Act
        let verified = verify_token(&signed, &registry, None).await.unwrap();

        // Assert
        assert_eq!(
            verified,
            VerifiedToken {
                app_id: APP_ID.into(),
                is_relay: false,
                claims: claims.as_object().unwrap().clone(),
            }
        );
    }

    #[tokio::test]
    async fn relay_app_is_flagged_as_relay() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let signed = token(
            &json!({ "appId": RELAY_ID, "publish": "", "subscribe": "", "iat": NOW, "exp": NOW + 60 }),
            RELAY_SECRET,
        );

        // Act
        let verified = verify_token(&signed, &registry, None).await.unwrap();

        // Assert
        assert!(verified.is_relay);
    }

    #[tokio::test]
    async fn time_claims_are_passed_through_not_judged() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let mut claims = app_claims();
        claims["iat"] = json!(NOW - 7200);
        claims["exp"] = json!(NOW - 7200 + 60);
        let expired = token(&claims, APP_SECRET);

        // Act
        let verified = verify_token(&expired, &registry, None).await.unwrap();

        // Assert
        assert_eq!(verified.claims["exp"], json!(NOW - 7200 + 60));
    }

    #[tokio::test]
    async fn token_that_is_not_a_jwt_is_malformed() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;

        // Act / Assert
        assert_eq!(
            verify_token("not-a-jwt", &registry, None).await,
            Err(RejectReason::MalformedToken)
        );
    }

    #[tokio::test]
    async fn token_without_app_id_is_malformed() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let signed = token(
            &json!({ "publish": "", "iat": NOW, "exp": NOW + 60 }),
            APP_SECRET,
        );

        // Act / Assert
        assert_eq!(
            verify_token(&signed, &registry, None).await,
            Err(RejectReason::MalformedToken)
        );
    }

    #[tokio::test]
    async fn unknown_app_id_is_rejected_before_the_signature_is_checked() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let mut claims = app_claims();
        claims["appId"] = json!("NOBODY");
        let signed = token(&claims, "any-secret");

        // Act / Assert
        assert_eq!(
            verify_token(&signed, &registry, None).await,
            Err(RejectReason::UnknownApp)
        );
    }

    #[tokio::test]
    async fn token_signed_with_another_secret_is_rejected() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let signed = token(&app_claims(), "wrong-secret");

        // Act / Assert
        assert_eq!(
            verify_token(&signed, &registry, None).await,
            Err(RejectReason::InvalidSignature)
        );
    }

    #[tokio::test]
    async fn unsigned_token_is_rejected() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let signed = token(&app_claims(), APP_SECRET);
        let signing_input = signed.rsplit_once('.').unwrap().0;
        let unsigned = format!("{signing_input}.");

        // Act / Assert
        assert_eq!(
            verify_token(&unsigned, &registry, None).await,
            Err(RejectReason::InvalidSignature)
        );
    }

    #[tokio::test]
    async fn temporary_app_is_verified_with_the_temporary_secret_as_a_client() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let claims = temporary_app_claims();
        let signed = token(&claims, TEMPORARY_SECRET);

        // Act
        let verified = verify_token(&signed, &registry, Some(TEMPORARY_SECRET))
            .await
            .unwrap();

        // Assert
        assert_eq!(
            verified,
            VerifiedToken {
                app_id: TEMPORARY_APP_ID.into(),
                is_relay: false,
                claims: claims.as_object().unwrap().clone(),
            }
        );
    }

    #[tokio::test]
    async fn temporary_app_signed_with_another_secret_is_rejected() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let signed = token(&temporary_app_claims(), "wrong-secret");

        // Act / Assert
        assert_eq!(
            verify_token(&signed, &registry, Some(TEMPORARY_SECRET)).await,
            Err(RejectReason::InvalidSignature)
        );
    }

    #[tokio::test]
    async fn temporary_app_is_unknown_without_the_temporary_secret() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let signed = token(&temporary_app_claims(), TEMPORARY_SECRET);

        // Act / Assert
        assert_eq!(
            verify_token(&signed, &registry, None).await,
            Err(RejectReason::UnknownApp)
        );
    }

    #[tokio::test]
    async fn temporary_app_is_unknown_without_the_temporary_secret_even_when_registered() {
        // Arrange
        let apps = json!([
            { "appId": TEMPORARY_APP_ID, "secret": "registered-temporary-secret", "isRelay": false },
        ])
        .to_string();
        let (registry, _file) = test_registry(&apps).await;
        let signed = token(&temporary_app_claims(), "registered-temporary-secret");

        // Act / Assert
        assert_eq!(
            verify_token(&signed, &registry, None).await,
            Err(RejectReason::UnknownApp)
        );
    }

    #[tokio::test]
    async fn registered_app_is_not_verified_with_the_temporary_secret() {
        // Arrange
        let (registry, _file) = test_registry(&test_apps_json()).await;
        let signed = token(&app_claims(), TEMPORARY_SECRET);

        // Act / Assert
        assert_eq!(
            verify_token(&signed, &registry, Some(TEMPORARY_SECRET)).await,
            Err(RejectReason::InvalidSignature)
        );
    }

    #[tokio::test]
    async fn temporary_app_token_is_verified_without_a_registry_read() {
        // Arrange
        let (registry, file) = test_registry(&test_apps_json()).await;
        file.write(
            &json!([{ "appId": APP_ID, "secret": "rotated-secret", "isRelay": false }]).to_string(),
        );
        let signed = token(&temporary_app_claims(), TEMPORARY_SECRET);

        // Act
        let verified = verify_token(&signed, &registry, Some(TEMPORARY_SECRET)).await;

        // Assert
        assert!(verified.is_ok());
        assert_eq!(
            registry.last_loaded().get(APP_ID).unwrap().secret,
            APP_SECRET
        );
    }

    #[tokio::test]
    async fn malformed_token_is_rejected_without_a_registry_read() {
        // Arrange
        let (registry, file) = test_registry(&test_apps_json()).await;
        file.write(
            &json!([{ "appId": APP_ID, "secret": "rotated-secret", "isRelay": false }]).to_string(),
        );

        // Act
        let rejected = verify_token("not-a-jwt", &registry, Some(TEMPORARY_SECRET)).await;

        // Assert
        assert_eq!(rejected, Err(RejectReason::MalformedToken));
        assert_eq!(
            registry.last_loaded().get(APP_ID).unwrap().secret,
            APP_SECRET
        );
    }

    #[tokio::test]
    async fn registered_app_token_reads_the_registry_on_every_call() {
        // Arrange
        let (registry, file) = test_registry(&test_apps_json()).await;
        file.write(
            &json!([{ "appId": APP_ID, "secret": "rotated-secret", "isRelay": false }]).to_string(),
        );
        let signed = token(&app_claims(), "rotated-secret");

        // Act
        let verified = verify_token(&signed, &registry, Some(TEMPORARY_SECRET)).await;

        // Assert
        assert!(verified.is_ok());
    }
}
