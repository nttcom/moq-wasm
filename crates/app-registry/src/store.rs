use std::{sync::Arc, time::Duration};

use anyhow::{Context, bail};
use object_store::{ClientOptions, UpdateVersion, gcp::GoogleCloudStorageBuilder, path::Path};

use crate::{
    app::{App, Apps},
    file::RegistryFile,
    location::Location,
    object_storage::ObjectStorage,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_UPDATE_ATTEMPTS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Generation {
    Object(UpdateVersion),
    File(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Uploaded {
    Written,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) apps: Apps,
    pub(crate) generation: Generation,
}

pub struct RegistryStore {
    backend: Backend,
}

enum Backend {
    ObjectStorage(Box<ObjectStorage>),
    File(RegistryFile),
}

impl RegistryStore {
    pub fn new(location: Location) -> anyhow::Result<Self> {
        let backend = match location {
            Location::CloudStorage { bucket, object } => {
                let store = GoogleCloudStorageBuilder::from_env()
                    .with_bucket_name(&bucket)
                    .with_client_options(ClientOptions::new().with_timeout(REQUEST_TIMEOUT))
                    .build()
                    .with_context(|| format!("cannot use bucket {bucket} for the app registry"))?;
                let path = Path::parse(&object)
                    .with_context(|| format!("{object} is not a valid app registry object path"))?;
                Backend::ObjectStorage(Box::new(ObjectStorage::new(Arc::new(store), path)))
            }
            Location::File(path) => Backend::File(RegistryFile::new(path)),
        };
        Ok(Self { backend })
    }

    #[cfg(test)]
    pub(crate) fn from_object_store(
        store: Arc<dyn object_store::ObjectStore>,
        object: &str,
    ) -> anyhow::Result<Self> {
        let path = Path::parse(object)?;
        Ok(Self {
            backend: Backend::ObjectStorage(Box::new(ObjectStorage::new(store, path))),
        })
    }

    pub async fn load(&self) -> anyhow::Result<Apps> {
        Ok(self.load_snapshot().await?.apps)
    }

    pub(crate) async fn load_snapshot(&self) -> anyhow::Result<Snapshot> {
        match &self.backend {
            Backend::ObjectStorage(object) => object.load().await,
            Backend::File(file) => file.load().await,
        }
    }

    /// Runs `change` on the latest apps and stores the result only if `change` altered them and no
    /// other writer stored the registry in between. When another writer did, it reloads and runs
    /// `change` again, at most five runs in total, so `change` must have no side effects beyond the
    /// apps it is given. Fails without storing when the registry does not exist, when `change` fails,
    /// when the changed apps break the rules `Apps::new` checks, or when all five runs conflict.
    pub async fn update<T>(
        &self,
        mut change: impl FnMut(&mut Vec<App>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        for _ in 0..MAX_UPDATE_ATTEMPTS {
            let snapshot = self.load_snapshot().await?;
            let mut apps = snapshot.apps.clone().into_vec();
            let outcome = change(&mut apps)?;
            let apps = Apps::new(apps)?;
            if apps == snapshot.apps {
                return Ok(outcome);
            }
            match self.store(&apps, snapshot.generation).await? {
                Uploaded::Written => return Ok(outcome),
                Uploaded::Conflict => continue,
            }
        }
        bail!("another writer kept changing the registry during {MAX_UPDATE_ATTEMPTS} attempts")
    }

    pub(crate) async fn store(
        &self,
        apps: &Apps,
        if_generation_match: Generation,
    ) -> anyhow::Result<Uploaded> {
        match &self.backend {
            Backend::ObjectStorage(object) => object.store(apps, if_generation_match).await,
            Backend::File(file) => file.store(apps, if_generation_match).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::test_support::{FakeRegistry, app};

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
}
