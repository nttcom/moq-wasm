use std::{path::Path as LocalPath, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use broadcast::selection::{self, AudioChoice, SourceChoice, TrackChoice, VideoChoice};
use mediapack::{
    Timestamp,
    loc::{self, LocObject},
};
use msf::{CATALOG_TRACK_NAME, Catalog, KnownTrackRole};
use transcode::{EventSource, SampledFrame};

use crate::{
    VisualIndexArgs,
    archive_reader::{StoredRecording, StoredTrack},
    composite::{Kind, MemberFiles, PlacedFiles, events, placed_files, room_origin},
    manifest::download_all_strict,
    recorder::Content,
    room_recording::is_under,
    room_state::{RecordingFormat, RoomRecord},
    search_index::{SearchIndex, VisualPoint, indexable},
    store::{RecordingKey, RecordingStore},
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
const MAX_FRAME_SIDE: u32 = 512;
const DUPLICATE_THRESHOLD: f32 = 0.08;
const LUMA_WIDTH: usize = 64;
const LUMA_HEIGHT: usize = 36;
const LUMA_BYTES: usize = LUMA_WIDTH * LUMA_HEIGHT;

fn luma_difference(a: &[u8], b: &[u8]) -> f32 {
    debug_assert_eq!(a.len(), LUMA_BYTES);
    debug_assert_eq!(b.len(), LUMA_BYTES);
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(&left, &right)| u64::from(left.abs_diff(right)))
        .sum();
    sum as f32 / (LUMA_BYTES as f32 * 255.0)
}

/// Indices of frames to keep: the first is always kept, and a later frame is
/// kept only when its 64x36 luma differs from the last kept frame by at least
/// 0.08 mean absolute difference (normalised to 0..1).
pub(crate) fn distinct_indices(lumas: &[&[u8]]) -> Vec<usize> {
    let mut kept = Vec::new();
    let mut last: Option<&[u8]> = None;
    for (index, &luma) in lumas.iter().enumerate() {
        let Some(previous) = last else {
            kept.push(index);
            last = Some(luma);
            continue;
        };
        if luma_difference(previous, luma) >= DUPLICATE_THRESHOLD {
            kept.push(index);
            last = Some(luma);
        }
    }
    kept
}

fn keep_distinct(frames: Vec<SampledFrame>) -> Vec<SampledFrame> {
    let lumas: Vec<&[u8]> = frames.iter().map(|frame| frame.luma.as_slice()).collect();
    let mut keep = vec![false; frames.len()];
    for index in distinct_indices(&lumas) {
        keep[index] = true;
    }
    frames
        .into_iter()
        .zip(keep)
        .filter_map(|(frame, keep)| keep.then_some(frame))
        .collect()
}

fn source_slug(source: &str) -> String {
    source
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn source_name(namespace: &str, content: Content) -> String {
    let content = match content {
        Content::Camera => "camera",
        Content::ScreenShare => "screen_share",
    };
    format!("{namespace}/{content}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VisualIndexOutcome {
    Indexed,
    Skipped,
}

/// Indexes the video frames of a finished recording. The room comes from the
/// stored recording state, and `recorded_at` from the manifest's `started_at_ms`
/// for MoQ or the room's earliest capture origin for MP4.
pub(crate) async fn index_visual_recording(
    store: &RecordingStore,
    key: &RecordingKey,
    search: &SearchIndex,
    work_root: &LocalPath,
) -> Result<VisualIndexOutcome> {
    let state = store
        .read_state(key)
        .await?
        .with_context(|| format!("recording {} has no state", key.id()))?;
    if !indexable(&state) {
        return Ok(VisualIndexOutcome::Skipped);
    }
    let work_dir = work_root.join(key.id());
    let result = index_sources(store, key, &state, search, &work_dir).await;
    if let Err(error) = tokio::fs::remove_dir_all(&work_dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(file_path = %work_dir.display(), %error, "cannot remove the work directory");
    }
    result
}

async fn index_sources(
    store: &RecordingStore,
    key: &RecordingKey,
    state: &RoomRecord,
    search: &SearchIndex,
    work_dir: &LocalPath,
) -> Result<VisualIndexOutcome> {
    let (sources, recorded_at_ms) = match state.format {
        RecordingFormat::Mp4 => match mp4_sources(store, key, work_dir).await? {
            Some(found) => found,
            None => {
                tracing::warn!(
                    recording_id = %key.id(),
                    "visual index skipped because the recording has no media"
                );
                return Ok(VisualIndexOutcome::Skipped);
            }
        },
        RecordingFormat::Moq => {
            let recording = StoredRecording::open(store, key, &state.namespace_prefix).await?;
            (
                moq_video_sources(&recording).await?,
                recording.started_at_ms,
            )
        }
    };
    let mut sampled_frame_count = 0usize;
    let mut kept_frame_count = 0usize;
    let mut pending = Vec::new();
    let mut jpegs = Vec::new();
    for (source, events) in sources {
        let frames = tokio::task::spawn_blocking(move || {
            transcode::sample_frames(events, SAMPLE_INTERVAL, MAX_FRAME_SIDE)
        })
        .await??;
        sampled_frame_count += frames.len();
        let kept = keep_distinct(frames);
        kept_frame_count += kept.len();
        let slug = source_slug(&source);
        for frame in kept {
            let start_ms = frame.timestamp_us / 1_000;
            let name = format!("{start_ms}-{slug}.jpg");
            let thumbnail = store.write_frame(key, &name, &frame.jpeg).await?;
            pending.push((start_ms, source.clone(), thumbnail));
            jpegs.push(frame.jpeg);
        }
    }
    let vectors = search.embed_images(&jpegs).await?;
    let points: Vec<VisualPoint> = pending
        .into_iter()
        .zip(vectors)
        .map(|((start_ms, source, thumbnail), vector)| VisualPoint {
            vector,
            start_ms,
            source,
            thumbnail,
        })
        .collect();
    search
        .replace_visual(key, &state.namespace_prefix, recorded_at_ms, &points)
        .await?;
    tracing::info!(
        recording_id = %key.id(),
        sampled_frame_count,
        kept_frame_count,
        indexed_frame_count = points.len(),
        "recording visual index finished"
    );
    Ok(VisualIndexOutcome::Indexed)
}

async fn mp4_sources(
    store: &RecordingStore,
    key: &RecordingKey,
    work_dir: &LocalPath,
) -> Result<Option<(Vec<(String, EventSource)>, u64)>> {
    let manifest = store
        .read_manifest(key)
        .await?
        .with_context(|| format!("recording {} has no manifest", key.id()))?;
    tokio::fs::create_dir_all(work_dir)
        .await
        .with_context(|| format!("cannot create {}", work_dir.display()))?;
    let mut members = Vec::new();
    for member in manifest.members {
        members.push(MemberFiles {
            namespace: member.namespace,
            files: download_all_strict(store, member.files, work_dir).await?,
            screen_share: download_all_strict(store, member.screen_share, work_dir).await?,
        });
    }
    let Some(origin) = room_origin(&members) else {
        return Ok(None);
    };
    let mut sources = Vec::new();
    for member in &members {
        let (camera, _) = placed_files(&member.files, origin).await?;
        if let Some(events) = events(camera, Kind::Video) {
            sources.push((source_name(&member.namespace, Content::Camera), events));
        }
        let (screen_share, _) = placed_files(&member.screen_share, origin).await?;
        if let Some(events) = events(screen_share, Kind::Video) {
            sources.push((source_name(&member.namespace, Content::ScreenShare), events));
        }
    }
    Ok(Some((sources, origin.micros() / 1_000)))
}

async fn moq_video_sources(recording: &StoredRecording) -> Result<Vec<(String, EventSource)>> {
    let mut sources = Vec::new();
    for namespace in recording.namespaces() {
        let tracks: Vec<&StoredTrack> = recording
            .tracks
            .iter()
            .filter(|track| track.namespace == namespace)
            .map(AsRef::as_ref)
            .collect();
        let Some(first) = tracks.first() else {
            continue;
        };
        if is_under(&recording.room, &first.source_namespace, "bots") {
            continue;
        }
        let Some(video) = video_events(recording, &tracks).await? else {
            continue;
        };
        sources.push((source_name(&first.source_namespace, first.content), video));
    }
    Ok(sources)
}

async fn video_events(
    recording: &StoredRecording,
    tracks: &[&StoredTrack],
) -> Result<Option<EventSource>> {
    let Some(catalog_track) = tracks.iter().find(|track| track.name == CATALOG_TRACK_NAME) else {
        return Ok(None);
    };
    let catalogs: Vec<Catalog> = recording
        .documents(catalog_track, |payload| serde_json::from_slice(payload))
        .await?;
    let mut selected = None;
    for catalog in catalogs.iter().rev() {
        for listed in catalog.loc_tracks() {
            if !listed.has_role(KnownTrackRole::Video) {
                continue;
            }
            let Some(track) = tracks.iter().find(|track| track.name == listed.name) else {
                continue;
            };
            let Some(video) = selection::select_video(
                catalog,
                TrackChoice {
                    source: SourceChoice::Main,
                    video: VideoChoice::Named(&listed.name),
                    audio: AudioChoice::Off,
                },
            )?
            else {
                continue;
            };
            selected = Some((*track, video.codec));
            break;
        }
        if selected.is_some() {
            break;
        }
    }
    let Some((track, codec)) = selected else {
        return Ok(None);
    };
    let mut demuxer = loc::Demuxer::video(codec).with_capture_origin(Timestamp::ZERO);
    let mut events = Vec::new();
    for object in recording.track_objects(track).await? {
        let object = LocObject {
            extensions: loc::from_extension_headers(&object.extension_headers),
            payload: object.payload,
        };
        events.extend(demuxer.push(&object)?);
    }
    Ok(Some(Box::new(events.into_iter().map(Ok))))
}

pub(crate) async fn run(args: VisualIndexArgs) -> Result<()> {
    let search = SearchIndex::from_args(&args.search)?
        .context("--search-qdrant-url and --search-embedding-url are required for indexing")?;
    ensure!(!args.app.is_empty(), "--app must not be empty");
    let store = RecordingStore::open(&args.store)?;
    match (&args.id, args.all) {
        (Some(id), false) => {
            let key =
                RecordingKey::new(&args.app, id).context("--app and --id must not be empty")?;
            let state = store
                .read_state(&key)
                .await?
                .with_context(|| format!("recording {id} has no state"))?;
            ensure!(indexable(&state), "recording {id} is not finished");
            index_visual_recording(&store, &key, &search, &args.work_dir).await?;
            Ok(())
        }
        (None, true) => {
            let mut indexed = 0usize;
            let mut skipped = 0usize;
            let mut failed = 0usize;
            for key in store.app_recordings(&args.app).await? {
                let state = match store.read_state(&key).await {
                    Ok(Some(state)) => state,
                    Ok(None) => {
                        skipped += 1;
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(
                            recording_id = %key.id(),
                            error = format!("{error:#}"),
                            "visual index failed"
                        );
                        failed += 1;
                        continue;
                    }
                };
                if !indexable(&state) {
                    skipped += 1;
                    continue;
                }
                match index_visual_recording(&store, &key, &search, &args.work_dir).await {
                    Ok(VisualIndexOutcome::Indexed) => indexed += 1,
                    Ok(VisualIndexOutcome::Skipped) => skipped += 1,
                    Err(error) => {
                        tracing::warn!(
                            recording_id = %key.id(),
                            error = format!("{error:#}"),
                            "visual index failed"
                        );
                        failed += 1;
                    }
                }
            }
            tracing::info!(
                indexed_count = indexed,
                skipped_count = skipped,
                failed_count = failed,
                "recording visual index backfill finished"
            );
            ensure!(failed == 0, "visual index failed for {failed} recording(s)");
            Ok(())
        }
        _ => bail!("give either --id <id> or --all"),
    }
}

#[cfg(test)]
mod tests {
    use object_store::{ObjectStoreExt, PutPayload};
    use proptest::prelude::*;

    use super::*;
    use crate::{
        SearchArgs,
        room_state::RoomState,
        search_index::EMBEDDING_DIMENSIONS,
        test_support::{
            fake_search_server, recorded_video_archive, room_record, room_record_key, scratch_dir,
            stored_room_in, write_fixture_fmp4,
        },
    };

    const ORIGIN_US: u64 = 1_700_000_000_000_000;

    fn luma(value: u8) -> Vec<u8> {
        vec![value; LUMA_BYTES]
    }

    fn luma_with_changed_pixels(count: usize) -> Vec<u8> {
        let mut frame = vec![0u8; LUMA_BYTES];
        frame[..count].fill(255);
        frame
    }

    #[test]
    fn keeps_the_first_frame_and_drops_identical_ones() {
        // Arrange
        let first = luma(10);
        let same = luma(10);

        // Act
        let kept = distinct_indices(&[first.as_slice(), same.as_slice(), same.as_slice()]);

        // Assert
        assert_eq!(kept, [0]);
        assert!(distinct_indices(&[]).is_empty());
        assert_eq!(distinct_indices(&[first.as_slice()]), [0]);
    }

    #[test]
    fn keeps_frames_at_or_above_the_threshold_and_drops_those_below() {
        // Arrange: 184/2304 = 0.0799 is below 0.08, 185/2304 = 0.0803 is above
        let base = luma(0);
        let below = luma_with_changed_pixels(184);
        let above = luma_with_changed_pixels(185);

        // Act
        let dropped = distinct_indices(&[base.as_slice(), below.as_slice()]);
        let kept = distinct_indices(&[base.as_slice(), above.as_slice()]);

        // Assert
        assert_eq!(dropped, [0]);
        assert_eq!(kept, [0, 1]);
    }

    #[test]
    fn compares_with_the_last_kept_frame() {
        // Arrange: the middle frame differs from the first by 100 pixels (dropped),
        // and the last differs from the first by another 100 pixels (dropped) while
        // differing from the middle by 200 pixels (kept if compared with the middle)
        let first = luma(0);
        let middle = luma_with_changed_pixels(100);
        let mut last = vec![0u8; LUMA_BYTES];
        last[100..200].fill(255);

        // Act
        let kept = distinct_indices(&[first.as_slice(), middle.as_slice(), last.as_slice()]);

        // Assert
        assert_eq!(kept, [0]);
    }

    fn luma_sequences() -> impl Strategy<Value = Vec<Vec<u8>>> {
        let frame = (0u8..=3, prop::collection::vec(0usize..LUMA_BYTES, 0..=220)).prop_map(
            |(base, changed)| {
                let mut frame = vec![base * 80; LUMA_BYTES];
                for index in changed {
                    frame[index] = frame[index].wrapping_add(255);
                }
                frame
            },
        );
        prop::collection::vec(frame, 0..=6)
    }

    proptest! {
        #[test]
        fn distinct_indices_keep_the_first_and_follow_the_luma_threshold(
            frames in luma_sequences()
        ) {
            // Arrange
            let lumas: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();

            // Act
            let kept = distinct_indices(&lumas);

            // Assert: the first frame is kept, and the output is an ordered subsequence
            if !frames.is_empty() {
                prop_assert_eq!(kept.first().copied(), Some(0));
            } else {
                prop_assert!(kept.is_empty());
            }
            prop_assert!(kept.windows(2).all(|pair| pair[0] < pair[1]));
            prop_assert!(kept.iter().all(|&index| index < frames.len()));

            // Assert: a frame is kept exactly when it differs enough from the last kept
            let mut last_kept: Option<usize> = None;
            for (index, frame) in frames.iter().enumerate() {
                match last_kept {
                    None => {
                        prop_assert_eq!(index, 0);
                        prop_assert_eq!(kept.first().copied(), Some(0));
                        last_kept = Some(index);
                    }
                    Some(previous) => {
                        let difference = luma_difference(&frames[previous], frame);
                        let expected = difference >= DUPLICATE_THRESHOLD;
                        prop_assert_eq!(
                            kept.contains(&index),
                            expected,
                            "index {} difference {} from last kept {}",
                            index,
                            difference,
                            previous
                        );
                        if expected {
                            last_kept = Some(index);
                        }
                    }
                }
            }

            // Assert: consecutive identical frames are dropped after the first
            for index in 1..frames.len() {
                if frames[index] == frames[index - 1] {
                    prop_assert!(!kept.contains(&index), "identical frame {}", index);
                }
            }
        }
    }

    fn search_args(server_url: &str) -> SearchArgs {
        SearchArgs {
            search_qdrant_url: Some(url::Url::parse(server_url).unwrap()),
            search_embedding_url: Some(url::Url::parse(server_url).unwrap()),
            search_qdrant_api_key: Some("testkey".to_string()),
        }
    }

    #[tokio::test]
    async fn indexes_mp4_video_frames_of_each_member_and_screen_share_on_the_room_timeline() {
        // Arrange: two members' camera files and a screen share, shifted 3 s and 5 s
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let source = dir.join("fixture.mp4");
        write_fixture_fmp4(&source);
        let store =
            RecordingStore::open(&url::Url::from_directory_path(&store_dir).unwrap()).unwrap();
        let key = room_record_key();
        let record = room_record(RoomState::Finished);
        store.write_state(&record).await.unwrap();
        let bytes = std::fs::read(&source).unwrap();
        let camera_a_key = store.recording_dir(&key).join("a.mp4");
        let camera_b_key = store.recording_dir(&key).join("b.mp4");
        let screen_share_key = store.recording_dir(&key).join("share.mp4");
        for path in [&camera_a_key, &camera_b_key, &screen_share_key] {
            store
                .object_store()
                .put(path, PutPayload::from(bytes.clone()))
                .await
                .unwrap();
        }
        let manifest = serde_json::json!({ "members": [
            {
                "namespace": "anon/room/a",
                "files": [{ "key": camera_a_key.as_ref(), "capture_origin_us": ORIGIN_US }],
            },
            {
                "namespace": "anon/room/b",
                "files": [{
                    "key": camera_b_key.as_ref(),
                    "capture_origin_us": ORIGIN_US + 3_000_000_u64,
                }],
                "screen_share_files": [{
                    "key": screen_share_key.as_ref(),
                    "capture_origin_us": ORIGIN_US + 5_000_000_u64,
                }],
            },
        ] });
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
            app: "anon".to_string(),
            id: Some(key.id().to_string()),
            all: false,
            store: url::Url::from_directory_path(&store_dir).unwrap(),
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        run(args).await.unwrap();

        // Assert: one point per source with room-timeline start_ms and stored thumbnails
        let requests = server.requests.lock().unwrap().clone();
        let upsert = requests
            .iter()
            .find(|request| request.uri.ends_with("/points?wait=true"))
            .unwrap();
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 3);
        let find = |source: &str| {
            points
                .iter()
                .find(|point| point["payload"]["source"] == source)
                .unwrap_or_else(|| panic!("no point for {source}"))
        };
        let camera_a = find("anon/room/a/camera");
        let camera_b = find("anon/room/b/camera");
        let screen_share = find("anon/room/b/screen_share");
        let start_a = camera_a["payload"]["start_ms"].as_u64().unwrap();
        let start_b = camera_b["payload"]["start_ms"].as_u64().unwrap();
        let start_share = screen_share["payload"]["start_ms"].as_u64().unwrap();
        assert!(start_a < 2_000, "{start_a}");
        assert_eq!(start_b - start_a, 3_000);
        assert_eq!(start_share - start_a, 5_000);
        for point in points {
            assert_eq!(point["payload"]["kind"], "visual");
            assert_eq!(point["payload"]["app"], "anon");
            assert_eq!(point["payload"]["recording_id"], "id");
            assert_eq!(point["payload"]["room"], "anon/room");
            assert_eq!(point["payload"]["recorded_at"], ORIGIN_US / 1_000);
            let thumbnail = point["payload"]["thumbnail"].as_str().unwrap();
            let frames_dir = store.recording_dir(&key).join("frames");
            assert!(
                thumbnail.starts_with(&format!("{frames_dir}/")),
                "{thumbnail}"
            );
            assert!(thumbnail.ends_with(".jpg"));
            let name = thumbnail.rsplit('/').next().unwrap();
            let stored = store.read_frame(&key, name).await.unwrap().unwrap();
            assert!(stored.starts_with(&[0xff, 0xd8]), "{thumbnail}");
        }
        let embeddings: Vec<_> = requests
            .iter()
            .filter(|request| request.uri == "/v1/embeddings")
            .collect();
        assert_eq!(embeddings.len(), 3);
        for request in embeddings {
            assert_eq!(request.body["model"], "embeddinggemma-2");
            let input = request.body["input"].as_array().unwrap();
            assert_eq!(input.len(), 1);
            assert_eq!(input[0]["content"][0]["type"], "image_url");
            assert!(
                input[0]["content"][0]["image_url"]["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/jpeg;base64,")
            );
        }
        let delete = requests
            .iter()
            .find(|request| request.uri.ends_with("/points/delete?wait=true"))
            .unwrap();
        assert_eq!(
            delete.body["filter"]["must"][2],
            serde_json::json!({"key": "kind", "match": {"value": "visual"}})
        );
        assert!(!dir.join("work/id").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn indexes_moq_video_frames_on_the_media_clock() {
        // Arrange: a MoQ archive whose video starts 2 s into the recording
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let store =
            RecordingStore::open(&url::Url::from_directory_path(&store_dir).unwrap()).unwrap();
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
            app: "anon".to_string(),
            id: Some("id".to_string()),
            all: false,
            store: url::Url::from_directory_path(&store_dir).unwrap(),
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        run(args).await.unwrap();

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
        let name = thumbnail.rsplit('/').next().unwrap();
        assert!(
            store
                .read_frame(&room_record_key(), name)
                .await
                .unwrap()
                .is_some()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn backfill_skips_unfinished_and_medialess_recordings_and_counts_failures() {
        // Arrange: one malformed state, one unfinished recording and one finished
        // recording with no media (as an E2EE MP4 recording leaves)
        let dir = scratch_dir();
        let root = dir.join("store");
        let store = RecordingStore::open(&url::Url::from_directory_path(&root).unwrap()).unwrap();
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
            app: "app".to_string(),
            id: None,
            all: true,
            store: url::Url::from_directory_path(&root).unwrap(),
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        let error = run(args).await.unwrap_err();

        // Assert: only the unreadable state fails; no request reached the server
        assert_eq!(error.to_string(), "visual index failed for 1 recording(s)");
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
