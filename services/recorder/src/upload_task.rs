use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use object_store::{ObjectStore, buffered::BufWriter, path::Path};
use tokio::{io::AsyncWriteExt, sync::mpsc, task::JoinHandle};

/// Objects carry no attributes, since a `file://` store cannot hold them.
pub(crate) struct Upload {
    pub(crate) path: PathBuf,
    pub(crate) key: Path,
}

pub(crate) struct UploadTask {
    handle: JoinHandle<Vec<PathBuf>>,
    upload_sender: Option<mpsc::UnboundedSender<Upload>>,
}

impl UploadTask {
    pub(crate) fn run(store: Arc<dyn ObjectStore>) -> Self {
        let (upload_sender, mut upload_receiver) = mpsc::unbounded_channel::<Upload>();
        let handle = tokio::spawn(async move {
            let mut failed = Vec::new();
            while let Some(upload) = upload_receiver.recv().await {
                match upload_file(&store, &upload).await {
                    Ok(()) => tracing::info!(object_key = %upload.key, "uploaded"),
                    Err(error) => {
                        tracing::error!(
                            file_path = %upload.path.display(),
                            object_key = %upload.key,
                            error = format!("{error:#}"),
                            "upload failed; the file stays on disk"
                        );
                        failed.push(upload.path);
                    }
                }
            }
            failed
        });
        Self {
            handle,
            upload_sender: Some(upload_sender),
        }
    }

    pub(crate) fn queue(&self) -> UploadQueue {
        let Some(sender) = &self.upload_sender else {
            unreachable!("only `finish` clears the sender, and it consumes the task");
        };
        UploadQueue(sender.downgrade())
    }

    pub(crate) async fn finish(mut self) -> Vec<PathBuf> {
        self.upload_sender = None;
        (&mut self.handle).await.unwrap_or_else(|error| {
            tracing::error!(%error, "upload task failed");
            Vec::new()
        })
    }
}

#[derive(Clone)]
pub(crate) struct UploadQueue(mpsc::WeakUnboundedSender<Upload>);

impl UploadQueue {
    pub(crate) fn upload(&self, upload: Upload) {
        let queued = match self.0.upgrade() {
            Some(sender) => sender.send(upload).map_err(|error| error.0),
            None => Err(upload),
        };
        if let Err(upload) = queued {
            tracing::error!(file_path = %upload.path.display(), "upload task gone; the file stays on disk");
        }
    }
}

async fn upload_file(store: &Arc<dyn ObjectStore>, upload: &Upload) -> Result<()> {
    let mut file = tokio::fs::File::open(&upload.path)
        .await
        .with_context(|| format!("cannot open {}", upload.path.display()))?;
    let mut writer = BufWriter::new(Arc::clone(store), upload.key.clone());
    if let Err(error) = tokio::io::copy(&mut file, &mut writer).await {
        if let Err(abort) = writer.abort().await {
            tracing::warn!(object_key = %upload.key, error = %abort, "cannot abort the partial upload");
        }
        return Err(error).with_context(|| format!("cannot upload {}", upload.key));
    }
    writer
        .shutdown()
        .await
        .with_context(|| format!("cannot upload {}", upload.key))?;
    tokio::fs::remove_file(&upload.path)
        .await
        .with_context(|| format!("uploaded, but cannot delete {}", upload.path.display()))
}

impl Drop for UploadTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::{fmt, time::Duration};

    use futures_util::stream::BoxStream;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult,
        Result as StoreResult, local::LocalFileSystem, memory::InMemory,
    };

    use super::*;
    use crate::test_support::scratch_dir;

    #[derive(Debug)]
    struct FailingStore {
        inner: InMemory,
        fail: Path,
    }

    impl fmt::Display for FailingStore {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "FailingStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for FailingStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> StoreResult<PutResult> {
            if location == &self.fail {
                return Err(object_store::Error::Generic {
                    store: "test",
                    source: "completion failed".into(),
                });
            }
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> StoreResult<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(&self, location: &Path, options: GetOptions) -> StoreResult<GetResult> {
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, StoreResult<Path>>,
        ) -> BoxStream<'static, StoreResult<Path>> {
            self.inner.delete_stream(locations)
        }

        fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, StoreResult<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(&self, prefix: Option<&Path>) -> StoreResult<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> StoreResult<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn keeps_uploading_after_a_failed_upload_completion() {
        // Arrange
        let dir = scratch_dir();
        let failed_path = dir.join("rec-1.mp4");
        let next_path = dir.join("rec-2.mp4");
        tokio::fs::write(&failed_path, b"first").await.unwrap();
        tokio::fs::write(&next_path, b"second").await.unwrap();
        let failed_key = Path::from("recordings/anon/live/1.mp4");
        let next_key = Path::from("recordings/anon/live/2.mp4");
        let store = Arc::new(FailingStore {
            inner: InMemory::new(),
            fail: failed_key.clone(),
        });
        let task = UploadTask::run(store.clone());
        let queue = task.queue();

        // Act
        queue.upload(Upload {
            path: failed_path.clone(),
            key: failed_key,
        });
        queue.upload(Upload {
            path: next_path.clone(),
            key: next_key.clone(),
        });
        let failed = task.finish().await;

        // Assert: the failed upload is reported, the next one succeeds
        assert_eq!(failed, vec![failed_path.clone()]);
        assert!(failed_path.exists());
        assert!(!next_path.exists());
        let uploaded = store.get(&next_key).await.unwrap().bytes().await.unwrap();
        assert_eq!(&uploaded[..], b"second");
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn uploads_a_closed_file_and_deletes_it() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("rec-1.mp4");
        tokio::fs::write(&path, b"fragmented mp4").await.unwrap();
        let store = Arc::new(InMemory::new());
        let task = UploadTask::run(store.clone());
        let key = Path::from("recordings/anon/live/1700000000000-1.mp4");

        // Act
        task.queue().upload(Upload {
            path: path.clone(),
            key: key.clone(),
        });
        let failed = task.finish().await;

        // Assert
        assert!(failed.is_empty());
        let object = store.get(&key).await.unwrap();
        assert_eq!(&object.bytes().await.unwrap()[..], b"fragmented mp4");
        assert!(!path.exists());
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn finish_returns_while_a_queue_is_still_held() {
        // Arrange
        let store = Arc::new(InMemory::new());
        let task = UploadTask::run(store);
        let queue = task.queue();

        // Act
        let finished = tokio::time::timeout(Duration::from_secs(5), task.finish()).await;

        // Assert
        assert_eq!(finished, Ok(vec![]));
        drop(queue);
    }

    #[tokio::test]
    async fn uploads_into_a_directory_store() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("rec-1.mp4");
        tokio::fs::write(&path, b"fragmented mp4").await.unwrap();
        let store_dir = dir.join("store");
        tokio::fs::create_dir(&store_dir).await.unwrap();
        let store = Arc::new(LocalFileSystem::new_with_prefix(&store_dir).unwrap());
        let task = UploadTask::run(store);

        // Act
        task.queue().upload(Upload {
            path: path.clone(),
            key: Path::from("1/anon/live/1700000000000-1.mp4"),
        });
        let failed = task.finish().await;

        // Assert
        let uploaded = std::fs::read(store_dir.join("1/anon/live/1700000000000-1.mp4")).unwrap();
        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert!(failed.is_empty());
        assert_eq!(uploaded, b"fragmented mp4");
    }
}
