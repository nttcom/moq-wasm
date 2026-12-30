use std::{fmt, iter, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use app_registry::{App, Apps, RegistryStore, StreamKey};
use auth_token::{Claims, sign_token, unix_now};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use moqt::RefreshToken;
use tokio::{sync::Mutex, time::Instant};

use crate::{listen::namespace::split_namespace, relay_target::SessionToken};

/// Caps, with `REGISTRY_CACHE_TTL`, how long a deleted key keeps publishing:
/// the relay closes the session at the token's `exp`.
const STREAM_KEY_TOKEN_LIFETIME: Duration = Duration::from_secs(10 * 60);
const REGISTRY_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
pub(crate) enum Credential {
    /// Falls back to `--auth-token`, or publishes tokenless.
    None,
    /// A JWT that replaces `--auth-token`.
    Token(String),
    StreamKey {
        key_id: String,
        secret: KeySecret,
    },
    /// Starts with `sk_` but is malformed; holds no text, since a mistyped key
    /// may carry its secret.
    MalformedStreamKey,
}

#[derive(PartialEq)]
pub(crate) enum KeySecret {
    Presented(String),
    /// Proven by the SRT handshake, which uses the secret as the passphrase.
    Passphrase,
}

impl fmt::Debug for KeySecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Presented(_) => formatter.write_str("Presented(..)"),
            Self::Passphrase => formatter.write_str("Passphrase"),
        }
    }
}

pub(crate) struct Admission {
    pub(crate) namespace: Vec<String>,
    pub(crate) token: SessionToken,
    pub(crate) passphrase: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("a stream key needs RTMPS; plaintext RTMP would expose its secret")]
    Plaintext,
    #[error("stream keys need the app registry, which is not configured")]
    NoRegistry,
    #[error("the stream key is malformed")]
    MalformedKey,
    #[error("the stream key does not exist")]
    UnknownKey,
    #[error("the stream key secret is wrong")]
    WrongSecret,
    #[error("the app registry cannot be read: {0:#}")]
    Unavailable(anyhow::Error),
}

/// The app registry stream keys are looked up in, read at most once per
/// `REGISTRY_CACHE_TTL` by one caller while the others wait; without one
/// every stream key is refused.
#[derive(Clone, Default)]
pub(crate) struct StreamKeys(Option<Arc<CachedRegistry>>);

struct CachedRegistry {
    store: RegistryStore,
    snapshot: Mutex<Option<(Instant, Arc<Apps>)>>,
}

impl StreamKeys {
    pub(crate) fn new(store: RegistryStore) -> Self {
        Self(Some(Arc::new(CachedRegistry {
            store,
            snapshot: Mutex::default(),
        })))
    }

    async fn apps(&self) -> Result<Arc<Apps>, Refusal> {
        let registry = self.0.as_ref().ok_or(Refusal::NoRegistry)?;
        let mut snapshot = registry.snapshot.lock().await;
        if let Some((read_at, apps)) = snapshot.as_ref()
            && read_at.elapsed() < REGISTRY_CACHE_TTL
        {
            return Ok(apps.clone());
        }
        let apps = registry.store.load_skipping_invalid().await;
        let apps = Arc::new(apps.map_err(Refusal::Unavailable)?);
        *snapshot = Some((Instant::now(), apps.clone()));
        Ok(apps)
    }
}

impl Credential {
    pub(crate) fn stream_key_id(&self) -> Option<&str> {
        match self {
            Self::StreamKey { key_id, .. } => Some(key_id),
            Self::None | Self::Token(_) | Self::MalformedStreamKey => None,
        }
    }

    /// A stream key ignores `namespace` and publishes to `<appId>/<key namespace>`
    /// with a token the gateway signs and refreshes.
    pub(crate) async fn admit(
        self,
        namespace: Vec<String>,
        keys: &StreamKeys,
    ) -> Result<Admission, Refusal> {
        let (key_id, secret) = match self {
            Self::None => {
                return Ok(Admission {
                    namespace,
                    token: SessionToken::Default,
                    passphrase: None,
                });
            }
            Self::Token(token) => {
                return Ok(Admission {
                    namespace,
                    token: SessionToken::Carried(token),
                    passphrase: None,
                });
            }
            Self::MalformedStreamKey => return Err(Refusal::MalformedKey),
            Self::StreamKey { key_id, secret } => (key_id, secret),
        };
        let apps = keys.apps().await?;
        let (app, key) = apps.stream_key(&key_id).ok_or(Refusal::UnknownKey)?;
        let passphrase = match secret {
            KeySecret::Presented(secret) => {
                verify_slices_are_equal(secret.as_bytes(), key.secret.as_bytes())
                    .map_err(|_| Refusal::WrongSecret)?;
                None
            }
            KeySecret::Passphrase => Some(key.secret.clone()),
        };
        let token = sign(app, key).map_err(Refusal::Unavailable)?;
        let keys = keys.clone();
        let refresh = RefreshToken::new(move |_| resign(keys.clone(), key_id.clone()));
        Ok(Admission {
            namespace: iter::once(app.app_id.clone())
                .chain(split_namespace(&key.namespace))
                .collect(),
            token: SessionToken::Signed { token, refresh },
            passphrase,
        })
    }
}

/// Re-reads the registry on each refresh so a rotated app secret signs and a
/// deleted key fails.
async fn resign(keys: StreamKeys, key_id: String) -> Result<String> {
    let apps = keys.apps().await?;
    let (app, key) = apps
        .stream_key(&key_id)
        .context("the stream key was deleted")?;
    sign(app, key)
}

fn sign(app: &App, key: &StreamKey) -> Result<String> {
    let claims = Claims::issued(
        app.app_id.clone(),
        Some(key.namespace.clone()),
        None,
        unix_now(),
        STREAM_KEY_TOKEN_LIFETIME,
    );
    sign_token(&claims, &app.secret)
}

#[cfg(test)]
mod tests {
    use app_registry::testing::TemporaryRegistryFile;
    use auth_token::{decode_unverified_claims, verify_signature};

    use super::*;
    use crate::test_support::{KEY_ID, KEY_NAMESPACE, KEY_SECRET, keyed_registry, registry_json};

    fn presented(secret: &str) -> Credential {
        Credential::StreamKey {
            key_id: KEY_ID.to_string(),
            secret: KeySecret::Presented(secret.to_string()),
        }
    }

    fn signed_token(admission: &Admission) -> &str {
        match &admission.token {
            SessionToken::Signed { token, .. } => token,
            _ => panic!("a stream key admission carries a signed token"),
        }
    }

    #[tokio::test]
    async fn a_stream_key_publishes_to_its_namespace_with_a_token_of_its_app() {
        // Arrange
        let (_file, keys) = keyed_registry("app-secret");

        // Act
        let admission = presented(KEY_SECRET)
            .admit(vec!["live".to_string()], &keys)
            .await
            .unwrap();

        // Assert
        assert_eq!(admission.namespace, ["app-1", "cameras", "front"]);
        assert_eq!(admission.passphrase, None);
        let token = signed_token(&admission);
        verify_signature(token, "app-secret").unwrap();
        let claims = decode_unverified_claims(token).unwrap();
        assert_eq!(claims.app_id, "app-1");
        assert_eq!(claims.publish.as_deref(), Some(KEY_NAMESPACE));
        assert_eq!(claims.subscribe, None);
        assert_eq!(
            claims.exp.unwrap() - claims.iat.unwrap(),
            STREAM_KEY_TOKEN_LIFETIME.as_secs()
        );
    }

    #[tokio::test]
    async fn an_srt_caller_must_encrypt_with_the_key_secret() {
        // Arrange
        let (_file, keys) = keyed_registry("app-secret");
        let credential = Credential::StreamKey {
            key_id: KEY_ID.to_string(),
            secret: KeySecret::Passphrase,
        };

        // Act
        let admission = credential.admit(Vec::new(), &keys).await.unwrap();

        // Assert
        assert_eq!(admission.passphrase.as_deref(), Some(KEY_SECRET));
        assert_eq!(admission.namespace, ["app-1", "cameras", "front"]);
    }

    #[tokio::test]
    async fn a_wrong_secret_or_unknown_key_is_refused() {
        // Arrange
        let (_file, keys) = keyed_registry("app-secret");
        let unknown = Credential::StreamKey {
            key_id: "sk_ffffffffffffffffffffffffffffffff".to_string(),
            secret: KeySecret::Passphrase,
        };
        let wrong_secrets = [
            "wrong-secret-of-32-characters-xx",
            &KEY_SECRET[..KEY_SECRET.len() - 1],
            "",
        ];

        // Act / Assert
        for secret in wrong_secrets {
            let refusal = presented(secret).admit(Vec::new(), &keys).await.err();
            assert!(
                matches!(refusal, Some(Refusal::WrongSecret)),
                "{secret:?}: {refusal:?}"
            );
        }
        let refusal = unknown.admit(Vec::new(), &keys).await.err();
        assert!(matches!(refusal, Some(Refusal::UnknownKey)), "{refusal:?}");
        let refusal = Credential::MalformedStreamKey
            .admit(Vec::new(), &keys)
            .await
            .err();
        assert!(
            matches!(refusal, Some(Refusal::MalformedKey)),
            "{refusal:?}"
        );
    }

    #[tokio::test]
    async fn without_a_registry_every_stream_key_is_refused() {
        // Act
        let refusal = presented(KEY_SECRET)
            .admit(Vec::new(), &StreamKeys::default())
            .await
            .err()
            .unwrap();

        // Assert
        assert!(matches!(refusal, Refusal::NoRegistry), "{refusal:?}");
    }

    #[tokio::test]
    async fn an_unreadable_registry_refuses_as_unavailable_with_its_cause() {
        // Arrange: a registry file that was never written
        let file = TemporaryRegistryFile::new();
        let keys = StreamKeys::new(file.store());
        let cause = file.store().load().await.unwrap_err();

        // Act
        let refusal = presented(KEY_SECRET)
            .admit(Vec::new(), &keys)
            .await
            .err()
            .unwrap();

        // Assert
        assert!(matches!(refusal, Refusal::Unavailable(_)), "{refusal:?}");
        assert!(
            refusal.to_string().contains(&format!("{cause:#}")),
            "{refusal}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_deleted_key_is_refused_once_the_cached_registry_expires() {
        // Arrange
        let (file, keys) = keyed_registry("app-secret");
        presented(KEY_SECRET)
            .admit(Vec::new(), &keys)
            .await
            .unwrap();
        file.put(&serde_json::json!([
            { "appId": "app-1", "secret": "app-secret", "isRelay": false },
        ]));

        // Act
        let cached = presented(KEY_SECRET).admit(Vec::new(), &keys).await;
        tokio::time::advance(REGISTRY_CACHE_TTL).await;
        let reread = presented(KEY_SECRET).admit(Vec::new(), &keys).await;

        // Assert
        assert!(cached.is_ok());
        assert!(matches!(reread, Err(Refusal::UnknownKey)));
    }

    #[tokio::test(start_paused = true)]
    async fn refused_attempts_within_the_cache_ttl_do_not_read_the_registry() {
        // Arrange: once read, the registry becomes unreadable
        let (file, keys) = keyed_registry("app-secret");
        let first = presented("wrong-secret").admit(Vec::new(), &keys).await;
        file.write("unreadable");

        // Act
        let cached = presented("wrong-secret").admit(Vec::new(), &keys).await;
        tokio::time::advance(REGISTRY_CACHE_TTL).await;
        let reread = presented("wrong-secret").admit(Vec::new(), &keys).await;

        // Assert
        assert!(matches!(first, Err(Refusal::WrongSecret)));
        assert!(matches!(cached, Err(Refusal::WrongSecret)));
        assert!(matches!(reread, Err(Refusal::Unavailable(_))));
    }

    #[tokio::test]
    async fn streams_without_a_stream_key_keep_their_namespace_and_token() {
        // Arrange
        let keys = StreamKeys::default();
        let namespace = vec!["anon".to_string(), "live".to_string()];

        // Act
        let none = Credential::None
            .admit(namespace.clone(), &keys)
            .await
            .unwrap();
        let carried = Credential::Token("jwt".to_string())
            .admit(namespace.clone(), &keys)
            .await
            .unwrap();

        // Assert
        assert_eq!(none.namespace, namespace);
        assert!(matches!(none.token, SessionToken::Default));
        assert_eq!(carried.namespace, namespace);
        assert!(matches!(carried.token, SessionToken::Carried(token) if token == "jwt"));
    }

    #[tokio::test]
    async fn the_next_token_is_signed_with_the_current_app_secret() {
        // Arrange
        let (file, keys) = keyed_registry("app-secret");
        file.put(&registry_json("rotated-secret"));

        // Act
        let token = resign(keys, KEY_ID.to_string()).await.unwrap();

        // Assert
        verify_signature(&token, "rotated-secret").unwrap();
    }

    #[tokio::test]
    async fn the_next_token_of_a_deleted_key_is_refused() {
        // Arrange
        let (file, keys) = keyed_registry("app-secret");
        file.put(&serde_json::json!([
            { "appId": "app-1", "secret": "app-secret", "isRelay": false },
        ]));

        // Act
        let error = resign(keys, KEY_ID.to_string()).await.unwrap_err();

        // Assert
        assert!(error.to_string().contains("deleted"), "{error:#}");
    }

    #[test]
    fn a_presented_secret_is_never_debug_printed() {
        // Act
        let printed = format!("{:?}", presented(KEY_SECRET));

        // Assert
        assert!(!printed.contains(KEY_SECRET), "{printed}");
    }
}
