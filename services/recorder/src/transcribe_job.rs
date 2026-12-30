use std::{
    path::{Path as LocalPath, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use broadcast::selection::{self, AudioChoice, SourceChoice, TrackChoice, VideoChoice};
use mediapack::{Timestamp, loc};
use msf::{Catalog, KnownTrackRole};
use transcode::EventSource;

use crate::{
    Logged, TranscribeArgs,
    archive_chunks::digest,
    archive_reader::{StoredRecording, StoredTrack, latest_listed_track, track_loc_events},
    composite::{MemberFiles, room_origin},
    manifest::download_all,
    recorder::Content,
    recording::RecordedFile,
    recording_clock::MICROS_PER_MILLI,
    room_recording::is_under,
    room_state::{JobState, RecordingFormat, RoomRecord},
    search_index::index_if_configured,
    store::{RecordingKey, RecordingStore},
    transcribe::{AsrClient, transcribe_events, transcribe_member},
    transcript::{Transcript, TranscriptSegment},
    work_dir::{create_work_dir, job_work_dir, remove_work_dir},
};

pub(crate) async fn run(args: TranscribeArgs) -> Result<()> {
    let key = RecordingKey::new(&args.app, &args.id).context("--app and --id must not be empty")?;
    let store = RecordingStore::open(&args.store)?;
    let search = args.search.to_index()?;
    store
        .write_transcript_state(&key, &JobState::Running)
        .await?;
    let work_dir = job_work_dir(&args.work_dir, &args.id, "transcribe");
    let result = async {
        let record = store
            .read_state(&key)
            .await?
            .with_context(|| format!("recording {} has no state", key.id()))?;
        let language = args
            .asr_language
            .clone()
            .unwrap_or_else(|| record.transcribe_language.clone());
        let asr = AsrClient::new(
            &args.asr_url,
            &args.asr_model,
            &language,
            args.asr_identity_token,
        );
        transcribe(&store, &key, &record, &work_dir, &asr, &args.asr_model).await
    }
    .await;
    remove_work_dir(&work_dir).await;
    let state = match &result {
        Ok(state) => state.clone(),
        Err(error) => {
            tracing::error!(
                recording_id = key.id(),
                error = format!("{error:#}"),
                "transcription failed"
            );
            JobState::Failed(format!("{error:#}"))
        }
    };
    store.write_transcript_state(&key, &state).await?;
    if state == JobState::Done {
        index_if_configured(&store, &key, search.as_ref()).await;
    }
    result.map(|_| ()).map_err(|error| Logged(error).into())
}

async fn transcribe(
    store: &RecordingStore,
    key: &RecordingKey,
    record: &RoomRecord,
    work_dir: &LocalPath,
    asr: &AsrClient,
    model: &str,
) -> Result<JobState> {
    let id = key.id();
    tracing::info!(recording_id = id, "transcribing the room");
    let (origin_unix_us, mut segments) = match record.format {
        RecordingFormat::Mp4 => {
            let manifest = store.read_manifest(key).await?;
            if manifest.members.is_empty() {
                if record.members.iter().any(|member| member.error.is_some()) {
                    anyhow::bail!("the room recording wrote no media");
                }
                return Ok(JobState::Skipped("the recording has no media".to_string()));
            }
            create_work_dir(work_dir).await?;
            let mut members = Vec::new();
            for member in manifest.members {
                let files = download_all(store, member.files, work_dir).await;
                let screen_share = member
                    .screen_share
                    .into_iter()
                    .map(|file| RecordedFile {
                        path: PathBuf::new(),
                        key: None,
                        capture_origin: Some(Timestamp::from_micros(file.capture_origin_us)),
                    })
                    .collect();
                members.push(MemberFiles {
                    namespace: member.namespace,
                    files,
                    screen_share,
                });
            }
            let origin = room_origin(&members).context("the room recording wrote no media")?;
            let mut segments = Vec::new();
            for member in &members {
                segments.extend(transcribe_member(asr, member, origin).await?);
            }
            (origin.micros(), segments)
        }
        RecordingFormat::Moq => {
            let Some(recording) =
                StoredRecording::open_if_any(store, key, &record.namespace_prefix).await?
            else {
                return Ok(JobState::Skipped("the recording has no media".to_string()));
            };
            let segments = transcribe_archive(asr, &recording, work_dir).await?;
            (recording.started_at_ms * MICROS_PER_MILLI, segments)
        }
    };
    segments.sort_by_key(|segment| segment.start_ms);
    let transcript = Transcript {
        version: 1,
        asr: model.to_string(),
        origin_unix_us,
        segments,
    };
    store.write_transcript(key, &transcript).await?;
    tracing::info!(recording_id = id, "room transcribed");
    Ok(JobState::Done)
}

async fn transcribe_archive(
    asr: &AsrClient,
    recording: &StoredRecording,
    work_dir: &LocalPath,
) -> Result<Vec<TranscriptSegment>> {
    let mut segments = Vec::new();
    let (mut readable, mut left_out) = (false, false);
    for namespace in recording.namespaces() {
        let tracks = recording.namespace_tracks(namespace);
        let Some(first) = tracks.first() else {
            continue;
        };
        if first.content != Content::Camera
            || is_under(&recording.room, &first.source_namespace, "bots")
        {
            continue;
        }
        let Some(catalogs) = recording.catalogs(&tracks).await? else {
            left_out = true;
            continue;
        };
        readable = true;
        let member_dir = work_dir.join(digest(namespace.as_bytes()));
        let result: Result<Vec<TranscriptSegment>> = async {
            let Some(audio) = audio_events(recording, &catalogs, &tracks, &member_dir).await?
            else {
                return Ok(Vec::new());
            };
            transcribe_events(asr, &first.source_namespace, audio).await
        }
        .await;
        remove_work_dir(&member_dir).await;
        segments.extend(result?);
    }
    ensure!(
        readable || !left_out,
        "nothing was transcribed: a catalog track is too large to read or cannot be parsed"
    );
    Ok(segments)
}

async fn audio_events(
    recording: &StoredRecording,
    catalogs: &[Catalog],
    tracks: &[Arc<StoredTrack>],
    dir: &LocalPath,
) -> Result<Option<EventSource>> {
    let Some((track, config)) =
        latest_listed_track(catalogs, tracks, KnownTrackRole::Audio, |catalog, name| {
            selection::select_audio(
                catalog,
                TrackChoice {
                    source: SourceChoice::Main,
                    video: VideoChoice::Off,
                    audio: AudioChoice::Named(name),
                },
            )
            .map(|audio| audio.map(|audio| audio.config))
        })?
    else {
        return Ok(None);
    };
    Ok(Some(
        track_loc_events(
            recording,
            &track,
            loc::Demuxer::audio(config).with_capture_origin(Timestamp::ZERO),
            dir,
        )
        .await?,
    ))
}

#[cfg(test)]
mod tests {
    use http_server::testing::StubServer;
    use hyper::StatusCode;
    use object_store::{ObjectStoreExt, PutPayload};
    use serde_json::{Value, json};
    use url::Url;

    use super::*;
    use crate::{
        SearchArgs,
        archive_reader::{OpenError, current_drafts},
        room_state::{MemberStatus, RoomState},
        search_index::EMBEDDING_DIMENSIONS,
        test_support::{
            ErrorLogs, StoredArchive, fake_search_server, oversized_catalog_archive,
            recorded_audio_archive, room_record, room_record_key, scratch_dir, set_manifest_drafts,
            stored_room_in, with_unreadable_catalog, write_fixture_fmp4,
        },
    };

    const ORIGIN_US: u64 = 1_700_000_000_000_000;
    const EARLIER_ORIGIN_US: u64 = 1_699_999_999_000_000;
    const START_US: u64 = 600_000_000;

    fn no_search() -> SearchArgs {
        SearchArgs {
            search_qdrant_url: None,
            search_embedding_url: None,
            search_qdrant_api_key: None,
        }
    }

    async fn arrange() -> (
        std::path::PathBuf,
        std::path::PathBuf,
        RecordingStore,
        TranscribeArgs,
    ) {
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let source = dir.join("a.mp4");
        write_fixture_fmp4(&source);
        let store = RecordingStore::open(&Url::from_directory_path(&store_dir).unwrap()).unwrap();
        let recording = RecordingKey::new("anon", "1").unwrap();
        let mut record = room_record(RoomState::Finished);
        record.id = "1".to_string();
        store.write_state(&record).await.unwrap();
        let camera = store.recording_dir(&recording).join("a.mp4");
        store
            .object_store()
            .put(&camera, PutPayload::from(std::fs::read(&source).unwrap()))
            .await
            .unwrap();
        let manifest = json!({ "members": [{
            "namespace": "anon/room/a",
            "files": [{ "key": camera.as_ref(), "capture_origin_us": ORIGIN_US }],
            "screen_share_files": [{
                "key": store.recording_dir(&recording).join("share.mp4").as_ref(),
                "capture_origin_us": EARLIER_ORIGIN_US,
            }],
        }] });
        std::fs::write(
            store_dir.join("anon/recordings/1/manifest.json"),
            manifest.to_string(),
        )
        .unwrap();
        let args = TranscribeArgs {
            app: "anon".to_string(),
            id: "1".to_string(),
            store: Url::from_directory_path(&store_dir).unwrap(),
            work_dir: dir.join("work"),
            asr_url: String::new(),
            asr_model: "cohere-transcribe-2".to_string(),
            asr_language: None,
            asr_identity_token: false,
            search: no_search(),
        };
        (dir, store_dir, store, args)
    }

    async fn arrange_moq() -> (
        std::path::PathBuf,
        std::path::PathBuf,
        RecordingStore,
        TranscribeArgs,
    ) {
        arrange_moq_room(vec![
            ("anon/room/alice", vec![recorded_audio_archive(START_US)]),
            ("anon/room/bots/policy", vec![recorded_audio_archive(0)]),
        ])
        .await
    }

    async fn arrange_moq_room(
        members: Vec<(&str, Vec<StoredArchive<'_>>)>,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        RecordingStore,
        TranscribeArgs,
    ) {
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let store = RecordingStore::open(&Url::from_directory_path(&store_dir).unwrap()).unwrap();
        stored_room_in(&store, members).await;
        let mut record = room_record(RoomState::Finished);
        record.format = RecordingFormat::Moq;
        store.write_state(&record).await.unwrap();
        let args = TranscribeArgs {
            app: "anon".to_string(),
            id: "id".to_string(),
            store: Url::from_directory_path(&store_dir).unwrap(),
            work_dir: dir.join("work"),
            asr_url: String::new(),
            asr_model: "cohere-transcribe-2".to_string(),
            asr_language: None,
            asr_identity_token: false,
            search: no_search(),
        };
        (dir, store_dir, store, args)
    }

    #[tokio::test]
    async fn transcribes_the_camera_audio_of_the_manifest_into_the_store() {
        // Arrange: canned ASR output whose words drop "は" and the final mark
        let (dir, store_dir, store, mut args) = arrange().await;
        let answer = json!({
            "text": "こんにちは。今日は晴れです！",
            "words": [
                { "word": "こんにちは", "start": 0.5, "end": 1.2 },
                { "word": "今日", "start": 1.5, "end": 2.0 },
                { "word": "晴れ", "start": 2.5, "end": 3.0 },
                { "word": "です", "start": 3.0, "end": 3.5 },
            ],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        args.asr_url = asr.url().to_string();

        // Act
        run(args).await.unwrap();

        // Assert
        let transcript =
            std::fs::read_to_string(store_dir.join("anon/recordings/1/transcript.json")).unwrap();
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/1.transcript.json")).unwrap();
        let work_left = dir.join("work/1/transcribe").exists();
        let recording_dir_left = dir.join("work/1").is_dir();
        let requests = asr.requests();
        let key = RecordingKey::new("anon", "1").unwrap();
        let stored = store.read_transcript(&key).await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let transcript: Value = serde_json::from_str(&transcript).unwrap();
        assert_eq!(
            transcript,
            json!({
                "version": 1,
                "asr": "cohere-transcribe-2",
                "origin_unix_us": EARLIER_ORIGIN_US,
                "segments": [
                    { "speaker": "anon/room/a", "start_ms": 2900, "end_ms": 3600, "text": "こんにちは。" },
                    { "speaker": "anon/room/a", "start_ms": 3900, "end_ms": 5900, "text": "今日は晴れです！" },
                ],
            })
        );
        assert_eq!(stored.unwrap().segments.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
        assert!(!work_left);
        assert!(recording_dir_left);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, hyper::Method::POST);
        assert_eq!(requests[0].uri, "/v1/audio/transcriptions");
        assert!(requests[0].headers.get("authorization").is_none());
        let body = String::from_utf8_lossy(&requests[0].body);
        for expected in [
            "name=\"file\"",
            "RIFF",
            "name=\"model\"",
            "cohere-transcribe-2",
            "name=\"language\"",
            "ja",
            "name=\"response_format\"",
            "verbose_json",
            "name=\"timestamp_granularities[]\"",
            "word",
        ] {
            assert!(body.contains(expected), "request body lacks {expected}");
        }
    }

    #[tokio::test]
    async fn transcribes_a_member_nine_hours_after_the_room_origin() {
        // Arrange: two members with the same fixture audio, the second nine hours later
        let (dir, store_dir, store, mut args) = arrange().await;
        let key = RecordingKey::new("anon", "1").unwrap();
        let later = store.recording_dir(&key).join("b.mp4");
        let bytes = std::fs::read(dir.join("a.mp4")).unwrap();
        store
            .object_store()
            .put(&later, PutPayload::from(bytes))
            .await
            .unwrap();
        let later_origin_us = EARLIER_ORIGIN_US + 9 * 60 * 60 * 1_000_000;
        let manifest = json!({ "members": [
            {
                "namespace": "anon/room/a",
                "files": [{
                    "key": store.recording_dir(&key).join("a.mp4").as_ref(),
                    "capture_origin_us": ORIGIN_US,
                }],
                "screen_share_files": [{
                    "key": store.recording_dir(&key).join("share.mp4").as_ref(),
                    "capture_origin_us": EARLIER_ORIGIN_US,
                }],
            },
            {
                "namespace": "anon/room/b",
                "files": [{ "key": later.as_ref(), "capture_origin_us": later_origin_us }],
                "screen_share_files": [],
            },
        ] });
        std::fs::write(
            store_dir.join("anon/recordings/1/manifest.json"),
            manifest.to_string(),
        )
        .unwrap();
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        args.asr_url = asr.url().to_string();

        // Act
        run(args).await.unwrap();

        // Assert: the late member's caption keeps its nine-hour offset on the room timeline
        let transcript: Value = serde_json::from_str(
            &std::fs::read_to_string(store_dir.join("anon/recordings/1/transcript.json")).unwrap(),
        )
        .unwrap();
        let segments = transcript["segments"].as_array().unwrap();
        let late = segments
            .iter()
            .find(|segment| segment["speaker"] == "anon/room/b")
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(late["start_ms"], 9 * 60 * 60 * 1000 + 1_400 + 500);
        assert_eq!(late["text"], "こんにちは。");
    }

    #[tokio::test]
    async fn sends_the_configured_transcription_language_to_the_asr_service() {
        // Arrange
        let (dir, _store_dir, _store, mut args) = arrange().await;
        args.asr_language = Some("en".to_string());
        let answer = json!({ "text": "hello.", "words": [] });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        args.asr_url = asr.url().to_string();

        // Act
        run(args).await.unwrap();

        // Assert
        let requests = asr.requests();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(
            body.contains("name=\"language\"\r\n\r\nen\r\n"),
            "request body lacks language=en"
        );
    }

    #[tokio::test]
    async fn sends_the_recorded_transcription_language_to_the_asr_service() {
        // Arrange: a recording stored with English and no --asr-language flag
        let (dir, _store_dir, store, mut args) = arrange().await;
        let mut record = room_record(RoomState::Finished);
        record.id = "1".to_string();
        record.transcribe_language = "en".to_string();
        store.write_state(&record).await.unwrap();
        let answer = json!({ "text": "hello.", "words": [] });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        args.asr_url = asr.url().to_string();

        // Act
        run(args).await.unwrap();

        // Assert
        let requests = asr.requests();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(
            body.contains("name=\"language\"\r\n\r\nen\r\n"),
            "request body lacks language=en"
        );
    }

    #[tokio::test]
    async fn a_failed_asr_request_writes_no_transcript_and_a_failed_state() {
        // Arrange
        let (dir, store_dir, _store, mut args) = arrange().await;
        let asr = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, r#"{"error":"cold"}"#).await;
        args.asr_url = asr.url().to_string();

        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let result = run(args).await;

        // Assert
        let transcript_exists = store_dir.join("anon/recordings/1/transcript.json").exists();
        let state: Value = serde_json::from_str(
            &std::fs::read_to_string(store_dir.join("anon/state/1.transcript.json")).unwrap(),
        )
        .unwrap();
        let work_left = dir.join("work/1/transcribe").exists();
        let recording_dir_left = dir.join("work/1").is_dir();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
        assert!(!transcript_exists);
        assert_eq!(state["state"], "failed");
        assert!(
            state["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        );
        assert!(!work_left);
        assert!(recording_dir_left);
        assert_eq!(
            errors.take(),
            [("transcription failed".to_string(), Some("1".to_string()))]
        );
    }

    #[tokio::test]
    async fn leaves_out_a_moq_participant_whose_catalog_is_too_large() {
        // Arrange
        let (dir, store_dir, _store, mut args) = arrange_moq_room(vec![
            ("anon/room/alice", vec![recorded_audio_archive(0)]),
            ("anon/room/mallory", vec![oversized_catalog_archive()]),
        ])
        .await;
        let answer = json!({ "text": "hello.", "words": [] });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        args.asr_url = asr.url().to_string();

        // Act
        let result = run(args).await;

        // Assert
        let transcript =
            std::fs::read_to_string(store_dir.join("anon/recordings/id/transcript.json"));
        std::fs::remove_dir_all(&dir).unwrap();
        result.unwrap();
        assert!(transcript.unwrap().contains("anon/room/alice"));
    }

    #[tokio::test]
    async fn fails_when_every_catalog_is_too_large_or_cannot_be_parsed() {
        for archive in [
            oversized_catalog_archive(),
            with_unreadable_catalog(recorded_audio_archive(0)),
        ] {
            // Arrange
            let (dir, store_dir, _store, args) =
                arrange_moq_room(vec![("anon/room/mallory", vec![archive])]).await;

            // Act
            let result = run(args).await;

            // Assert
            let transcript_exists = store_dir
                .join("anon/recordings/id/transcript.json")
                .exists();
            std::fs::remove_dir_all(&dir).unwrap();
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("too large to read or cannot be parsed"),
                "{error}"
            );
            assert!(!transcript_exists);
        }
    }

    #[tokio::test]
    async fn fails_a_recording_of_another_draft_without_asking_the_speech_service() {
        // Arrange
        let (dir, store_dir, store, mut args) =
            arrange_moq_room(vec![("anon/room/alice", vec![recorded_audio_archive(0)])]).await;
        let drafts = json!({ "msf": "draft-99", "loc": "draft-04" });
        set_manifest_drafts(&store, &room_record_key(), Some(drafts)).await;
        let asr = StubServer::run(StatusCode::OK, r#"{"text":"","words":[]}"#).await;
        args.asr_url = asr.url().to_string();

        // Act
        let result = run(args).await;

        // Assert
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        let transcript_exists = store_dir
            .join("anon/recordings/id/transcript.json")
            .exists();
        let requests = asr.requests();
        std::fs::remove_dir_all(&dir).unwrap();
        let Logged(error) = result.unwrap_err().downcast().unwrap();
        assert!(error.is::<OpenError>());
        assert!(state.contains(r#""state":"failed""#), "{state}");
        assert!(state.contains("MSF draft-99"), "{state}");
        assert!(!transcript_exists);
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn finishes_when_the_only_readable_participant_said_nothing() {
        // Arrange
        let (dir, store_dir, _store, mut args) = arrange_moq_room(vec![
            ("anon/room/alice", vec![recorded_audio_archive(0)]),
            (
                "anon/room/mallory",
                vec![with_unreadable_catalog(recorded_audio_archive(0))],
            ),
        ])
        .await;
        let asr = StubServer::run(StatusCode::OK, r#"{"text":"","words":[]}"#).await;
        args.asr_url = asr.url().to_string();

        // Act
        let result = run(args).await;

        // Assert
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        result.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
    }

    #[tokio::test]
    async fn transcribes_the_camera_audio_of_a_moq_archive_on_media_time() {
        // Arrange: AAC audio starting 10 minutes into the recording, so the
        // first piece is silence and the second piece keeps media time
        let (dir, store_dir, _store, mut args) = arrange_moq().await;
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        args.asr_url = asr.url().to_string();

        // Act
        run(args).await.unwrap();

        // Assert: the first audio sample at 601.4 s plus the 0.5 s word is on
        // media time, the speaker is the source namespace, and the bot archive is skipped
        let transcript =
            std::fs::read_to_string(store_dir.join("anon/recordings/id/transcript.json")).unwrap();
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        let work_left = dir.join("work/id/transcribe").exists();
        let requests = asr.requests();
        std::fs::remove_dir_all(&dir).unwrap();
        let transcript: Value = serde_json::from_str(&transcript).unwrap();
        assert_eq!(
            transcript,
            json!({
                "version": 1,
                "asr": "cohere-transcribe-2",
                "origin_unix_us": ORIGIN_US,
                "segments": [{
                    "speaker": "anon/room/alice",
                    "start_ms": 601_900,
                    "end_ms": 602_600,
                    "text": "こんにちは。",
                }],
            })
        );
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
        assert!(!work_left);
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn transcribes_a_moq_audio_track_whose_chunk_indexes_exceed_32_mib() {
        // Arrange: three chunks of 4096 audio objects, each with 2.5 KB of
        // extension headers, so the summed chunk index JSON exceeds 32 MiB
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let store = RecordingStore::open(&Url::from_directory_path(&store_dir).unwrap()).unwrap();
        let base = recorded_audio_archive(0);
        let catalog = base
            .iter()
            .find(|(name, _)| *name == "catalog")
            .unwrap()
            .1
            .clone();
        let payload = base.iter().find(|(name, _)| *name == "audio").unwrap().1[0]
            .payload
            .clone();
        let padding = bytes::Bytes::from(vec![0u8; 2_500]);
        let audio = (0..12_288u64)
            .map(|index| {
                let mut object =
                    crate::test_support::media_object(index, 0, index * 21_333, payload.clone());
                object
                    .extension_headers
                    .key_value_pairs
                    .push(moqt::object::KeyValuePair {
                        key: 99,
                        value: moqt::object::VariantType::Odd(padding.clone()),
                    });
                object
            })
            .collect();
        stored_room_in(
            &store,
            vec![(
                "anon/room/alice",
                vec![vec![("catalog", catalog), ("audio", audio)]],
            )],
        )
        .await;
        let mut record = room_record(RoomState::Finished);
        record.format = RecordingFormat::Moq;
        store.write_state(&record).await.unwrap();
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        let args = TranscribeArgs {
            app: "anon".to_string(),
            id: "id".to_string(),
            store: Url::from_directory_path(&store_dir).unwrap(),
            work_dir: dir.join("work"),
            asr_url: asr.url().to_string(),
            asr_model: "cohere-transcribe-2".to_string(),
            asr_language: None,
            asr_identity_token: false,
            search: no_search(),
        };

        // Act
        run(args).await.unwrap();

        // Assert: the whole track was transcribed and the state is done
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        let transcript_exists = store_dir
            .join("anon/recordings/id/transcript.json")
            .exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
        assert!(transcript_exists);
        assert!(!asr.requests().is_empty());
    }

    #[tokio::test]
    async fn skips_an_mp4_room_without_media() {
        // Arrange: a finished MP4 recording whose manifest lists no members
        let (dir, store_dir, _store, mut args) = arrange().await;
        std::fs::write(
            store_dir.join("anon/recordings/1/manifest.json"),
            r#"{"members":[]}"#,
        )
        .unwrap();
        let asr = StubServer::run(StatusCode::OK, r#"{"text":"","words":[]}"#).await;
        args.asr_url = asr.url().to_string();

        // Act
        run(args).await.unwrap();

        // Assert: skipped without a request to the speech service
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/1.transcript.json")).unwrap();
        let transcript_exists = store_dir.join("anon/recordings/1/transcript.json").exists();
        let requests = asr.requests();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "skipped", "error": "the recording has no media" })
        );
        assert!(!transcript_exists);
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn fails_an_mp4_room_whose_uploads_all_failed() {
        // Arrange: a finished MP4 recording whose manifest is empty because every upload failed
        let (dir, store_dir, store, mut args) = arrange().await;
        let key = RecordingKey::new("anon", "1").unwrap();
        let mut record = store.read_state(&key).await.unwrap().unwrap();
        record.members.push(MemberStatus {
            namespace: "anon/room/a".to_string(),
            started_at_ms: 0,
            finished: true,
            error: Some("1 file could not be uploaded".to_string()),
        });
        store.write_state(&record).await.unwrap();
        std::fs::write(
            store_dir.join("anon/recordings/1/manifest.json"),
            r#"{"members":[]}"#,
        )
        .unwrap();
        let asr = StubServer::run(StatusCode::OK, r#"{"text":"","words":[]}"#).await;
        args.asr_url = asr.url().to_string();

        // Act
        let result = run(args).await;

        // Assert: failed with the no-media error, no transcript and no request to the speech service
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/1.transcript.json")).unwrap();
        let transcript_exists = store_dir.join("anon/recordings/1/transcript.json").exists();
        let requests = asr.requests();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "failed", "error": "the room recording wrote no media" })
        );
        assert!(!transcript_exists);
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn skips_an_empty_moq_room() {
        // Arrange: a finished MoQ recording whose manifest lists no members
        let dir = scratch_dir();
        let store_dir = dir.join("store");
        let store = RecordingStore::open(&Url::from_directory_path(&store_dir).unwrap()).unwrap();
        let mut record = room_record(RoomState::Finished);
        record.format = RecordingFormat::Moq;
        store.write_state(&record).await.unwrap();
        let recording_dir = store_dir.join("anon/recordings/id");
        std::fs::create_dir_all(&recording_dir).unwrap();
        let manifest = json!({
            "version": 2, "format": "moq", "started_at_ms": "1700000000000", "members": [],
            "drafts": current_drafts(),
        });
        std::fs::write(recording_dir.join("manifest.json"), manifest.to_string()).unwrap();
        let asr = StubServer::run(StatusCode::OK, r#"{"text":"","words":[]}"#).await;
        let args = TranscribeArgs {
            app: "anon".to_string(),
            id: "id".to_string(),
            store: Url::from_directory_path(&store_dir).unwrap(),
            work_dir: dir.join("work"),
            asr_url: asr.url().to_string(),
            asr_model: "cohere-transcribe-2".to_string(),
            asr_language: None,
            asr_identity_token: false,
            search: no_search(),
        };

        // Act
        run(args).await.unwrap();

        // Assert: skipped without a request to the speech service
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        let requests = asr.requests();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "skipped", "error": "the recording has no media" })
        );
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn reindexes_a_finished_moq_recording_after_transcribing() {
        // Arrange: a MoQ archive, canned ASR output and a fake search index
        let (dir, store_dir, _store, mut args) = arrange_moq().await;
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        let search = fake_search_server(EMBEDDING_DIMENSIONS).await;
        args.asr_url = asr.url().to_string();
        args.search = SearchArgs {
            search_qdrant_url: Some(Url::parse(&search.url).unwrap()),
            search_embedding_url: Some(Url::parse(&search.url).unwrap()),
            search_qdrant_api_key: Some("testkey".to_string()),
        };

        // Act
        run(args).await.unwrap();

        // Assert: the batch transcript is embedded and upserted into Qdrant
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        let requests = search.requests.lock().unwrap().clone();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
        let embedding = requests
            .iter()
            .find(|request| request.uri == "/v1/embeddings")
            .unwrap();
        assert_eq!(
            embedding.body["input"],
            json!(["title: alice | text: こんにちは。"])
        );
        let upsert = requests
            .iter()
            .find(|request| request.uri.ends_with("/points?wait=true"))
            .unwrap();
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["payload"]["app"], "anon");
        assert_eq!(points[0]["payload"]["recording_id"], "id");
        assert_eq!(points[0]["payload"]["text"], "こんにちは。");
    }

    #[tokio::test]
    async fn does_not_reindex_without_search_configured() {
        // Arrange: a MoQ archive, canned ASR output and no search settings
        let (dir, store_dir, _store, mut args) = arrange_moq().await;
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        args.asr_url = asr.url().to_string();

        // Act
        let result = run(args).await;

        // Assert: transcription finishes done without a search index
        let transcript_exists = store_dir
            .join("anon/recordings/id/transcript.json")
            .exists();
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_ok());
        assert!(transcript_exists);
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
    }

    #[tokio::test]
    async fn reindexes_a_finished_mp4_recording_after_transcribing() {
        // Arrange: an MP4 recording, canned ASR output and a fake search index
        let (dir, store_dir, _store, mut args) = arrange().await;
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        let search = fake_search_server(EMBEDDING_DIMENSIONS).await;
        args.asr_url = asr.url().to_string();
        args.search = SearchArgs {
            search_qdrant_url: Some(Url::parse(&search.url).unwrap()),
            search_embedding_url: Some(Url::parse(&search.url).unwrap()),
            search_qdrant_api_key: Some("testkey".to_string()),
        };

        // Act
        run(args).await.unwrap();

        // Assert: the batch transcript is embedded and upserted with its origin as recorded_at
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/1.transcript.json")).unwrap();
        let requests = search.requests.lock().unwrap().clone();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
        let embedding = requests
            .iter()
            .find(|request| request.uri == "/v1/embeddings")
            .unwrap();
        assert_eq!(
            embedding.body["input"],
            json!(["title: a | text: こんにちは。"])
        );
        let upsert = requests
            .iter()
            .find(|request| request.uri.ends_with("/points?wait=true"))
            .unwrap();
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["payload"]["app"], "anon");
        assert_eq!(points[0]["payload"]["recording_id"], "1");
        assert_eq!(points[0]["payload"]["room"], "anon/room");
        assert_eq!(points[0]["payload"]["speaker"], "a");
        assert_eq!(points[0]["payload"]["text"], "こんにちは。");
        assert_eq!(
            points[0]["payload"]["recorded_at"],
            EARLIER_ORIGIN_US / 1000
        );
    }

    #[tokio::test]
    async fn skips_reindex_for_a_recording_that_is_not_finished() {
        // Arrange: an MP4 recording still in the Recording state and a fake search index
        let (dir, _store_dir, store, mut args) = arrange().await;
        let mut record = room_record(RoomState::Recording);
        record.id = "1".to_string();
        store.write_state(&record).await.unwrap();
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        let search = fake_search_server(EMBEDDING_DIMENSIONS).await;
        args.asr_url = asr.url().to_string();
        args.search = SearchArgs {
            search_qdrant_url: Some(Url::parse(&search.url).unwrap()),
            search_embedding_url: Some(Url::parse(&search.url).unwrap()),
            search_qdrant_api_key: None,
        };

        // Act
        run(args).await.unwrap();

        // Assert: the search index receives no request
        let requests = search.requests.lock().unwrap().clone();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn an_indexing_failure_keeps_the_transcript_done() {
        // Arrange: a MoQ archive and an embedding server that answers 500
        let (dir, store_dir, _store, mut args) = arrange_moq().await;
        let answer = json!({
            "text": "こんにちは。",
            "words": [{ "word": "こんにちは", "start": 0.5, "end": 1.2 }],
        });
        let asr = StubServer::run(StatusCode::OK, answer.to_string()).await;
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        server.fail_embeddings_after(0);
        let search_url = Url::parse(&server.url).unwrap();
        args.asr_url = asr.url().to_string();
        args.search = SearchArgs {
            search_qdrant_url: Some(search_url.clone()),
            search_embedding_url: Some(search_url),
            search_qdrant_api_key: None,
        };

        // Act
        let result = run(args).await;

        // Assert: the transcript stays done and the job still succeeds
        let state =
            std::fs::read_to_string(store_dir.join("anon/state/id.transcript.json")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_ok());
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
    }
}
