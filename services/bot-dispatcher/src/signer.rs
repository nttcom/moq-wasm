use std::time::Duration;

use anyhow::{Context, Result, ensure};
use app_registry::{RegistryStore, temporary_signing_secret};
use auth_token::{Claims, sign_token};

/// A token already issued stays valid after a stop until it expires, so the
/// lifetime bounds how long a stopped bot can still use its token.
const BOT_TOKEN_LIFETIME: Duration = Duration::from_secs(15 * 60);

pub(crate) struct BotTokenSigner {
    registry: RegistryStore,
    temporary_app_secret: Option<String>,
}

impl BotTokenSigner {
    pub(crate) fn new(registry: RegistryStore, temporary_app_secret: Option<String>) -> Self {
        Self {
            registry,
            temporary_app_secret,
        }
    }

    pub(crate) async fn sign(
        &self,
        app_id: &str,
        namespace_prefix: &str,
        bot_type: &str,
        now: u64,
    ) -> Result<String> {
        let room = namespace_prefix
            .strip_prefix(app_id)
            .and_then(|rest| rest.strip_prefix('/'))
            .with_context(|| format!("{namespace_prefix} is not a room of {app_id}"))?;
        let claims = Claims::issued(
            app_id.to_string(),
            Some(format!("{room}/bots/{bot_type}")),
            Some(room.to_string()),
            now,
            BOT_TOKEN_LIFETIME,
        );
        if let Some(signing) =
            temporary_signing_secret(app_id, self.temporary_app_secret.as_deref())
        {
            return sign_token(&claims, signing?.secret);
        }
        let apps = self.registry.load_skipping_invalid().await?;
        let signing = apps.signing_secret(app_id, None)?;
        ensure!(!signing.is_relay, "{app_id} is a relay");
        sign_token(&claims, signing.secret)
    }
}

#[cfg(test)]
mod tests {
    use app_registry::testing::TemporaryRegistryFile;
    use auth_token::{decode_unverified_payload, verify_signature};
    use serde_json::json;

    use super::*;

    fn signer(file: &TemporaryRegistryFile) -> BotTokenSigner {
        file.put(&json!([
            { "appId": "app", "secret": "app-secret", "isRelay": false },
            { "appId": "relay", "secret": "relay-secret", "isRelay": true },
        ]));
        BotTokenSigner::new(file.store(), Some("temporary-secret".into()))
    }

    #[tokio::test]
    async fn a_bot_subscribes_to_its_room_and_publishes_only_its_presence() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        let signer = signer(&file);

        // Act
        let token = signer
            .sign("app", "app/room/a", "recorder", 100)
            .await
            .unwrap();

        // Assert
        verify_signature(&token, "app-secret").unwrap();
        let payload = decode_unverified_payload(&token).unwrap();
        assert_eq!(payload["subscribe"], "room/a");
        assert_eq!(payload["publish"], "room/a/bots/recorder");
        assert_eq!(payload["exp"], 1000);
    }

    #[tokio::test]
    async fn a_temporary_app_is_signed_with_the_temporary_secret() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        let signer = signer(&file);

        // Act
        let token = signer
            .sign("temp-1", "temp-1/room", "chat", 100)
            .await
            .unwrap();

        // Assert
        verify_signature(&token, "temporary-secret").unwrap();
    }

    #[tokio::test]
    async fn a_temporary_app_is_signed_without_loading_the_registry() {
        // Arrange: the registry does not parse, so any load fails
        let file = TemporaryRegistryFile::new();
        file.write("not json");
        let signer = BotTokenSigner::new(file.store(), Some("temporary-secret".into()));

        // Act
        let token = signer
            .sign("temp-1", "temp-1/room", "chat", 100)
            .await
            .unwrap();

        // Assert
        verify_signature(&token, "temporary-secret").unwrap();
    }

    #[tokio::test]
    async fn a_temporary_app_without_the_temporary_secret_is_refused_even_when_registered() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        file.put(&json!([
            { "appId": "temp-1", "secret": "registered-temporary-secret", "isRelay": false },
        ]));
        let signer = BotTokenSigner::new(file.store(), None);

        // Act / Assert
        assert!(
            signer
                .sign("temp-1", "temp-1/room", "chat", 100)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_unknown_app_a_relay_or_a_room_of_another_app_is_refused() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        let signer = signer(&file);

        // Act / Assert
        assert!(
            signer
                .sign("other", "other/room", "chat", 100)
                .await
                .is_err()
        );
        assert!(
            signer
                .sign("relay", "relay/room", "chat", 100)
                .await
                .is_err()
        );
        assert!(signer.sign("app", "apple/room", "chat", 100).await.is_err());
        assert!(signer.sign("app", "app", "chat", 100).await.is_err());
    }
}
