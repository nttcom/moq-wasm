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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StartOutcome {
    Admitted,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum BotAuth {
    Key { key_sha256: String },
    IdTokenAndKey { key_sha256: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) output: Option<Map<String, Value>>,
}

pub(crate) struct RoomHolder {
    pub(crate) id: String,
    version: UpdateVersion,
}

#[derive(Clone)]
pub(crate) struct BotStore {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
}

impl BotStore {
    #[cfg(test)]
    pub(crate) fn over(store: Arc<dyn ObjectStore>) -> Self {
        Self {
            store,
            prefix: Path::default(),
        }
    }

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
        Ok(self.read_versioned(id).await?.map(|(record, _)| record))
    }

    pub(crate) async fn read_versioned(
        &self,
        id: &str,
    ) -> Result<Option<(BotRecord, UpdateVersion)>> {
        let key = self.bot_key(id, "json");
        self.get_versioned(&key)
            .await?
            .map(|(bytes, version)| {
                let record = serde_json::from_slice(&bytes).with_context(|| format!("{key}"))?;
                Ok((record, version))
            })
            .transpose()
    }

    /// Returns `false`, writing nothing, if the record changed since `version`
    /// was read.
    pub(crate) async fn replace(&self, record: &BotRecord, version: UpdateVersion) -> Result<bool> {
        let key = self.bot_key(&record.id, "json");
        let payload = PutPayload::from(serde_json::to_vec(record)?);
        self.put_if(&key, payload, PutMode::Update(version)).await
    }

    /// Reads a record for room and active-index decisions, treating one that
    /// exists but does not parse as absent.
    pub(crate) async fn read_or_skip(&self, id: &str) -> Result<Option<BotRecord>> {
        let key = self.bot_key(id, "json");
        let Some(bytes) = self.get(&key).await? else {
            return Ok(None);
        };
        match serde_json::from_slice(&bytes) {
            Ok(record) => Ok(Some(record)),
            Err(error) => {
                tracing::warn!(bot_id = id, %error, "unreadable bot record");
                Ok(None)
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn write_raw(&self, id: &str, bytes: &[u8]) -> Result<()> {
        let key = self.bot_key(id, "json");
        self.store
            .put(&key, PutPayload::from(bytes.to_vec()))
            .await
            .with_context(|| format!("cannot write {key}"))?;
        Ok(())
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

    /// Stores `outcome` unless an earlier call on any instance settled this
    /// bot's start, and returns the outcome that stands.
    pub(crate) async fn settle_start(
        &self,
        id: &str,
        outcome: StartOutcome,
    ) -> Result<StartOutcome> {
        let key = self.bot_key(id, "start");
        let payload = PutPayload::from(serde_json::to_vec(&outcome)?);
        match self
            .store
            .put_opts(&key, payload, PutOptions::from(PutMode::Create))
            .await
        {
            Ok(_) => Ok(outcome),
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => {
                let stored = self
                    .get(&key)
                    .await?
                    .with_context(|| format!("{key} disappeared after create conflict"))?;
                serde_json::from_slice(&stored).with_context(|| format!("malformed {key}"))
            }
            Err(error) => Err(error).with_context(|| format!("cannot write {key}")),
        }
    }

    pub(crate) async fn room_holder(
        &self,
        bot_type: &str,
        namespace_prefix: &str,
    ) -> Result<Option<RoomHolder>> {
        let key = self.room_key(bot_type, namespace_prefix);
        self.get_versioned(&key)
            .await?
            .map(|(bytes, version)| {
                let id = String::from_utf8(bytes.to_vec()).with_context(|| format!("{key}"))?;
                Ok(RoomHolder { id, version })
            })
            .transpose()
    }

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
        self.put_if(&key, PutPayload::from(id.to_string()), mode)
            .await
    }

    /// Returns whether the object was written under `mode`. A store without
    /// conditional updates (a `file://` directory) replaces it unconditionally.
    async fn put_if(&self, key: &Path, payload: PutPayload, mode: PutMode) -> Result<bool> {
        let result = self
            .store
            .put_opts(key, payload.clone(), PutOptions::from(mode))
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => Ok(false),
            Err(object_store::Error::NotImplemented { .. }) => {
                self.store
                    .put(key, payload)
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
        self.remove_active_entry(&record.bot_type, &record.app_id, &record.id)
            .await
    }

    pub(crate) async fn remove_active_entry(
        &self,
        bot_type: &str,
        app_id: &str,
        id: &str,
    ) -> Result<()> {
        let key = self.active_key(bot_type, app_id, id);
        self.delete(&key).await
    }

    pub(crate) async fn remove_record(&self, id: &str) -> Result<()> {
        let key = self.bot_key(id, "json");
        self.delete(&key).await
    }

    async fn delete(&self, key: &Path) -> Result<()> {
        match self.store.delete(key).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(error).with_context(|| format!("cannot delete {key}")),
        }
    }

    /// Lists `(app_id, bot_id)` pairs in the active index of `bot_type`.
    pub(crate) async fn active_entries(
        &self,
        bot_type: &str,
        app_id: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        let index = self.prefix.clone().join("active").join(bot_type);
        let apps = match app_id {
            Some(app_id) => vec![index.clone().join(app_id)],
            None => self.list(&index).await?.common_prefixes,
        };
        let mut entries = Vec::new();
        for app in apps {
            let Some(app_id) = app.filename().map(str::to_string) else {
                continue;
            };
            entries.extend(self.list(&app).await?.objects.iter().filter_map(|object| {
                let id = object.location.filename()?;
                Some((app_id.clone(), id.to_string()))
            }));
        }
        Ok(entries)
    }

    #[cfg(test)]
    pub(crate) async fn active_ids(
        &self,
        bot_type: &str,
        app_id: Option<&str>,
    ) -> Result<Vec<String>> {
        let entries = self.active_entries(bot_type, app_id).await?;
        Ok(entries.into_iter().map(|(_, id)| id).collect())
    }

    #[cfg(test)]
    pub(crate) async fn record_ids(&self) -> Result<Vec<String>> {
        let index = self.prefix.clone().join("bots");
        let mut ids: Vec<String> = self
            .list(&index)
            .await?
            .objects
            .iter()
            .filter_map(|object| object.location.filename())
            .filter_map(|name| name.strip_suffix(".json"))
            .map(str::to_string)
            .collect();
        ids.sort();
        Ok(ids)
    }

    async fn list(&self, prefix: &Path) -> Result<ListResult> {
        self.store
            .list_with_delimiter(Some(prefix))
            .await
            .with_context(|| format!("cannot list {prefix}"))
    }

    async fn get(&self, key: &Path) -> Result<Option<bytes::Bytes>> {
        Ok(self.get_versioned(key).await?.map(|(bytes, _)| bytes))
    }

    async fn get_versioned(&self, key: &Path) -> Result<Option<(bytes::Bytes, UpdateVersion)>> {
        match self.store.get(key).await {
            Ok(object) => {
                let version = UpdateVersion {
                    e_tag: object.meta.e_tag.clone(),
                    version: object.meta.version.clone(),
                };
                Ok(Some((object.bytes().await?, version)))
            }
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
        let stored = serde_json::to_vec(&record).unwrap();
        let read: BotRecord = serde_json::from_slice(&stored).unwrap();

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
            auth: BotAuth::Key {
                key_sha256: "ab".to_string(),
            },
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
