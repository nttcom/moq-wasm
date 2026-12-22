use std::{collections::HashSet, time::Duration};

use anyhow::anyhow;
use app_registry::{App, RegistryStore, STREAM_KEY_ID_PREFIX, StreamKey};
use auth_token::{Claims, sign_token};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};

pub(crate) const MAX_TOKEN_TTL_SECONDS: u64 = 24 * 60 * 60;
pub(crate) const MAX_APPS_PER_PROJECT: usize = 20;
pub(crate) const MAX_STREAM_KEYS_PER_APP: usize = 20;

/// The project whose app list shows the combined public demo usage as [`DEMO_APP_ID`].
pub(crate) const DEMO_PROJECT_NAME: &str = "moq-wasm developer";
/// The synthetic app listed in [`DEMO_PROJECT_NAME`]. Registered app IDs are UUIDs, so it cannot
/// collide with a registered app.
pub(crate) const DEMO_APP_ID: &str = "demo";
pub(crate) const DEMO_APP_NAME: &str = "Demo App";

pub(crate) enum Creation<T> {
    Created(T),
    LimitReached,
}

pub(crate) struct StreamKeyRequest {
    pub(crate) namespace: String,
    pub(crate) name: Option<String>,
}

pub(crate) struct TokenScope {
    pub(crate) publish: Option<String>,
    pub(crate) subscribe: Option<String>,
    pub(crate) ttl_seconds: u64,
}

pub(crate) struct IssuedToken {
    pub(crate) token: String,
    pub(crate) expires_at: u64,
}

pub(crate) async fn create_app(
    store: &RegistryStore,
    project_id: &str,
    name: String,
    now: u64,
) -> anyhow::Result<Creation<Box<App>>> {
    let app = App {
        app_id: random_uuid()?,
        name: Some(name),
        secret: random_secret()?,
        is_relay: false,
        sub: None,
        project_id: Some(project_id.to_owned()),
        created_at: Some(now),
        rotated_at: None,
        phone: None,
        stream_keys: Vec::new(),
    };
    store
        .update(|apps| {
            if apps
                .iter()
                .filter(|existing| in_project(existing, project_id))
                .count()
                >= MAX_APPS_PER_PROJECT
            {
                return Ok(Creation::LimitReached);
            }
            apps.push(app.clone());
            Ok(Creation::Created(Box::new(app.clone())))
        })
        .await
}

pub(crate) async fn issue_token(
    store: &RegistryStore,
    project_ids: &HashSet<String>,
    app_id: &str,
    scope: TokenScope,
    now: u64,
) -> anyhow::Result<Option<IssuedToken>> {
    let apps = store.load().await?;
    let Some(app) = apps.get(app_id).filter(|app| reachable(app, project_ids)) else {
        return Ok(None);
    };
    let claims = Claims::issued(
        app.app_id.clone(),
        scope.publish,
        scope.subscribe,
        now,
        Duration::from_secs(scope.ttl_seconds),
    );
    let expires_at = now + scope.ttl_seconds;
    Ok(Some(IssuedToken {
        token: sign_token(&claims, &app.secret)?,
        expires_at,
    }))
}

/// Signs a token for the registry's relay app, which may read the combined public demo usage.
pub(crate) async fn demo_read_token(
    store: &RegistryStore,
    now: u64,
    ttl_seconds: u64,
) -> anyhow::Result<Option<String>> {
    let apps = store.load().await?;
    let Some(app) = apps.iter().find(|app| app.is_relay) else {
        return Ok(None);
    };
    let claims = Claims::issued(
        app.app_id.clone(),
        None,
        None,
        now,
        Duration::from_secs(ttl_seconds),
    );
    Ok(Some(sign_token(&claims, &app.secret)?))
}

pub(crate) async fn rotate_secret(
    store: &RegistryStore,
    project_ids: &HashSet<String>,
    app_id: &str,
    now: u64,
) -> anyhow::Result<Option<App>> {
    let secret = random_secret()?;
    store
        .update(|apps| {
            let Some(app) = apps
                .iter_mut()
                .find(|app| app.app_id == app_id && reachable(app, project_ids))
            else {
                return Ok(None);
            };
            app.secret = secret.clone();
            app.rotated_at = Some(now);
            Ok(Some(app.clone()))
        })
        .await
}

pub(crate) async fn rename_app(
    store: &RegistryStore,
    project_ids: &HashSet<String>,
    app_id: &str,
    name: String,
) -> anyhow::Result<Option<App>> {
    store
        .update(|apps| {
            let Some(app) = apps
                .iter_mut()
                .find(|app| app.app_id == app_id && reachable(app, project_ids))
            else {
                return Ok(None);
            };
            app.name = Some(name.clone());
            Ok(Some(app.clone()))
        })
        .await
}

pub(crate) async fn delete_app(
    store: &RegistryStore,
    project_ids: &HashSet<String>,
    app_id: &str,
) -> anyhow::Result<Option<()>> {
    store
        .update(|apps| {
            let Some(index) = apps
                .iter()
                .position(|app| app.app_id == app_id && reachable(app, project_ids))
            else {
                return Ok(None);
            };
            apps.remove(index);
            Ok(Some(()))
        })
        .await
}

pub(crate) async fn create_stream_key(
    store: &RegistryStore,
    project_ids: &HashSet<String>,
    app_id: &str,
    request: StreamKeyRequest,
    now: u64,
) -> anyhow::Result<Option<Creation<StreamKey>>> {
    let key = StreamKey {
        key_id: random_stream_key_id()?,
        secret: random_stream_key_secret()?,
        namespace: request.namespace,
        name: request.name,
        created_at: now,
    };
    store
        .update(|apps| {
            let Some(app) = apps
                .iter_mut()
                .find(|app| app.app_id == app_id && reachable(app, project_ids))
            else {
                return Ok(None);
            };
            if app.stream_keys.len() >= MAX_STREAM_KEYS_PER_APP {
                return Ok(Some(Creation::LimitReached));
            }
            app.stream_keys.push(key.clone());
            Ok(Some(Creation::Created(key.clone())))
        })
        .await
}

/// Returns `None` for an app outside `project_ids`, and `Some(false)` when the app has no key
/// `key_id`.
pub(crate) async fn delete_stream_key(
    store: &RegistryStore,
    project_ids: &HashSet<String>,
    app_id: &str,
    key_id: &str,
) -> anyhow::Result<Option<bool>> {
    store
        .update(|apps| {
            let Some(app) = apps
                .iter_mut()
                .find(|app| app.app_id == app_id && reachable(app, project_ids))
            else {
                return Ok(None);
            };
            let before = app.stream_keys.len();
            app.stream_keys.retain(|key| key.key_id != key_id);
            Ok(Some(app.stream_keys.len() < before))
        })
        .await
}

pub(crate) fn in_project(app: &App, project_id: &str) -> bool {
    !app.is_relay && app.project_id.as_deref() == Some(project_id)
}

/// Whether `app` belongs to one of `project_ids`, the projects a caller is a member of.
pub(crate) fn reachable(app: &App, project_ids: &HashSet<String>) -> bool {
    !app.is_relay
        && app
            .project_id
            .as_ref()
            .is_some_and(|project_id| project_ids.contains(project_id))
}

pub(crate) fn random_uuid() -> anyhow::Result<String> {
    let mut bytes = random_bytes::<16>()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex(&bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

fn random_stream_key_id() -> anyhow::Result<String> {
    Ok(format!(
        "{STREAM_KEY_ID_PREFIX}{}",
        hex(&random_bytes::<16>()?)
    ))
}

fn random_secret() -> anyhow::Result<String> {
    Ok(STANDARD.encode(random_bytes::<32>()?))
}

fn random_stream_key_secret() -> anyhow::Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random_bytes::<24>()?))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn random_bytes<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0; N];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| anyhow!("the system random source failed"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_random_version_4_uuids() {
        // Act
        let first = random_uuid().unwrap();
        let second = random_uuid().unwrap();

        // Assert
        assert_ne!(first, second);
        let groups: Vec<&str> = first.split('-').collect();
        assert_eq!(
            groups.iter().map(|group| group.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(groups[2].starts_with('4'), "{first}");
        assert!(matches!(&groups[3][..1], "8" | "9" | "a" | "b"), "{first}");
    }

    #[test]
    fn secrets_are_32_random_bytes_in_base64() {
        // Act
        let first = random_secret().unwrap();
        let second = random_secret().unwrap();

        // Assert
        assert_eq!(STANDARD.decode(&first).unwrap().len(), 32);
        assert_ne!(first, second);
    }

    #[test]
    fn stream_key_ids_are_sk_and_32_random_hex_digits() {
        // Act
        let first = random_stream_key_id().unwrap();
        let second = random_stream_key_id().unwrap();

        // Assert
        assert_ne!(first, second);
        let hex = first.strip_prefix("sk_").unwrap();
        assert_eq!(hex.len(), 32);
        assert!(
            hex.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "{first}"
        );
    }

    #[test]
    fn stream_key_secrets_are_24_random_bytes_in_32_characters_of_base64url() {
        // Act
        let first = random_stream_key_secret().unwrap();
        let second = random_stream_key_secret().unwrap();

        // Assert
        assert_eq!(first.len(), 32);
        assert_eq!(URL_SAFE_NO_PAD.decode(&first).unwrap().len(), 24);
        assert_ne!(first, second);
    }
}
