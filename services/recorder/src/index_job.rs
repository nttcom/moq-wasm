//! `recorder index` and `recorder index-visual`.

use anyhow::{Context, Result, bail, ensure};

use crate::{
    IndexArgs, IndexTarget, SearchArgs, VisualIndexArgs,
    room_state::RoomRecord,
    search_index::{
        IndexOutcome, IndexableState, SearchIndex, index_recording, read_indexable_state,
    },
    store::{RecordingKey, RecordingStore},
    visual_index::index_visual_recording,
};

pub(crate) async fn run(args: IndexArgs) -> Result<()> {
    backfill(
        &args.target,
        &args.search,
        BackfillKind::Speech,
        index_recording,
    )
    .await
}

pub(crate) async fn run_visual(args: VisualIndexArgs) -> Result<()> {
    backfill(
        &args.target,
        &args.search,
        BackfillKind::Visual,
        async |store, key, state, search| {
            index_visual_recording(store, key, state, search, &args.work_dir).await
        },
    )
    .await
}

#[derive(Clone, Copy)]
enum BackfillKind {
    Speech,
    Visual,
}

impl BackfillKind {
    fn failure(self) -> &'static str {
        match self {
            Self::Speech => "search indexing failed",
            Self::Visual => "visual index failed",
        }
    }

    fn warn_failed(self, key: &RecordingKey, error: &anyhow::Error) {
        match self {
            Self::Speech => tracing::warn!(
                recording_id = %key.id(),
                error = format!("{error:#}"),
                "search indexing failed"
            ),
            Self::Visual => tracing::warn!(
                recording_id = %key.id(),
                error = format!("{error:#}"),
                "visual index failed"
            ),
        }
    }

    fn log_finished(self, indexed: usize, skipped: usize, failed: usize) {
        match self {
            Self::Speech => tracing::info!(
                indexed_count = indexed,
                skipped_count = skipped,
                failed_count = failed,
                "search backfill finished"
            ),
            Self::Visual => tracing::info!(
                indexed_count = indexed,
                skipped_count = skipped,
                failed_count = failed,
                "recording visual index backfill finished"
            ),
        }
    }

    fn id_skipped(self, id: &str) -> Result<()> {
        match self {
            Self::Speech => bail!("recording {id} has no transcript yet"),
            Self::Visual => Ok(()),
        }
    }
}

async fn backfill<F>(
    target: &IndexTarget,
    search: &SearchArgs,
    kind: BackfillKind,
    index: F,
) -> Result<()>
where
    F: AsyncFn(&RecordingStore, &RecordingKey, &RoomRecord, &SearchIndex) -> Result<IndexOutcome>,
{
    let search = search
        .to_index()?
        .context("--search-qdrant-url and --search-embedding-url are required for indexing")?;
    ensure!(!target.app.is_empty(), "--app must not be empty");
    let store = RecordingStore::open(&target.store)?;
    match (&target.id, target.all) {
        (Some(id), false) => {
            let key =
                RecordingKey::new(&target.app, id).context("--app or --id is not a recording's")?;
            let state = match read_indexable_state(&store, &key).await? {
                IndexableState::Finished(state) => state,
                IndexableState::Missing => bail!("recording {id} has no state"),
                IndexableState::Unfinished => bail!("recording {id} is not finished"),
            };
            match index(&store, &key, &state, &search).await? {
                IndexOutcome::Indexed => Ok(()),
                IndexOutcome::Skipped => kind.id_skipped(id),
            }
        }
        (None, true) => {
            let mut indexed = 0usize;
            let mut skipped = 0usize;
            let mut failed = 0usize;
            for key in store.app_recordings(&target.app).await? {
                let state = match read_indexable_state(&store, &key).await {
                    Ok(IndexableState::Finished(state)) => state,
                    Ok(IndexableState::Missing | IndexableState::Unfinished) => {
                        skipped += 1;
                        continue;
                    }
                    Err(error) => {
                        kind.warn_failed(&key, &error);
                        failed += 1;
                        continue;
                    }
                };
                match index(&store, &key, &state, &search).await {
                    Ok(IndexOutcome::Indexed) => indexed += 1,
                    Ok(IndexOutcome::Skipped) => skipped += 1,
                    Err(error) => {
                        kind.warn_failed(&key, &error);
                        failed += 1;
                    }
                }
            }
            kind.log_finished(indexed, skipped, failed);
            ensure!(failed == 0, "{} for {failed} recording(s)", kind.failure());
            Ok(())
        }
        _ => bail!("give either --id <id> or --all"),
    }
}

#[cfg(test)]
mod tests {
    use object_store::{ObjectStoreExt, PutPayload};
    use url::Url;

    use super::*;
    use crate::{
        room_state::{RecordingFormat, RoomState},
        search_index::EMBEDDING_DIMENSIONS,
        test_support::{
            fake_search_server, recorded_video_archive, room_record, room_record_key, scratch_dir,
            stored_room_in,
        },
    };

    fn search_args(server_url: &str) -> SearchArgs {
        SearchArgs {
            search_qdrant_url: Some(Url::parse(server_url).unwrap()),
            search_embedding_url: Some(Url::parse(server_url).unwrap()),
            search_qdrant_api_key: Some("testkey".to_string()),
        }
    }

    #[tokio::test]
    async fn index_id_fails_for_an_mp4_recording_without_a_transcript() {
        // Arrange: a finished MP4 recording with no transcript.json
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let root = scratch_dir();
        let store_url = Url::from_directory_path(&root).unwrap();
        RecordingStore::open(&store_url)
            .unwrap()
            .write_state(&room_record(RoomState::Finished))
            .await
            .unwrap();
        let args = IndexArgs {
            target: IndexTarget {
                app: "anon".to_string(),
                id: Some("id".to_string()),
                all: false,
                store: store_url,
            },
            search: SearchArgs {
                search_qdrant_url: Some(Url::parse(&server.url).unwrap()),
                search_embedding_url: Some(Url::parse(&server.url).unwrap()),
                search_qdrant_api_key: None,
            },
        };

        // Act
        let error = run(args).await.unwrap_err();

        // Assert: the command fails instead of skipping quietly, and sends no request
        assert_eq!(error.to_string(), "recording id has no transcript yet");
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn search_backfill_skips_an_empty_finished_moq_room() {
        // Arrange: a finished MoQ recording whose manifest lists no members
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let root = scratch_dir();
        let store = RecordingStore::open(&Url::from_directory_path(&root).unwrap()).unwrap();
        let mut record = room_record(RoomState::Finished);
        record.format = RecordingFormat::Moq;
        store.write_state(&record).await.unwrap();
        let recording_dir = root.join("anon/recordings/id");
        std::fs::create_dir_all(&recording_dir).unwrap();
        std::fs::write(
            recording_dir.join("manifest.json"),
            r#"{"version":2,"format":"moq","started_at_ms":"1700000000000","members":[]}"#,
        )
        .unwrap();
        let args = IndexArgs {
            target: IndexTarget {
                app: "anon".to_string(),
                id: None,
                all: true,
                store: Url::from_directory_path(&root).unwrap(),
            },
            search: SearchArgs {
                search_qdrant_url: Some(Url::parse(&server.url).unwrap()),
                search_embedding_url: Some(Url::parse(&server.url).unwrap()),
                search_qdrant_api_key: None,
            },
        };

        // Act
        run(args).await.unwrap();

        // Assert: skipped instead of failing, with no request to the server
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn index_all_counts_an_unreadable_state_as_a_failure_and_continues() {
        // Arrange: two listed recordings whose state is malformed JSON
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let root = scratch_dir();
        std::fs::create_dir_all(root.join("app/state")).unwrap();
        for id in ["1", "2"] {
            std::fs::write(root.join(format!("app/state/{id}.json")), "{").unwrap();
            let recording = root.join(format!("app/recordings/{id}"));
            std::fs::create_dir_all(&recording).unwrap();
            std::fs::write(recording.join("manifest.json"), "{}").unwrap();
        }
        let args = IndexArgs {
            target: IndexTarget {
                app: "app".to_string(),
                id: None,
                all: true,
                store: Url::from_directory_path(&root).unwrap(),
            },
            search: SearchArgs {
                search_qdrant_url: Some(Url::parse(&server.url).unwrap()),
                search_embedding_url: Some(Url::parse(&server.url).unwrap()),
                search_qdrant_api_key: None,
            },
        };

        // Act
        let error = run(args).await.unwrap_err();

        // Assert: both failures are counted and nothing reached the embedding or Qdrant server
        assert_eq!(
            error.to_string(),
            "search indexing failed for 2 recording(s)"
        );
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn indexes_moq_video_frames_on_the_media_clock() {
        // Arrange: a MoQ archive whose video starts 2 s into the recording
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let store = RecordingStore::open(&Url::from_directory_path(&store_dir).unwrap()).unwrap();
        stored_room_in(
            &store,
            vec![("anon/room/alice", vec![recorded_video_archive(2_000_000)])],
        )
        .await;
        let mut record = room_record(RoomState::Finished);
        record.format = RecordingFormat::Moq;
        store.write_state(&record).await.unwrap();
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let args = VisualIndexArgs {
            target: IndexTarget {
                app: "anon".to_string(),
                id: Some("id".to_string()),
                all: false,
                store: Url::from_directory_path(&store_dir).unwrap(),
            },
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        run_visual(args).await.unwrap();

        // Assert: the point keeps media time and the MoQ source name
        let requests = server.requests.lock().unwrap().clone();
        let upsert = requests
            .iter()
            .find(|request| request.uri.ends_with("/points?wait=true"))
            .unwrap();
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["payload"]["kind"], "visual");
        assert_eq!(points[0]["payload"]["source"], "anon/room/alice/camera");
        let start_ms = points[0]["payload"]["start_ms"].as_u64().unwrap();
        assert!((2_000..3_000).contains(&start_ms), "{start_ms}");
        assert_eq!(points[0]["payload"]["recorded_at"], 1_700_000_000_000_u64);
        let thumbnail = points[0]["payload"]["thumbnail"].as_str().unwrap();
        assert!(!thumbnail.contains('/'), "{thumbnail}");
        assert!(
            store
                .read_frame(&room_record_key(), thumbnail)
                .await
                .unwrap()
                .is_some()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn visual_backfill_skips_unfinished_and_medialess_recordings_and_counts_failures() {
        // Arrange: one malformed state, one unfinished recording and one finished
        // recording with no media (as an E2EE MP4 recording leaves)
        let dir = scratch_dir();
        let root = dir.join("store");
        let store = RecordingStore::open(&Url::from_directory_path(&root).unwrap()).unwrap();
        std::fs::create_dir_all(root.join("app/state")).unwrap();
        std::fs::write(root.join("app/state/1.json"), "{").unwrap();
        std::fs::create_dir_all(root.join("app/recordings/1")).unwrap();
        for (id, state) in [("2", RoomState::Recording), ("3", RoomState::Finished)] {
            let mut record = room_record(state);
            record.id = id.to_string();
            record.namespace_prefix = "app/room".to_string();
            store.write_state(&record).await.unwrap();
            std::fs::create_dir_all(root.join(format!("app/recordings/{id}"))).unwrap();
            std::fs::write(
                root.join(format!("app/recordings/{id}/manifest.json")),
                r#"{"members":[]}"#,
            )
            .unwrap();
        }
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let args = VisualIndexArgs {
            target: IndexTarget {
                app: "app".to_string(),
                id: None,
                all: true,
                store: Url::from_directory_path(&root).unwrap(),
            },
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        let error = run_visual(args).await.unwrap_err();

        // Assert: only the unreadable state fails; no request reached the server
        assert_eq!(error.to_string(), "visual index failed for 1 recording(s)");
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn visual_backfill_skips_an_empty_finished_moq_room() {
        // Arrange: a finished MoQ recording whose manifest lists no members
        let dir = scratch_dir();
        let root = dir.join("store");
        let store = RecordingStore::open(&Url::from_directory_path(&root).unwrap()).unwrap();
        let key = room_record_key();
        let mut record = room_record(RoomState::Finished);
        record.format = RecordingFormat::Moq;
        store.write_state(&record).await.unwrap();
        let manifest = serde_json::json!({"version": 2, "format": "moq", "started_at_ms": "1700000000000", "members": []});
        store
            .object_store()
            .put(
                &store.recording_dir(&key).join("manifest.json"),
                PutPayload::from(manifest.to_string()),
            )
            .await
            .unwrap();
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let args = VisualIndexArgs {
            target: IndexTarget {
                app: "anon".to_string(),
                id: None,
                all: true,
                store: Url::from_directory_path(&root).unwrap(),
            },
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        run_visual(args).await.unwrap();

        // Assert: skipped instead of failing, with no request to the server
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
