use std::{path::Path as LocalPath, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use broadcast::selection::{self, AudioChoice, SourceChoice, TrackChoice, VideoChoice};
use mediapack::{Timestamp, loc};
use msf::KnownTrackRole;
use transcode::{EventSource, SampledFrame};

use crate::{
    VisualIndexArgs,
    archive_chunks::digest,
    archive_reader::{StoredRecording, StoredTrack, latest_listed_track, track_loc_events},
    composite::{Kind, MemberFiles, PlacedFiles, events, placed_files, room_origin},
    manifest::download_all_strict,
    recorder::Content,
    room_recording::is_under,
    room_state::{RecordingFormat, RoomRecord},
    search_index::{BackfillKind, IndexOutcome, SearchIndex, VisualPoint, backfill},
    store::{MAX_FRAME_NAME_BYTES, RecordingKey, RecordingStore},
    work_dir::{create_work_dir, job_work_dir, remove_work_dir},
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
const MAX_FRAME_SIDE: u32 = 512;
const CAMERA_DUPLICATE_THRESHOLD: f32 = 0.08;
const SCREEN_SHARE_DUPLICATE_THRESHOLD: f32 = 0.015;
const LUMA_WIDTH: usize = 64;
const LUMA_HEIGHT: usize = 36;
const LUMA_BYTES: usize = LUMA_WIDTH * LUMA_HEIGHT;

struct VideoSource {
    source: String,
    identity: String,
    content: Content,
    events: SourceEvents,
}

enum SourceEvents {
    Mp4(PlacedFiles),
    Moq {
        recording: Arc<StoredRecording>,
        track: Arc<StoredTrack>,
        codec: loc::VideoCodec,
    },
}

impl VideoSource {
    fn keep_distinct(&self, frames: Vec<SampledFrame>) -> Vec<SampledFrame> {
        keep_distinct(frames, duplicate_threshold(self.content))
    }

    async fn materialize(&self, source_dir: &LocalPath) -> Result<EventSource> {
        match &self.events {
            SourceEvents::Mp4(files) => {
                events(files.clone(), Kind::Video).context("a video source has no files")
            }
            SourceEvents::Moq {
                recording,
                track,
                codec,
            } => video_events(recording, track, *codec, source_dir).await,
        }
    }
}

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

// Text slides cover few pixels, while a camera has motion and sensor noise;
// re-encoding the same still slide differs by up to about 0.01.
fn duplicate_threshold(content: Content) -> f32 {
    match content {
        Content::Camera => CAMERA_DUPLICATE_THRESHOLD,
        Content::ScreenShare => SCREEN_SHARE_DUPLICATE_THRESHOLD,
    }
}

/// Indices of frames to keep: the first is always kept, and a later frame is
/// kept only when its 64x36 luma differs from the last kept frame by at least
/// `threshold` mean absolute difference (normalised to 0..1).
pub(crate) fn distinct_indices(lumas: &[&[u8]], threshold: f32) -> Vec<usize> {
    let mut kept = Vec::new();
    let mut last: Option<&[u8]> = None;
    for (index, &luma) in lumas.iter().enumerate() {
        let Some(previous) = last else {
            kept.push(index);
            last = Some(luma);
            continue;
        };
        if luma_difference(previous, luma) >= threshold {
            kept.push(index);
            last = Some(luma);
        }
    }
    kept
}

fn keep_distinct(frames: Vec<SampledFrame>, threshold: f32) -> Vec<SampledFrame> {
    let lumas: Vec<&[u8]> = frames.iter().map(|frame| frame.luma.as_slice()).collect();
    let mut keep = vec![false; frames.len()];
    for index in distinct_indices(&lumas, threshold) {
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

fn short_hash(input: &str) -> String {
    digest(input.as_bytes())[..8].to_string()
}

fn frame_name(start_ms: u64, source: &str, identity: &str) -> String {
    let prefix = format!("{start_ms}-");
    let suffix = format!("-{}.jpg", short_hash(identity));
    let slug_limit = MAX_FRAME_NAME_BYTES.saturating_sub(prefix.len() + suffix.len());
    let mut slug = source_slug(source);
    if slug.len() > slug_limit {
        slug.truncate(slug_limit);
    }
    format!("{prefix}{slug}{suffix}")
}

/// Indexes the video frames of a finished recording. The room comes from the
/// stored recording state, and `recorded_at` from the manifest's `started_at_ms`
/// for MoQ or the room's earliest capture origin for MP4.
pub(crate) async fn index_visual_recording(
    store: &RecordingStore,
    key: &RecordingKey,
    state: &RoomRecord,
    search: &SearchIndex,
    work_root: &LocalPath,
) -> Result<IndexOutcome> {
    let work_dir = job_work_dir(work_root, key.id(), "visual");
    let result = index_sources(store, key, state, search, &work_dir).await;
    remove_work_dir(&work_dir).await;
    result
}

async fn index_sources(
    store: &RecordingStore,
    key: &RecordingKey,
    state: &RoomRecord,
    search: &SearchIndex,
    work_dir: &LocalPath,
) -> Result<IndexOutcome> {
    let (sources, recorded_at_ms) = match state.format {
        RecordingFormat::Mp4 => match mp4_sources(store, key, work_dir).await? {
            Some(found) => found,
            None => {
                tracing::warn!(
                    recording_id = %key.id(),
                    "visual index skipped because the recording has no media"
                );
                return Ok(IndexOutcome::Skipped);
            }
        },
        RecordingFormat::Moq => {
            let Some(recording) =
                StoredRecording::open_if_any(store, key, &state.namespace_prefix).await?
            else {
                tracing::warn!(
                    recording_id = %key.id(),
                    "visual index skipped because the recording has no media"
                );
                return Ok(IndexOutcome::Skipped);
            };
            let recording = Arc::new(recording);
            let started_at_ms = recording.started_at_ms;
            (moq_video_sources(recording).await?, started_at_ms)
        }
    };
    let mut sampled_frame_count = 0usize;
    let mut kept_frame_count = 0usize;
    let mut keep_ids = Vec::new();
    let mut indexed_frame_count = 0usize;
    for source in sources {
        let source_dir = work_dir.join(format!("source-{}", short_hash(&source.identity)));
        let events = source.materialize(&source_dir).await?;
        let frames = tokio::task::spawn_blocking(move || {
            transcode::sample_frames(events, SAMPLE_INTERVAL, MAX_FRAME_SIDE)
        })
        .await??;
        remove_work_dir(&source_dir).await;
        sampled_frame_count += frames.len();
        let kept = source.keep_distinct(frames);
        kept_frame_count += kept.len();
        let mut pending = Vec::with_capacity(kept.len());
        let mut jpegs = Vec::with_capacity(kept.len());
        for frame in kept {
            let start_ms = frame.timestamp_us / 1_000;
            let name = frame_name(start_ms, &source.source, &source.identity);
            let thumbnail = store.write_frame(key, &name, &frame.jpeg).await?;
            pending.push((
                start_ms,
                source.source.clone(),
                source.identity.clone(),
                thumbnail,
            ));
            jpegs.push(frame.jpeg);
        }
        let vectors = search.embed_images(&jpegs).await?;
        let points: Vec<VisualPoint> = pending
            .into_iter()
            .zip(vectors)
            .map(
                |((start_ms, source, source_id, thumbnail), vector)| VisualPoint {
                    vector,
                    start_ms,
                    source,
                    source_id,
                    thumbnail,
                },
            )
            .collect();
        indexed_frame_count += points.len();
        keep_ids.extend(
            search
                .upsert_visual(key, &state.namespace_prefix, recorded_at_ms, &points)
                .await?,
        );
    }
    search.delete_stale_visual(key, &keep_ids).await?;
    tracing::info!(
        recording_id = %key.id(),
        sampled_frame_count,
        kept_frame_count,
        indexed_frame_count,
        "recording visual index finished"
    );
    Ok(IndexOutcome::Indexed)
}

async fn mp4_sources(
    store: &RecordingStore,
    key: &RecordingKey,
    work_dir: &LocalPath,
) -> Result<Option<(Vec<VideoSource>, u64)>> {
    let manifest = store.read_manifest(key).await?;
    create_work_dir(work_dir).await?;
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
        if !camera.is_empty() {
            let source = source_name(&member.namespace, Content::Camera);
            sources.push(VideoSource {
                identity: source.clone(),
                source,
                content: Content::Camera,
                events: SourceEvents::Mp4(camera),
            });
        }
        let (screen_share, _) = placed_files(&member.screen_share, origin).await?;
        if !screen_share.is_empty() {
            let source = source_name(&member.namespace, Content::ScreenShare);
            sources.push(VideoSource {
                identity: source.clone(),
                source,
                content: Content::ScreenShare,
                events: SourceEvents::Mp4(screen_share),
            });
        }
    }
    Ok(Some((sources, origin.micros() / 1_000)))
}

async fn moq_video_sources(recording: Arc<StoredRecording>) -> Result<Vec<VideoSource>> {
    let mut sources = Vec::new();
    for namespace in recording.namespaces() {
        let tracks = recording.namespace_tracks(namespace);
        let Some(first) = tracks.first() else {
            continue;
        };
        if is_under(&recording.room, &first.source_namespace, "bots") {
            continue;
        }
        let Some((track, codec)) = video_track(&recording, &tracks).await? else {
            continue;
        };
        let source = source_name(&first.source_namespace, first.content);
        let identity = format!("{}/{}", track.namespace, track.name);
        sources.push(VideoSource {
            source,
            identity,
            content: first.content,
            events: SourceEvents::Moq {
                recording: Arc::clone(&recording),
                track,
                codec,
            },
        });
    }
    Ok(sources)
}

async fn video_track(
    recording: &StoredRecording,
    tracks: &[Arc<StoredTrack>],
) -> Result<Option<(Arc<StoredTrack>, loc::VideoCodec)>> {
    let catalogs = recording.catalogs(tracks).await?;
    latest_listed_track(&catalogs, tracks, KnownTrackRole::Video, |catalog, name| {
        selection::select_video(
            catalog,
            TrackChoice {
                source: SourceChoice::Main,
                video: VideoChoice::Named(name),
                audio: AudioChoice::Off,
            },
        )
        .map(|video| video.map(|video| video.codec))
    })
}

async fn video_events(
    recording: &StoredRecording,
    track: &StoredTrack,
    codec: loc::VideoCodec,
    dir: &LocalPath,
) -> Result<EventSource> {
    track_loc_events(
        recording,
        track,
        loc::Demuxer::video(codec).with_capture_origin(Timestamp::ZERO),
        dir,
    )
    .await
}

pub(crate) async fn run(args: VisualIndexArgs) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use object_store::{ObjectStoreExt, PutPayload};
    use proptest::prelude::*;

    use super::*;
    use crate::{
        IndexTarget, SearchArgs,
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
        let threshold = duplicate_threshold(Content::Camera);

        // Act
        let kept = distinct_indices(
            &[first.as_slice(), same.as_slice(), same.as_slice()],
            threshold,
        );

        // Assert
        assert_eq!(kept, [0]);
        assert!(distinct_indices(&[], threshold).is_empty());
        assert_eq!(distinct_indices(&[first.as_slice()], threshold), [0]);
    }

    #[test]
    fn camera_keeps_frames_at_or_above_the_threshold_and_drops_those_below() {
        // Arrange: 184/2304 = 0.0799 is below 0.08, 185/2304 = 0.0803 is above
        let base = luma(0);
        let below = luma_with_changed_pixels(184);
        let above = luma_with_changed_pixels(185);
        let threshold = duplicate_threshold(Content::Camera);

        // Act
        let dropped = distinct_indices(&[base.as_slice(), below.as_slice()], threshold);
        let kept = distinct_indices(&[base.as_slice(), above.as_slice()], threshold);

        // Assert
        assert_eq!(dropped, [0]);
        assert_eq!(kept, [0, 1]);
    }

    #[test]
    fn screen_share_keeps_frames_at_or_above_the_threshold_and_drops_those_below() {
        // Arrange: 34/2304 = 0.0148 is below 0.015, 35/2304 = 0.0152 is above
        let base = luma(0);
        let below = luma_with_changed_pixels(34);
        let above = luma_with_changed_pixels(35);
        let threshold = duplicate_threshold(Content::ScreenShare);

        // Act
        let dropped = distinct_indices(&[base.as_slice(), below.as_slice()], threshold);
        let kept = distinct_indices(&[base.as_slice(), above.as_slice()], threshold);

        // Assert
        assert_eq!(dropped, [0]);
        assert_eq!(kept, [0, 1]);
    }

    #[test]
    fn keeps_a_small_slide_change_for_a_screen_share_but_not_a_camera() {
        // Arrange: 69/2304 = 0.0299 is above the screen-share threshold and below the camera one
        let first = luma(0);
        let second = luma_with_changed_pixels(69);

        // Act
        let screen_share = distinct_indices(
            &[first.as_slice(), second.as_slice()],
            duplicate_threshold(Content::ScreenShare),
        );
        let camera = distinct_indices(
            &[first.as_slice(), second.as_slice()],
            duplicate_threshold(Content::Camera),
        );

        // Assert
        assert_eq!(screen_share, [0, 1]);
        assert_eq!(camera, [0]);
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
        let kept = distinct_indices(
            &[first.as_slice(), middle.as_slice(), last.as_slice()],
            duplicate_threshold(Content::Camera),
        );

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
            frames in luma_sequences(),
            content in prop_oneof![Just(Content::Camera), Just(Content::ScreenShare)],
        ) {
            // Arrange
            let lumas: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
            let threshold = duplicate_threshold(content);

            // Act
            let kept = distinct_indices(&lumas, threshold);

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
                        let expected = difference >= threshold;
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

    #[test]
    fn short_hash_is_the_sha256_prefix() {
        // Act / Assert
        assert_eq!(short_hash("hello"), "2cf24dba");
        assert_eq!(short_hash("anon/room/alice/camera"), "f1c4df41");
    }

    #[test]
    fn frame_names_hash_the_full_source_identity() {
        // Arrange: distinct sources whose slugs collide, and two archives of one member
        let left = frame_name(1_000, "anon/room/a_b/camera", "anon/room/a_b/camera");
        let right = frame_name(1_000, "anon/room/a/b/camera", "anon/room/a/b/camera");
        let archive_0 = frame_name(
            1_000,
            "anon/room/alice/camera",
            "anon/room/recordings/id/alice/camera/0/video",
        );
        let archive_1 = frame_name(
            1_000,
            "anon/room/alice/camera",
            "anon/room/recordings/id/alice/camera/1/video",
        );

        // Act / Assert
        assert_ne!(left, right);
        assert_ne!(archive_0, archive_1);
        assert_eq!(
            left,
            frame_name(1_000, "anon/room/a_b/camera", "anon/room/a_b/camera")
        );
        assert!(left.ends_with(".jpg"));
        let long = frame_name(
            1_000,
            &format!("anon/room/{}", "a".repeat(300)),
            &format!("anon/room/{}", "a".repeat(300)),
        );
        assert!(long.len() <= MAX_FRAME_NAME_BYTES);
        assert!(crate::store::valid_frame_name(&long));
    }

    #[tokio::test]
    async fn mp4_sources_apply_each_contents_threshold() {
        // Arrange: one member with a camera file and a screen-share file
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let source = dir.join("fixture.mp4");
        write_fixture_fmp4(&source);
        let store =
            RecordingStore::open(&url::Url::from_directory_path(&store_dir).unwrap()).unwrap();
        let key = room_record_key();
        let bytes = std::fs::read(&source).unwrap();
        let camera_key = store.recording_dir(&key).join("a.mp4");
        let screen_share_key = store.recording_dir(&key).join("share.mp4");
        for path in [&camera_key, &screen_share_key] {
            store
                .object_store()
                .put(path, PutPayload::from(bytes.clone()))
                .await
                .unwrap();
        }
        let manifest = serde_json::json!({ "members": [
            {
                "namespace": "anon/room/a",
                "files": [{ "key": camera_key.as_ref(), "capture_origin_us": ORIGIN_US }],
                "screen_share_files": [{
                    "key": screen_share_key.as_ref(),
                    "capture_origin_us": ORIGIN_US,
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
        let (sources, _) = mp4_sources(&store, &key, &dir.join("work"))
            .await
            .unwrap()
            .unwrap();
        let frames = || {
            let first = luma(0);
            let second = luma_with_changed_pixels(69);
            vec![
                SampledFrame {
                    timestamp_us: 0,
                    jpeg: Vec::new(),
                    luma: first,
                },
                SampledFrame {
                    timestamp_us: 10_000_000,
                    jpeg: Vec::new(),
                    luma: second,
                },
            ]
        };

        // Act
        let camera = sources
            .iter()
            .find(|source| source.content == Content::Camera)
            .unwrap();
        let screen_share = sources
            .iter()
            .find(|source| source.content == Content::ScreenShare)
            .unwrap();
        let camera_kept = camera.keep_distinct(frames());
        let screen_share_kept = screen_share.keep_distinct(frames());

        // Assert: a 0.0299 change keeps both frames only for the screen share
        assert_eq!(camera_kept.len(), 1);
        assert_eq!(screen_share_kept.len(), 2);
        assert_eq!(screen_share_kept[1].timestamp_us, 10_000_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn moq_sources_carry_the_content_they_were_recorded_as() {
        // Arrange: a member with two video archives, the second listed as a screen share
        let store = RecordingStore::open(&url::Url::parse("memory:///").unwrap()).unwrap();
        let archives = vec![recorded_video_archive(0), recorded_video_archive(0)];
        stored_room_in(&store, vec![("anon/room/alice", archives)]).await;
        let key = room_record_key();
        let manifest_path = store.recording_dir(&key).join("manifest.json");
        let stored = store.object_store().get(&manifest_path).await.unwrap();
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&stored.bytes().await.unwrap()).unwrap();
        let member = &mut manifest["members"][0];
        let screen_share = member["camera"].as_array_mut().unwrap().pop().unwrap();
        member["screen_share"] = serde_json::json!([screen_share]);
        store
            .object_store()
            .put(&manifest_path, PutPayload::from(manifest.to_string()))
            .await
            .unwrap();
        let recording = StoredRecording::open(&store, &key, "anon/room")
            .await
            .unwrap();

        // Act
        let sources = moq_video_sources(Arc::new(recording)).await.unwrap();

        // Assert
        let mut contents: Vec<_> = sources
            .iter()
            .map(|source| (source.source.as_str(), source.content))
            .collect();
        contents.sort_by_key(|(source, _)| *source);
        assert_eq!(
            contents,
            [
                ("anon/room/alice/camera", Content::Camera),
                ("anon/room/alice/screen_share", Content::ScreenShare),
            ]
        );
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
            target: IndexTarget {
                app: "anon".to_string(),
                id: Some(key.id().to_string()),
                all: false,
                store: url::Url::from_directory_path(&store_dir).unwrap(),
            },
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        run(args).await.unwrap();

        // Assert: one point per source with room-timeline start_ms and stored thumbnails
        let requests = server.requests.lock().unwrap().clone();
        let upserts: Vec<_> = requests
            .iter()
            .filter(|request| request.uri.ends_with("/points?wait=true"))
            .collect();
        assert_eq!(upserts.len(), 3);
        let points: Vec<serde_json::Value> = upserts
            .iter()
            .flat_map(|request| request.body["points"].as_array().unwrap().iter().cloned())
            .collect();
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
        for point in &points {
            assert_eq!(point["payload"]["kind"], "visual");
            assert_eq!(point["payload"]["app"], "anon");
            assert_eq!(point["payload"]["recording_id"], "id");
            assert_eq!(point["payload"]["room"], "anon/room");
            assert_eq!(point["payload"]["recorded_at"], ORIGIN_US / 1_000);
            let thumbnail = point["payload"]["thumbnail"].as_str().unwrap();
            assert!(!thumbnail.contains('/'), "{thumbnail}");
            assert!(thumbnail.ends_with(".jpg"));
            let stored = store.read_frame(&key, thumbnail).await.unwrap().unwrap();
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
        assert_eq!(
            delete.body["filter"]["must_not"][0]["has_id"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert!(!dir.join("work/id/visual").exists());
        assert!(dir.join("work/id").is_dir());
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
            target: IndexTarget {
                app: "anon".to_string(),
                id: Some("id".to_string()),
                all: false,
                store: url::Url::from_directory_path(&store_dir).unwrap(),
            },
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
    async fn an_embedding_failure_keeps_earlier_points_leaves_failing_frames_and_sends_no_delete() {
        // Arrange: two sources; the first embeds and upserts, the second fails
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
        for path in [&camera_a_key, &camera_b_key] {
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
                "files": [{ "key": camera_b_key.as_ref(), "capture_origin_us": ORIGIN_US }],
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
        server.fail_embeddings_after(1);
        let args = VisualIndexArgs {
            target: IndexTarget {
                app: "anon".to_string(),
                id: Some(key.id().to_string()),
                all: false,
                store: url::Url::from_directory_path(&store_dir).unwrap(),
            },
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        let error = run(args).await.unwrap_err();

        // Assert: the first source was upserted, the second failed, its frame stays in the
        // store as an orphan, and no delete ran
        let requests = server.requests.lock().unwrap().clone();
        assert!(error.to_string().contains("500"), "{error:#}");
        assert!(
            !requests
                .iter()
                .any(|request| request.uri.ends_with("/points/delete?wait=true"))
        );
        let upserts: Vec<_> = requests
            .iter()
            .filter(|request| request.uri.ends_with("/points?wait=true"))
            .collect();
        assert_eq!(upserts.len(), 1);
        let points = upserts[0].body["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["payload"]["source"], "anon/room/a/camera");
        let start_ms = points[0]["payload"]["start_ms"].as_u64().unwrap();
        let orphan = frame_name(start_ms, "anon/room/b/camera", "anon/room/b/camera");
        assert!(store.read_frame(&key, &orphan).await.unwrap().is_some());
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
            target: IndexTarget {
                app: "app".to_string(),
                id: None,
                all: true,
                store: url::Url::from_directory_path(&root).unwrap(),
            },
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

    #[tokio::test]
    async fn backfill_skips_an_empty_finished_moq_room() {
        // Arrange: a finished MoQ recording whose manifest lists no members
        let dir = scratch_dir();
        let root = dir.join("store");
        let store = RecordingStore::open(&url::Url::from_directory_path(&root).unwrap()).unwrap();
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
                store: url::Url::from_directory_path(&root).unwrap(),
            },
            work_dir: dir.join("work"),
            search: search_args(&server.url),
        };

        // Act
        run(args).await.unwrap();

        // Assert: skipped instead of failing, with no request to the server
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
