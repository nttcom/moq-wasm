use std::sync::Arc;

use anyhow::{Context, bail};
use object_store::{
    Attribute, Attributes, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload,
    UpdateVersion, path::Path,
};

use crate::{
    app::Apps,
    store::{Generation, Snapshot, Uploaded},
};

pub(crate) struct ObjectStorage {
    store: Arc<dyn ObjectStore>,
    path: Path,
}

impl ObjectStorage {
    pub(crate) fn new(store: Arc<dyn ObjectStore>, path: Path) -> Self {
        Self { store, path }
    }

    pub(crate) async fn load(&self) -> anyhow::Result<Snapshot> {
        let object = self
            .store
            .get(&self.path)
            .await
            .with_context(|| format!("cannot read {}", self.path))?;
        let version = UpdateVersion {
            e_tag: object.meta.e_tag.clone(),
            version: object.meta.version.clone(),
        };
        let bytes = object
            .bytes()
            .await
            .with_context(|| format!("cannot read {}", self.path))?;
        let text = std::str::from_utf8(&bytes)
            .with_context(|| format!("the registry object {} is not UTF-8", self.path))?;
        Ok(Snapshot {
            apps: Apps::parse(text)?,
            generation: Generation::Object(version),
        })
    }

    pub(crate) async fn store(
        &self,
        apps: &Apps,
        if_generation_match: Generation,
    ) -> anyhow::Result<Uploaded> {
        let Generation::Object(version) = if_generation_match else {
            bail!("the registry object backend cannot use a file generation");
        };
        let payload = PutPayload::from(apps.to_json()?);
        match self
            .store
            .put_opts(
                &self.path,
                payload,
                PutOptions {
                    mode: PutMode::Update(version),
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
            Err(object_store::Error::Precondition { .. }) => Ok(Uploaded::Conflict),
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
            snapshot.apps,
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
