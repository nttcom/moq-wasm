use std::{
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    io::ErrorKind,
    path::PathBuf,
};

use anyhow::{Context, bail};
use tokio::sync::Mutex;

use crate::store::{Generation, Loaded, Uploaded};

pub(crate) struct DocumentFile {
    path: PathBuf,
}

static FILE_WRITE_LOCK: Mutex<()> = Mutex::const_new(());

impl DocumentFile {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(crate) fn location(&self) -> String {
        self.path.display().to_string()
    }

    /// `None` when the file does not exist.
    pub(crate) async fn load(&self) -> anyhow::Result<Option<Loaded>> {
        let Some(bytes) = self.read().await? else {
            return Ok(None);
        };
        let generation = Generation::File(generation_of(&bytes));
        let text = String::from_utf8(bytes)
            .with_context(|| format!("the file {} is not UTF-8", self.path.display()))?;
        Ok(Some(Loaded { text, generation }))
    }

    pub(crate) async fn store(
        &self,
        json: Vec<u8>,
        if_generation_match: Generation,
    ) -> anyhow::Result<Uploaded> {
        let _guard = FILE_WRITE_LOCK.lock().await;
        let current = self.read().await?;
        let unchanged = match if_generation_match {
            Generation::File(expected) => {
                current.is_some_and(|bytes| generation_of(&bytes) == expected)
            }
            Generation::Missing => current.is_none(),
            Generation::Object(_) => {
                bail!("the file backend cannot use an object store generation")
            }
        };
        if !unchanged {
            return Ok(Uploaded::Conflict);
        }
        let mut temporary = OsString::from(self.path.as_os_str());
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        tokio::fs::write(&temporary, json)
            .await
            .with_context(|| format!("failed to write {}", temporary.display()))?;
        tokio::fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("failed to replace {}", self.path.display()))?;
        Ok(Uploaded::Written)
    }

    async fn read(&self) -> anyhow::Result<Option<Vec<u8>>> {
        match tokio::fs::read(&self.path).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error)
                .with_context(|| format!("failed to read the file {}", self.path.display())),
        }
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

    use crate::{
        test_support::{Names, app},
        testing::TemporaryRegistryFile,
    };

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

    #[tokio::test]
    async fn the_first_update_creates_a_missing_document_file() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        let store = file.document_store::<Names>();
        let empty = store.load().await.unwrap();

        // Act
        store
            .update(|names| {
                names.push("a".into());
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(empty, Names(Vec::new()));
        assert_eq!(file.body(), json!(["a"]));
    }

    #[tokio::test]
    async fn creating_a_document_file_another_writer_created_first_runs_the_change_on_top_of_it() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        let mut attempts = 0;

        // Act
        file.document_store::<Names>()
            .update(|names| {
                attempts += 1;
                if attempts == 1 {
                    file.put(&json!(["other"]));
                }
                names.push("a".into());
                Ok(())
            })
            .await
            .unwrap();

        // Assert
        assert_eq!(attempts, 2);
        assert_eq!(file.body(), json!(["other", "a"]));
    }
}
