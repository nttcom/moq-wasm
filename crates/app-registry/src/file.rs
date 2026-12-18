use std::{
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
};

use anyhow::Context;
use tokio::sync::Mutex;

use crate::{
    app::Apps,
    store::{Generation, Snapshot, Uploaded},
};

pub(crate) struct RegistryFile {
    path: PathBuf,
}

static FILE_WRITE_LOCK: Mutex<()> = Mutex::const_new(());

impl RegistryFile {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(crate) async fn load(&self) -> anyhow::Result<Snapshot> {
        let bytes = self.read().await?;
        let text = std::str::from_utf8(&bytes)
            .with_context(|| format!("the registry file {} is not UTF-8", self.path.display()))?;
        Ok(Snapshot {
            apps: Apps::parse(text)?,
            generation: Generation::File(generation_of(&bytes)),
        })
    }

    pub(crate) async fn store(
        &self,
        apps: &Apps,
        if_generation_match: Generation,
    ) -> anyhow::Result<Uploaded> {
        let _guard = FILE_WRITE_LOCK.lock().await;
        let Generation::File(expected) = if_generation_match else {
            anyhow::bail!("the registry file backend cannot use an object store generation");
        };
        if generation_of(&self.read().await?) != expected {
            return Ok(Uploaded::Conflict);
        }
        let mut temporary = OsString::from(self.path.as_os_str());
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        tokio::fs::write(&temporary, apps.to_json()?)
            .await
            .with_context(|| format!("failed to write {}", temporary.display()))?;
        tokio::fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("failed to replace {}", self.path.display()))?;
        Ok(Uploaded::Written)
    }

    async fn read(&self) -> anyhow::Result<Vec<u8>> {
        tokio::fs::read(&self.path)
            .await
            .with_context(|| format!("failed to read the registry file {}", self.path.display()))
    }
}

fn generation_of(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{test_support::app, testing::TemporaryRegistryFile};

    #[tokio::test]
    async fn load_reads_the_apps_written_to_the_file() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        file.put(&json!([{ "appId": "a", "secret": "s", "isRelay": false }]));

        // Act
        let apps = file.store().load().await.unwrap();

        // Assert
        assert_eq!(apps.get("a").unwrap().secret, "s");
    }

    #[tokio::test]
    async fn load_reports_another_generation_after_the_contents_change() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        file.put(&json!([]));
        let store = file.store();
        let before = store.load_snapshot().await.unwrap().generation;

        // Act
        file.put(&json!([{ "appId": "a", "secret": "s", "isRelay": false }]));

        // Assert
        assert_ne!(store.load_snapshot().await.unwrap().generation, before);
    }

    #[tokio::test]
    async fn update_runs_the_change_again_when_the_file_changed_in_between() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        file.put(&json!([]));
        let mut attempts = 0;

        // Act
        file.store()
            .update(|apps| {
                attempts += 1;
                if attempts == 1 {
                    file.put(&json!([{ "appId": "other", "secret": "s", "isRelay": false }]));
                }
                apps.push(app("a", Some("sub-1")));
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(attempts, 2);
        assert_eq!(
            file.body(),
            json!([
                { "appId": "other", "secret": "s", "isRelay": false },
                { "appId": "a", "secret": "a-secret", "isRelay": false, "sub": "sub-1" },
            ])
        );
    }

    #[tokio::test]
    async fn concurrent_updates_keep_both_changes() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        file.put(&json!([]));
        let first = file.store();
        let second = file.store();

        // Act
        let (a, b) = tokio::join!(
            first.update(|apps| {
                apps.push(app("a", Some("one")));
                Ok(())
            }),
            second.update(|apps| {
                apps.push(app("b", Some("two")));
                Ok(())
            }),
        );

        // Assert
        a.unwrap();
        b.unwrap();
        assert_eq!(file.body().as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn load_fails_when_the_file_does_not_exist() {
        // Arrange
        let file = TemporaryRegistryFile::new();

        // Act / Assert
        assert!(file.store().load().await.is_err());
    }
}
