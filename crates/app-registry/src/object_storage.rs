use std::sync::Arc;

use anyhow::{Context, bail};
use object_store::{
    Attribute, Attributes, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload,
    UpdateVersion, path::Path,
};

use crate::store::{Generation, Loaded, Uploaded};

pub(crate) struct ObjectStorage {
    store: Arc<dyn ObjectStore>,
    path: Path,
}

impl ObjectStorage {
    pub(crate) fn new(store: Arc<dyn ObjectStore>, path: Path) -> Self {
        Self { store, path }
    }

    pub(crate) fn location(&self) -> String {
        self.path.to_string()
    }

    /// `None` when the object does not exist.
    pub(crate) async fn load(&self) -> anyhow::Result<Option<Loaded>> {
        let object = match self.store.get(&self.path).await {
            Ok(object) => object,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("cannot read {}", self.path)),
        };
        let version = UpdateVersion {
            e_tag: object.meta.e_tag.clone(),
            version: object.meta.version.clone(),
        };
        let bytes = object
            .bytes()
            .await
            .with_context(|| format!("cannot read {}", self.path))?;
        let text = String::from_utf8(bytes.to_vec())
            .with_context(|| format!("the object {} is not UTF-8", self.path))?;
        Ok(Some(Loaded {
            text,
            generation: Generation::Object(version),
        }))
    }

    pub(crate) async fn store(
        &self,
        json: Vec<u8>,
        if_generation_match: Generation,
    ) -> anyhow::Result<Uploaded> {
        let mode = match if_generation_match {
            Generation::Object(version) => PutMode::Update(version),
            Generation::Missing => PutMode::Create,
            Generation::File(_) => bail!("the object backend cannot use a file generation"),
        };
        match self
            .store
            .put_opts(
                &self.path,
                PutPayload::from(json),
                PutOptions {
                    mode,
                    attributes: Attributes::from_iter([(
                        Attribute::ContentType,
                        "application/json",
                    )]),
                    ..PutOptions::default()
                },
            )
            .await
        {
            Ok(_) => Ok(Uploaded::Written),
            Err(
                object_store::Error::Precondition { .. }
                | object_store::Error::AlreadyExists { .. },
            ) => Ok(Uploaded::Conflict),
            Err(error) => Err(error).with_context(|| format!("cannot write {}", self.path)),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{
        App, Apps,
        store::{Generation, Uploaded},
        test_support::{FakeRegistry, app},
    };

    #[tokio::test]
    async fn load_returns_the_apps_and_the_generation_of_the_object() {
        // Arrange
        let registry = FakeRegistry::run();
        registry
            .put(&json!([{ "appId": "a", "secret": "s", "isRelay": false }]))
            .await;

        // Act
        let snapshot = registry.store().load_snapshot().await.unwrap();

        // Assert
        assert_eq!(
            snapshot.document,
            Apps::new(vec![App {
                secret: "s".into(),
                ..app("a", None)
            }])
            .unwrap()
        );
        assert_eq!(
            snapshot.generation,
            Generation::Object(registry.generation().await)
        );
    }

    #[tokio::test]
    async fn store_reports_conflict_when_the_object_changed_since_load() {
        // Arrange
        let registry = FakeRegistry::run();
        registry.put(&json!([])).await;
        let store = registry.store();
        let snapshot = store.load_snapshot().await.unwrap();
        registry
            .put(&json!([{ "appId": "other", "secret": "s", "isRelay": false }]))
            .await;
        let apps = Apps::new(vec![app("a", Some("sub-1"))]).unwrap();

        // Act
        let stale = store.store(&apps, snapshot.generation).await.unwrap();
        let current = store.load_snapshot().await.unwrap();
        let written = store.store(&apps, current.generation).await.unwrap();

        // Assert
        assert_eq!(stale, Uploaded::Conflict);
        assert_eq!(
            registry.body().await,
            json!([{ "appId": "a", "secret": "a-secret", "isRelay": false, "sub": "sub-1" }])
        );
        assert_eq!(written, Uploaded::Written);
    }
}
