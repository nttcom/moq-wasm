use std::path::Path as LocalPath;

use anyhow::{Context, Result};

use crate::{
    CompositeArgs, Logged,
    composite::{MemberFiles, composite_room},
    manifest::download_all,
    room_state::JobState,
    store::{RecordingKey, RecordingStore},
    upload_task::{Upload, UploadFormat, UploadTask},
    work_dir::{create_work_dir, job_work_dir, remove_work_dir},
};

pub(crate) const COMPOSITE_FILE_NAME: &str = "composite.mp4";

pub(crate) async fn run(args: CompositeArgs) -> Result<()> {
    let key = RecordingKey::new(&args.app, &args.id).context("--app and --id must not be empty")?;
    let store = RecordingStore::open(&args.store)?;
    store.write_composite(&key, &JobState::Running).await?;
    let work_dir = job_work_dir(&args.work_dir, &args.id, "composite");
    let result = composite(&store, &key, &work_dir).await;
    remove_work_dir(&work_dir).await;
    let state = match &result {
        Ok(()) => JobState::Done,
        Err(error) => {
            tracing::error!(
                recording_id = key.id(),
                error = format!("{error:#}"),
                "compositing failed"
            );
            JobState::Failed(format!("{error:#}"))
        }
    };
    store.write_composite(&key, &state).await?;
    result.map_err(|error| Logged(error).into())
}

async fn composite(store: &RecordingStore, key: &RecordingKey, work_dir: &LocalPath) -> Result<()> {
    let id = key.id();
    let manifest = store.read_manifest(key).await?;
    create_work_dir(work_dir).await?;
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
    let task = UploadTask::run(store.object_store(), Some(key.id()));
    task.queue().upload(Upload {
        path: output,
        key: store.recording_dir(key).join(COMPOSITE_FILE_NAME),
        format: UploadFormat::ProgressiveMp4,
    });
    anyhow::ensure!(
        task.finish().await.is_empty(),
        "cannot upload the composite"
    );
    tracing::info!(recording_id = id, "room composited");
    Ok(())
}

#[cfg(test)]
mod tests {
    use object_store::{ObjectStoreExt, PutPayload};
    use serde_json::json;
    use url::Url;

    use super::*;
    use crate::test_support::{
        ErrorLogs, scratch_dir, write_fixture_fmp4, write_fixture_progressive,
    };

    #[tokio::test]
    async fn a_failed_composite_logs_the_recording_it_belongs_to() {
        // Arrange: a recording without a manifest
        let dir = scratch_dir();
        let args = CompositeArgs {
            app: "anon".to_string(),
            id: "1".to_string(),
            store: Url::from_directory_path(dir.join("store")).unwrap(),
            work_dir: dir.join("work"),
        };
        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = run(args).await;

        // Assert
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
        assert_eq!(
            errors.take(),
            [("compositing failed".to_string(), Some("1".to_string()))]
        );
    }

    #[tokio::test]
    async fn composites_the_files_of_the_manifest_into_the_store() {
        for progressive in [false, true] {
            // Arrange: one participant's file in a directory store, plus a listed file that is gone
            let dir = scratch_dir();
            let store_dir = dir.join("store");
            let source = dir.join("a.mp4");
            if progressive {
                write_fixture_progressive(&source).await;
            } else {
                write_fixture_fmp4(&source);
            }
            let store =
                RecordingStore::open(&Url::from_directory_path(&store_dir).unwrap()).unwrap();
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
                    { "key": store.recording_dir(&recording).join("gone.mp4").as_ref(), "capture_origin_us": 1_700_000_001_000_000_u64 },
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
            let state =
                std::fs::read_to_string(store_dir.join("anon/state/1.composite.json")).unwrap();
            let work_left = dir.join("work/1/composite").exists();
            let recording_dir_left = dir.join("work/1").is_dir();
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(composite, "progressive member: {progressive}");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&state).unwrap(),
                json!({ "state": "done", "error": null }),
                "progressive member: {progressive}"
            );
            assert!(!work_left);
            assert!(recording_dir_left);
        }
    }
}
