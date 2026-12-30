use std::{
    marker::PhantomData,
    sync::{Arc, Mutex},
};

use anyhow::{Context, bail};
use object_store::{
    ClientConfigKey, RetryConfig, UpdateVersion,
    gcp::{GoogleCloudStorageBuilder, GoogleConfigKey},
    path::Path,
};

use crate::{
    app::{Apps, Skipped},
    file::DocumentFile,
    location::Location,
    object_storage::ObjectStorage,
};

const REQUEST_TIMEOUT: &str = "2s";

const MAX_UPDATE_ATTEMPTS: usize = 5;

/// A JSON document a `DocumentStore` keeps, parsed and validated as a whole on every load and
/// before every write.
pub trait Document: Clone + PartialEq + Sized {
    /// The editable form `DocumentStore::update` hands to its change.
    type Rows;

    fn parse(text: &str) -> anyhow::Result<Self>;

    fn to_json(&self) -> anyhow::Result<Vec<u8>>;

    fn into_rows(self) -> Self::Rows;

    /// Fails when the rows break the document's rules.
    fn from_rows(rows: Self::Rows) -> anyhow::Result<Self>;

    /// What a missing document reads as, and the first `update` creates; `None` makes loading a
    /// missing document fail.
    fn when_missing() -> Option<Self> {
        None
    }
}

/// The app registry: the JSON array of apps VTS, the console, and the gateways share.
pub type RegistryStore = DocumentStore<Apps>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Generation {
    Object(UpdateVersion),
    File(u64),
    /// The document did not exist; storing creates it unless another writer did first.
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Uploaded {
    Written,
    Conflict,
}

pub(crate) struct Loaded {
    pub(crate) text: String,
    pub(crate) generation: Generation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot<D> {
    pub(crate) document: D,
    pub(crate) generation: Generation,
}

/// Keeps one JSON document in Cloud Storage or a local file and changes it with optimistic
/// concurrency.
pub struct DocumentStore<D> {
    backend: Backend,
    document: PhantomData<fn() -> D>,
    /// The generation whose skipped parts `load_skipping_invalid` last logged.
    reported: Mutex<Option<Generation>>,
}

enum Backend {
    ObjectStorage(Box<ObjectStorage>),
    File(DocumentFile),
}

fn cloud_storage_builder(bucket: &str) -> GoogleCloudStorageBuilder {
    GoogleCloudStorageBuilder::from_env()
        .with_bucket_name(bucket)
        .with_config(
            GoogleConfigKey::Client(ClientConfigKey::Timeout),
            REQUEST_TIMEOUT,
        )
        .with_retry(RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        })
}

impl<D: Document> DocumentStore<D> {
    pub fn new(location: Location) -> anyhow::Result<Self> {
        let backend = match location {
            Location::CloudStorage { bucket, object } => {
                let store = cloud_storage_builder(&bucket)
                    .build()
                    .with_context(|| format!("cannot use bucket {bucket}"))?;
                let path = Path::parse(&object)
                    .with_context(|| format!("{object} is not a valid object path"))?;
                Backend::ObjectStorage(Box::new(ObjectStorage::new(Arc::new(store), path)))
            }
            Location::File(path) => Backend::File(DocumentFile::new(path)),
        };
        Ok(Self::with_backend(backend))
    }

    fn with_backend(backend: Backend) -> Self {
        Self {
            backend,
            document: PhantomData,
            reported: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_object_store(
        store: Arc<dyn object_store::ObjectStore>,
        object: &str,
    ) -> anyhow::Result<Self> {
        let path = Path::parse(object)?;
        Ok(Self::with_backend(Backend::ObjectStorage(Box::new(
            ObjectStorage::new(store, path),
        ))))
    }

    pub async fn load(&self) -> anyhow::Result<D> {
        Ok(self.load_snapshot().await?.document)
    }

    async fn read(&self) -> anyhow::Result<Option<Loaded>> {
        match &self.backend {
            Backend::ObjectStorage(object) => object.load().await,
            Backend::File(file) => file.load().await,
        }
    }

    fn missing(&self) -> String {
        format!("{} does not exist", self.location())
    }

    pub(crate) async fn load_snapshot(&self) -> anyhow::Result<Snapshot<D>> {
        let Some(loaded) = self.read().await? else {
            let document = D::when_missing().with_context(|| self.missing())?;
            return Ok(Snapshot {
                document,
                generation: Generation::Missing,
            });
        };
        Ok(Snapshot {
            document: D::parse(&loaded.text)?,
            generation: loaded.generation,
        })
    }

    /// Runs `change` on the rows of the latest document and stores the result only if `change`
    /// altered them and no other writer stored the document in between. When another writer did,
    /// it reloads and runs `change` again, at most five runs in total, so `change` must have no
    /// side effects beyond the rows it is given. Fails without storing when the document does not
    /// exist and `Document::when_missing` is `None`, when `change` fails, when the changed rows break the rules `Document::from_rows`
    /// checks, or when all five runs conflict.
    pub async fn update<T>(
        &self,
        mut change: impl FnMut(&mut D::Rows) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        for _ in 0..MAX_UPDATE_ATTEMPTS {
            let snapshot = self.load_snapshot().await?;
            let mut rows = snapshot.document.clone().into_rows();
            let outcome = change(&mut rows)?;
            let document = D::from_rows(rows)?;
            if document == snapshot.document {
                return Ok(outcome);
            }
            match self.store(&document, snapshot.generation).await? {
                Uploaded::Written => return Ok(outcome),
                Uploaded::Conflict => continue,
            }
        }
        bail!("another writer kept changing the document during {MAX_UPDATE_ATTEMPTS} attempts")
    }

    fn location(&self) -> String {
        match &self.backend {
            Backend::ObjectStorage(object) => object.location(),
            Backend::File(file) => file.location(),
        }
    }

    pub(crate) async fn store(
        &self,
        document: &D,
        if_generation_match: Generation,
    ) -> anyhow::Result<Uploaded> {
        let json = document.to_json()?;
        match &self.backend {
            Backend::ObjectStorage(object) => object.store(json, if_generation_match).await,
            Backend::File(file) => file.store(json, if_generation_match).await,
        }
    }
}

impl DocumentStore<Apps> {
    /// The load of a service that only reads the registry: what breaks a rule is left out and
    /// logged at ERROR, once per stored version, so that one bad row does not stop the service
    /// (`Apps::parse_skipping_invalid`). `load` and `update` stay strict.
    pub async fn load_skipping_invalid(&self) -> anyhow::Result<Apps> {
        let loaded = self.read().await?.with_context(|| self.missing())?;
        let (apps, skipped) = Apps::parse_skipping_invalid(&loaded.text)?;
        let previous = self
            .reported
            .lock()
            .expect("no holder of reported panics")
            .replace(loaded.generation.clone());
        if previous != Some(loaded.generation) {
            for Skipped {
                app_id,
                part,
                reason,
            } in skipped
            {
                tracing::error!(
                    app_id,
                    registry_part = part,
                    error = %reason,
                    "registry entry left out"
                );
            }
        }
        Ok(apps)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;
    use crate::test_support::{FakeRegistry, Names, app, capture_logs};

    #[tokio::test]
    async fn update_stores_the_changed_apps_and_returns_what_the_change_returned() {
        // Arrange
        let registry = FakeRegistry::run();
        registry.put(&json!([])).await;

        // Act
        let outcome = registry
            .store()
            .update(|apps| {
                apps.push(app("a", Some("sub-1")));
                Ok("created")
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(outcome, "created");
        assert_eq!(
            registry.body().await,
            json!([{ "appId": "a", "secret": "a-secret", "isRelay": false, "sub": "sub-1" }])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_runs_the_change_again_on_top_of_a_write_made_in_between() {
        // Arrange
        let registry = FakeRegistry::run();
        registry.put(&json!([])).await;
        let mut attempts = 0;

        // Act
        registry
            .store()
            .update(|apps| {
                attempts += 1;
                if attempts == 1 {
                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(registry.put(&json!([
                            { "appId": "other", "secret": "s", "isRelay": false }
                        ])));
                    });
                }
                apps.push(app("a", Some("sub-1")));
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(attempts, 2);
        assert_eq!(
            registry.body().await,
            json!([
                { "appId": "other", "secret": "s", "isRelay": false },
                { "appId": "a", "secret": "a-secret", "isRelay": false, "sub": "sub-1" },
            ])
        );
    }

    #[tokio::test]
    async fn update_does_not_store_when_the_change_leaves_the_apps_alone() {
        // Arrange
        let registry = FakeRegistry::run();
        registry
            .put(&json!([{ "appId": "a", "secret": "s", "isRelay": false }]))
            .await;
        let generation = registry.generation().await;

        // Act
        let outcome = registry.store().update(|_| Ok("unchanged")).await.unwrap();

        // Assert
        assert_eq!(outcome, "unchanged");
        assert_eq!(registry.generation().await, generation);
    }

    #[tokio::test]
    async fn update_leaves_the_registry_alone_when_the_change_breaks_it() {
        // Arrange
        let registry = FakeRegistry::run();
        registry
            .put(&json!([{ "appId": "a", "secret": "s", "isRelay": false, "sub": "sub-1" }]))
            .await;

        // Act
        let error = registry
            .store()
            .update(|apps| {
                apps.push(app("a", Some("sub-2")));
                Ok(())
            })
            .await
            .unwrap_err();

        // Assert
        assert!(error.to_string().contains("duplicated"), "{error}");
        assert_eq!(
            registry.body().await,
            json!([{ "appId": "a", "secret": "s", "isRelay": false, "sub": "sub-1" }])
        );
    }

    const KEY_ID: &str = "sk_0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn update_keeps_fields_a_newer_version_wrote_at_every_level() {
        // Arrange
        let registry = FakeRegistry::run();
        let key = json!({ "keyId": KEY_ID, "secret": "0123456789", "namespace": "live",
                          "createdAt": 1, "xKey": 1 });
        let phone = json!({ "allowedDestinations": ["+81"], "xPhone": [2] });
        let row = json!({ "appId": "a", "secret": "s", "isRelay": false, "phone": phone,
                          "streamKeys": [key], "xApp": { "nested": 3 } });
        registry.put(&json!([row])).await;

        // Act
        registry
            .store()
            .update(|apps| {
                apps[0].name = Some("renamed".into());
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        let mut expected = row;
        expected["name"] = json!("renamed");
        assert_eq!(registry.body().await, json!([expected]));
    }

    #[tokio::test]
    async fn removing_a_stream_key_or_the_phone_removes_their_unknown_fields() {
        // Arrange
        let registry = FakeRegistry::run();
        registry
            .put(&json!([{ "appId": "a", "secret": "s", "isRelay": false,
                           "phone": { "xPhone": 1 },
                           "streamKeys": [{ "keyId": KEY_ID, "secret": "0123456789",
                                            "namespace": "live", "createdAt": 1, "xKey": 2 }] }]))
            .await;

        // Act
        registry
            .store()
            .update(|apps| {
                apps[0].phone = None;
                apps[0].stream_keys.clear();
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(
            registry.body().await,
            json!([{ "appId": "a", "secret": "s", "isRelay": false }])
        );
    }

    fn registry_with_a_bad_row() -> serde_json::Value {
        json!([
            { "appId": "good", "secret": "good-secret", "isRelay": false },
            { "appId": "bad", "secret": "", "isRelay": false },
            { "appId": "keyed", "secret": "keyed-secret", "isRelay": false,
              "streamKeys": [{ "keyId": KEY_ID, "secret": "too-short", "namespace": "live",
                               "createdAt": 1 }] },
        ])
    }

    #[tokio::test]
    async fn update_refuses_a_registry_with_a_bad_row_and_leaves_it_alone() {
        // Arrange
        let registry = FakeRegistry::run();
        registry.put(&registry_with_a_bad_row()).await;
        let store = registry.store();
        let readable = store.load_skipping_invalid().await.unwrap();

        // Act
        let outcome = store
            .update(|apps| {
                apps.push(app("new", None));
                Ok(())
            })
            .await;

        // Assert
        assert_eq!(readable.len(), 2);
        assert!(outcome.is_err());
        assert!(store.load().await.is_err());
        assert_eq!(registry.body().await, registry_with_a_bad_row());
    }

    #[tokio::test]
    async fn a_left_out_part_is_logged_once_per_stored_version() {
        // Arrange
        let registry = FakeRegistry::run();
        registry.put(&registry_with_a_bad_row()).await;
        let store = registry.store();
        let (logs, _guard) = capture_logs();

        // Act
        store.load_skipping_invalid().await.unwrap();
        store.load_skipping_invalid().await.unwrap();
        let first = logs.lines();
        let mut rows = registry_with_a_bad_row();
        rows[0]["name"] = json!("renamed");
        registry.put(&rows).await;
        store.load_skipping_invalid().await.unwrap();

        // Assert
        assert_eq!(first.len(), 2, "{first:?}");
        assert!(first[0].contains("ERROR"), "{first:?}");
        assert!(first[0].contains("app_id=\"bad\""), "{first:?}");
        assert!(first[1].contains("app_id=\"keyed\""), "{first:?}");
        assert!(
            first[1].contains("registry_part=\"stream_key\""),
            "{first:?}"
        );
        assert!(!first.join("\n").contains("too-short"), "{first:?}");
        assert_eq!(logs.lines().len(), 4);
    }

    #[tokio::test]
    async fn a_missing_document_that_allows_it_loads_as_empty_without_being_created() {
        // Arrange
        let storage = FakeRegistry::run();

        // Act
        let names = storage.document_store::<Names>().load().await.unwrap();

        // Assert
        assert_eq!(names, Names(Vec::new()));
        assert!(!storage.exists().await);
    }

    #[tokio::test]
    async fn a_missing_registry_fails_to_load() {
        // Arrange
        let storage = FakeRegistry::run();

        // Act
        let error = storage.store().load().await.unwrap_err();

        // Assert
        assert!(error.to_string().contains("does not exist"), "{error}");
    }

    #[tokio::test]
    async fn the_first_update_creates_a_missing_document() {
        // Arrange
        let storage = FakeRegistry::run();

        // Act
        storage
            .document_store::<Names>()
            .update(|names| {
                names.push("a".into());
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(storage.body().await, json!(["a"]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creating_a_document_another_writer_created_first_runs_the_change_on_top_of_it() {
        // Arrange
        let storage = FakeRegistry::run();
        let mut attempts = 0;

        // Act
        storage
            .document_store::<Names>()
            .update(|names| {
                attempts += 1;
                if attempts == 1 {
                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(storage.put(&json!(["other"])));
                    });
                }
                names.push("a".into());
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(attempts, 2);
        assert_eq!(storage.body().await, json!(["other", "a"]));
    }

    #[tokio::test]
    async fn cloud_storage_load_gives_up_within_the_request_timeout_on_a_server_that_never_answers()
    {
        // Arrange: the listener accepts connections into its backlog but never answers
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let store = cloud_storage_builder("bucket")
            .with_base_url(&format!("http://{}", listener.local_addr().unwrap()))
            .with_skip_signature(true)
            .with_config(GoogleConfigKey::Client(ClientConfigKey::AllowHttp), "true")
            .build()
            .unwrap();
        let store = RegistryStore::from_object_store(Arc::new(store), "registry.json").unwrap();
        let started = Instant::now();

        // Act
        let result = store.load().await;

        // Assert
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
