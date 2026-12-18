use std::path::{Path as LocalPath, PathBuf};

use anyhow::{Context, Result};
use mediapack::Timestamp;
use object_store::{ObjectStoreExt, buffered::BufReader, path::Path};
use tokio::io::AsyncWriteExt;

use crate::{
    CompositeArgs,
    composite::{MemberFiles, composite_room},
    manifest::ManifestFile,
    recording::RecordedFile,
    room_state::CompositeState,
    store::{RecordingKey, RecordingStore},
    upload_task::{Upload, UploadTask},
};

pub(crate) const COMPOSITE_FILE_NAME: &str = "composite.mp4";

pub(crate) async fn run(args: CompositeArgs) -> Result<()> {
    let key = RecordingKey::new(&args.app, &args.id).context("--app and --id must not be empty")?;
    let store = RecordingStore::open(&args.store)?;
    store
        .write_composite(&key, &CompositeState::Composing)
        .await?;
    let work_dir = args.work_dir.join(&args.id);
    let result = composite(&store, &key, &work_dir).await;
    if let Err(error) = tokio::fs::remove_dir_all(&work_dir).await {
        tracing::warn!(file_path = %work_dir.display(), %error, "cannot remove the work directory");
    }
    let state = match &result {
        Ok(()) => CompositeState::Done,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "compositing failed");
            CompositeState::Failed(format!("{error:#}"))
        }
    };
    store.write_composite(&key, &state).await?;
    result
}

async fn composite(store: &RecordingStore, key: &RecordingKey, work_dir: &LocalPath) -> Result<()> {
    let id = key.id();
    let manifest = store
        .read_manifest(key)
        .await?
        .with_context(|| format!("recording {id} has no manifest"))?;
    tokio::fs::create_dir_all(work_dir)
        .await
        .with_context(|| format!("cannot create {}", work_dir.display()))?;
    let mut members = Vec::new();
    for member in manifest.members {
        members.push(MemberFiles {
            namespace: member.namespace,
            files: download_all(store, member.files, work_dir).await,
            screen_share: download_all(store, member.screen_share, work_dir).await,
        });
    }
    let output = work_dir.join(COMPOSITE_FILE_NAME);
    tracing::info!(recording_id = id, "compositing the room");
    composite_room(&members, &output).await?;
    let task = UploadTask::run(store.object_store());
    task.queue().upload(Upload {
        path: output,
        key: store.recording_dir(key).join(COMPOSITE_FILE_NAME),
    });
    anyhow::ensure!(
        task.finish().await.is_empty(),
        "cannot upload the composite"
    );
    tracing::info!(recording_id = id, "room composited");
    Ok(())
}

async fn download_all(
    store: &RecordingStore,
    listed: Vec<ManifestFile>,
    work_dir: &LocalPath,
) -> Vec<RecordedFile> {
    let mut files = Vec::new();
    for file in listed {
        let key = Path::from(file.key);
        let capture_origin = Timestamp::from_micros(file.capture_origin_us);
        let path = work_dir.join(key.as_ref().replace('/', "_"));
        match download(store, &key, &path).await {
            Ok(()) => files.push(RecordedFile {
                path,
                key: Some(key),
                capture_origin: Some(capture_origin),
            }),
            Err(error) => {
                tracing::warn!(object_key = %key, error = format!("{error:#}"), "leaving out a file that cannot be read");
            }
        }
    }
    files
}

async fn download(store: &RecordingStore, key: &Path, path: &PathBuf) -> Result<()> {
    let object_store = store.object_store();
    let meta = object_store.head(key).await?;
    let mut reader = BufReader::new(object_store, &meta);
    let mut file = tokio::fs::File::create(path)
        .await
        .with_context(|| format!("cannot create {}", path.display()))?;
    tokio::io::copy(&mut reader, &mut file).await?;
    file.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use object_store::PutPayload;
    use serde_json::json;
    use url::Url;

    use super::*;
    use crate::test_support::{scratch_dir, write_fixture_fmp4};

    #[tokio::test]
    async fn composites_the_files_of_the_manifest_into_the_store() {
        // Arrange: one participant's file in a directory store, plus a listed file that is gone
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let source = dir.join("a.mp4");
        write_fixture_fmp4(&source);
        let store = RecordingStore::open(&Url::from_directory_path(&store_dir).unwrap()).unwrap();
        let recording = RecordingKey::new("anon", "1").unwrap();
        let key = store.recording_dir(&recording).join("a.mp4");
        store
            .object_store()
            .put(&key, PutPayload::from(std::fs::read(&source).unwrap()))
            .await
            .unwrap();
        let manifest = json!({ "members": [{
            "namespace": "anon/room/a",
            "files": [
                { "key": key.as_ref(), "capture_origin_us": 1_700_000_000_000_000_u64 },
                { "key": "anon/recordings/1/gone.mp4", "capture_origin_us": 1_700_000_001_000_000_u64 },
            ],
        }] });
        std::fs::write(
            store_dir.join("anon/recordings/1/manifest.json"),
            manifest.to_string(),
        )
        .unwrap();
        let args = CompositeArgs {
            app: "anon".to_string(),
            id: "1".to_string(),
            store: Url::from_directory_path(&store_dir).unwrap(),
            work_dir: dir.join("work"),
        };

        // Act
        run(args).await.unwrap();

        // Assert
        let composite = store_dir.join("anon/recordings/1/composite.mp4").exists();
        let state = std::fs::read_to_string(store_dir.join("anon/state/1.composite.json")).unwrap();
        let work_left = dir.join("work/1").exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(composite);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
        assert!(!work_left);
    }
}
