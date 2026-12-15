use std::sync::Arc;

use anyhow::{Context, Result};
use object_store::{
    ListResult, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, UpdateVersion,
    path::Path,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BotState {
    Starting,
    Running,
    Stopping,
    Finished,
    Failed,
}

impl BotState {
    pub(crate) fn has_ended(self) -> bool {
        matches!(self, Self::Finished | Self::Failed)
    }
}

/// The proof a bot presents to `bot-dispatcher` when it asks for a token or
/// reports a heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum BotAuth {
    /// The per-bot key alone (local and Kubernetes launchers).
    Key { key_sha256: String },
    /// A Google ID token alone, for a record stored without a key.
    IdToken,
    /// A Google ID token and the per-bot binding key (Cloud Run launcher).
    IdTokenAndKey { key_sha256: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BotRecord {
    pub(crate) id: String,
    pub(crate) bot_type: String,
    pub(crate) app_id: String,
    pub(crate) namespace_prefix: String,
    pub(crate) state: BotState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    pub(crate) auth: BotAuth,
    /// What the bot's latest heartbeat reported it produces, specific to its type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) output: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
struct StoredBotRecord {
    id: String,
    bot_type: String,
    app_id: String,
    namespace_prefix: String,
    state: BotState,
    #[serde(default)]
    error: Option<String>,
    created_at_ms: u64,
    updated_at_ms: u64,
    #[serde(default)]
    auth: Option<BotAuth>,
    #[serde(default)]
    key_sha256: Option<String>,
    #[serde(default)]
    output: Option<Map<String, Value>>,
}

impl<'de> Deserialize<'de> for BotRecord {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let stored = StoredBotRecord::deserialize(deserializer)?;
        let auth = match (stored.auth, stored.key_sha256) {
            (Some(auth), _) => auth,
            (None, Some(key_sha256)) => BotAuth::Key { key_sha256 },
            (None, None) => BotAuth::IdToken,
        };
        Ok(Self {
            id: stored.id,
            bot_type: stored.bot_type,
            app_id: stored.app_id,
            namespace_prefix: stored.namespace_prefix,
            state: stored.state,
            error: stored.error,
            created_at_ms: stored.created_at_ms,
            updated_at_ms: stored.updated_at_ms,
            auth,
            output: stored.output,
        })
    }
}

/// The room's current holder for one bot type.
pub(crate) struct RoomHolder {
    pub(crate) id: String,
    version: UpdateVersion,
}

/// The objects `bot-dispatcher` keeps its state in, so that any number of instances
/// answer alike:
///
/// - `bots/<id>.json`: the `BotRecord`, written from the launch request and
///   then from the bot's heartbeats.
/// - `bots/<id>.stop`: a request to stop the bot.
/// - `rooms/<type>/<namespace prefix>`: the id of the room's latest bot of
///   that type. It is created only if absent and replaced only at the version
///   that was read, so one room runs at most one bot of each type; it is
///   never deleted. A namespace prefix is one path element (its `/`
///   percent-encoded).
/// - `active/<type>/<app>/<id>`: an empty object for each bot of `<type>` in
///   `<app>` that may still be active, so that counting and listing active
///   bots reads only those. It is written at launch and on every heartbeat
///   of a bot that has not ended, and deleted once the bot ends or is found
///   silent past its timeout.
#[derive(Clone)]
pub(crate) struct BotStore {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
}

impl BotStore {
    /// `gs://<bucket>/<prefix>` or `file:///<directory>`; credentials come
    /// from the environment.
    pub(crate) fn open(url: &Url) -> Result<Self> {
        let (store, prefix) = object_store::parse_url_opts(url, std::env::vars())
            .with_context(|| format!("cannot use {url} as the bot store"))?;
        Ok(Self {
            store: Arc::from(store),
            prefix,
        })
    }

    pub(crate) async fn write(&self, record: &BotRecord) -> Result<()> {
        let key = self.bot_key(&record.id, "json");
        self.store
            .put(&key, PutPayload::from(serde_json::to_vec(record)?))
            .await
            .with_context(|| format!("cannot write {key}"))?;
        Ok(())
    }

    pub(crate) async fn read(&self, id: &str) -> Result<Option<BotRecord>> {
        let key = self.bot_key(id, "json");
        self.get(&key)
            .await?
            .map(|bytes| serde_json::from_slice(&bytes).with_context(|| format!("{key}")))
            .transpose()
    }

    pub(crate) async fn request_stop(&self, id: &str) -> Result<()> {
        let key = self.bot_key(id, "stop");
        self.store
            .put(&key, PutPayload::default())
            .await
            .with_context(|| format!("cannot write {key}"))?;
        Ok(())
    }

    pub(crate) async fn stop_requested(&self, id: &str) -> Result<bool> {
        Ok(self.get(&self.bot_key(id, "stop")).await?.is_some())
    }

    pub(crate) async fn room_holder(
        &self,
        bot_type: &str,
        namespace_prefix: &str,
    ) -> Result<Option<RoomHolder>> {
        let key = self.room_key(bot_type, namespace_prefix);
        match self.store.get(&key).await {
            Ok(object) => {
                let version = UpdateVersion {
                    e_tag: object.meta.e_tag.clone(),
                    version: object.meta.version.clone(),
                };
                let id = String::from_utf8(object.bytes().await?.to_vec())
                    .with_context(|| format!("{key}"))?;
                Ok(Some(RoomHolder { id, version }))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("cannot read {key}")),
        }
    }

    /// Makes `id` the room's holder if the room has none (`replacing` is
    /// `None`) or still has the holder that was read. `false` when another
    /// request changed the holder first. A store without conditional updates
    /// (a `file://` directory) replaces the holder unconditionally.
    pub(crate) async fn take_room(
        &self,
        bot_type: &str,
        namespace_prefix: &str,
        id: &str,
        replacing: Option<RoomHolder>,
    ) -> Result<bool> {
        let key = self.room_key(bot_type, namespace_prefix);
        let mode = match replacing {
            None => PutMode::Create,
            Some(holder) => PutMode::Update(holder.version),
        };
        let payload = PutPayload::from(id.to_string());
        let result = self
            .store
            .put_opts(&key, payload.clone(), PutOptions::from(mode))
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => Ok(false),
            Err(object_store::Error::NotImplemented { .. }) => {
                self.store
                    .put(&key, payload)
                    .await
                    .with_context(|| format!("cannot write {key}"))?;
                Ok(true)
            }
            Err(error) => Err(error).with_context(|| format!("cannot write {key}")),
        }
    }

    pub(crate) async fn add_active(&self, record: &BotRecord) -> Result<()> {
        let key = self.active_key(&record.bot_type, &record.app_id, &record.id);
        self.store
            .put(&key, PutPayload::default())
            .await
            .with_context(|| format!("cannot write {key}"))?;
        Ok(())
    }

    pub(crate) async fn remove_active(&self, record: &BotRecord) -> Result<()> {
        let key = self.active_key(&record.bot_type, &record.app_id, &record.id);
        match self.store.delete(&key).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(error).with_context(|| format!("cannot delete {key}")),
        }
    }

    /// The ids in the active index of `bot_type`, in `app_id` or, for `None`,
    /// in any app.
    pub(crate) async fn active_ids(
        &self,
        bot_type: &str,
        app_id: Option<&str>,
    ) -> Result<Vec<String>> {
        let index = self.prefix.clone().join("active").join(bot_type);
        let apps = match app_id {
            Some(app_id) => vec![index.clone().join(app_id)],
            None => self.list(&index).await?.common_prefixes,
        };
        let mut ids = Vec::new();
        for app in apps {
            ids.extend(
                self.list(&app)
                    .await?
                    .objects
                    .iter()
                    .filter_map(|object| object.location.filename().map(str::to_string)),
            );
        }
        Ok(ids)
    }

    async fn list(&self, prefix: &Path) -> Result<ListResult> {
        self.store
            .list_with_delimiter(Some(prefix))
            .await
            .with_context(|| format!("cannot list {prefix}"))
    }

    async fn get(&self, key: &Path) -> Result<Option<bytes::Bytes>> {
        match self.store.get(key).await {
            Ok(object) => Ok(Some(object.bytes().await?)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("cannot read {key}")),
        }
    }

    fn bot_key(&self, id: &str, extension: &str) -> Path {
        self.prefix
            .clone()
            .join("bots")
            .join(format!("{id}.{extension}").as_str())
    }

    fn active_key(&self, bot_type: &str, app_id: &str, id: &str) -> Path {
        self.prefix
            .clone()
            .join("active")
            .join(bot_type)
            .join(app_id)
            .join(id)
    }

    fn room_key(&self, bot_type: &str, namespace_prefix: &str) -> Path {
        self.prefix
            .clone()
            .join("rooms")
            .join(bot_type)
            .join(namespace_prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temporary_store;

    #[test]
    fn a_record_stored_without_an_output_or_a_key_still_reads_as_id_token_only() {
        // Arrange
        let stored = r#"{"id": "b1", "bot_type": "recorder", "app_id": "app",
                         "namespace_prefix": "app/a", "state": "running",
                         "created_at_ms": 1, "updated_at_ms": 2}"#;

        // Act
        let record: BotRecord = serde_json::from_str(stored).unwrap();

        // Assert
        assert_eq!(record.output, None);
        assert_eq!(record.auth, BotAuth::IdToken);
    }

    #[test]
    fn a_record_stored_with_a_key_still_reads_as_key_only() {
        // Arrange
        let stored = r#"{"id": "b1", "bot_type": "recorder", "app_id": "app",
                         "namespace_prefix": "app/a", "state": "running",
                         "created_at_ms": 1, "updated_at_ms": 2, "key_sha256": "ab"}"#;

        // Act
        let record: BotRecord = serde_json::from_str(stored).unwrap();

        // Assert
        assert_eq!(
            record.auth,
            BotAuth::Key {
                key_sha256: "ab".to_string()
            }
        );
    }

    #[test]
    fn a_record_with_a_binding_key_round_trips() {
        // Arrange
        let record = BotRecord {
            id: "b1".to_string(),
            bot_type: "recorder".to_string(),
            app_id: "app".to_string(),
            namespace_prefix: "app/a".to_string(),
            state: BotState::Running,
            error: None,
            created_at_ms: 1,
            updated_at_ms: 2,
            auth: BotAuth::IdTokenAndKey {
                key_sha256: "ab".to_string(),
            },
            output: None,
        };

        // Act
        let stored = serde_json::to_string(&record).unwrap();
        let read: BotRecord = serde_json::from_str(&stored).unwrap();

        // Assert
        assert_eq!(read, record);
    }

    #[tokio::test]
    async fn a_room_is_taken_once_until_its_holder_is_replaced() {
        // Arrange
        let store = temporary_store();

        // Act
        let first = store
            .take_room("recorder", "app/room", "a", None)
            .await
            .unwrap();
        let second = store
            .take_room("recorder", "app/room", "b", None)
            .await
            .unwrap();
        let holder = store
            .room_holder("recorder", "app/room")
            .await
            .unwrap()
            .unwrap();
        let replaced = store
            .take_room("recorder", "app/room", "c", Some(holder))
            .await
            .unwrap();

        // Assert
        assert!(first && !second && replaced);
        let holder = store
            .room_holder("recorder", "app/room")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(holder.id, "c");
    }

    #[tokio::test]
    async fn rooms_with_slashes_do_not_nest() {
        // Arrange
        let store = temporary_store();

        // Act
        store
            .take_room("recorder", "app/a", "1", None)
            .await
            .unwrap();
        store
            .take_room("recorder", "app/a/b", "2", None)
            .await
            .unwrap();

        // Assert
        let holder = |room| store.room_holder("recorder", room);
        assert_eq!(holder("app/a").await.unwrap().unwrap().id, "1");
        assert_eq!(holder("app/a/b").await.unwrap().unwrap().id, "2");
    }

    #[tokio::test]
    async fn the_active_index_lists_a_type_per_app_or_across_apps() {
        // Arrange
        let store = temporary_store();
        let record = |id: &str, bot_type: &str, app_id: &str| BotRecord {
            id: id.to_string(),
            bot_type: bot_type.to_string(),
            app_id: app_id.to_string(),
            namespace_prefix: format!("{app_id}/room"),
            state: BotState::Running,
            error: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            auth: BotAuth::IdToken,
            output: None,
        };
        let removed = record("3", "recorder", "app");
        for added in [
            record("1", "recorder", "app"),
            record("2", "recorder", "other"),
            removed.clone(),
            record("4", "agent", "app"),
        ] {
            store.add_active(&added).await.unwrap();
        }

        // Act
        store.remove_active(&removed).await.unwrap();
        store.remove_active(&removed).await.unwrap();
        let mut across_apps = store.active_ids("recorder", None).await.unwrap();
        across_apps.sort();
        let in_app = store.active_ids("recorder", Some("app")).await.unwrap();
        let unknown_app = store.active_ids("recorder", Some("none")).await.unwrap();

        // Assert: removing twice is fine; types and apps do not mix
        assert_eq!(across_apps, ["1", "2"]);
        assert_eq!(in_app, ["1"]);
        assert!(unknown_app.is_empty());
    }
}
