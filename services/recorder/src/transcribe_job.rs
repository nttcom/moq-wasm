use std::path::{Path as LocalPath, PathBuf};

use anyhow::{Context, Result};
use mediapack::Timestamp;
use object_store::path::Path;

use crate::{
    TranscribeArgs,
    composite::{MemberFiles, room_origin},
    manifest::download_all,
    recording::RecordedFile,
    room_state::JobState,
    store::{RecordingKey, RecordingStore},
    transcribe::{AsrClient, transcribe_member},
    transcript::Transcript,
};

pub(crate) async fn run(args: TranscribeArgs) -> Result<()> {
    let key = RecordingKey::new(&args.app, &args.id).context("--app and --id must not be empty")?;
    let store = RecordingStore::open(&args.store)?;
    store
        .write_transcript_state(&key, &JobState::Running)
        .await?;
    let work_dir = args.work_dir.join(&args.id);
    let asr = AsrClient::new(&args.asr_url, &args.asr_model, args.asr_identity_token);
    let result = transcribe(&store, &key, &work_dir, &asr, &args.asr_model).await;
    if let Err(error) = tokio::fs::remove_dir_all(&work_dir).await {
        tracing::warn!(file_path = %work_dir.display(), %error, "cannot remove the work directory");
    }
    let state = match &result {
        Ok(()) => JobState::Done,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "transcription failed");
            JobState::Failed(format!("{error:#}"))
        }
    };
    store.write_transcript_state(&key, &state).await?;
    result
}

async fn transcribe(
    store: &RecordingStore,
    key: &RecordingKey,
    work_dir: &LocalPath,
    asr: &AsrClient,
    model: &str,
) -> Result<()> {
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
        let files = download_all(store, member.files, work_dir).await;
        let screen_share = member
            .screen_share
            .into_iter()
            .map(|file| RecordedFile {
                path: PathBuf::new(),
                key: Some(Path::from(file.key)),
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
    tracing::info!(recording_id = id, "transcribing the room");
    let mut segments = Vec::new();
    for member in &members {
        segments.extend(transcribe_member(asr, member, origin).await?);
    }
    segments.sort_by_key(|segment| segment.start_ms);
    let transcript = Transcript {
        version: 1,
        asr: model.to_string(),
        origin_unix_us: origin.micros(),
        segments,
    };
    store.write_transcript(key, &transcript).await?;
    tracing::info!(recording_id = id, "room transcribed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use http_server::testing::StubServer;
    use hyper::StatusCode;
    use object_store::{ObjectStoreExt, PutPayload};
    use serde_json::{Value, json};
    use url::Url;

    use super::*;
    use crate::test_support::{scratch_dir, write_fixture_fmp4};

    const ORIGIN_US: u64 = 1_700_000_000_000_000;
    const EARLIER_ORIGIN_US: u64 = 1_699_999_999_000_000;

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
                "key": "anon/recordings/1/share.mp4",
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
            asr_identity_token: false,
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
        let work_left = dir.join("work/1").exists();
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
                    { "speaker": "anon/room/a", "start_ms": 500, "end_ms": 1200, "text": "こんにちは。" },
                    { "speaker": "anon/room/a", "start_ms": 1500, "end_ms": 3500, "text": "今日は晴れです！" },
                ],
            })
        );
        assert_eq!(stored.unwrap().segments.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(&state).unwrap(),
            json!({ "state": "done", "error": null })
        );
        assert!(!work_left);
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
    async fn a_failed_asr_request_writes_no_transcript_and_a_failed_state() {
        // Arrange
        let (dir, store_dir, _store, mut args) = arrange().await;
        let asr = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, r#"{"error":"cold"}"#).await;
        args.asr_url = asr.url().to_string();

        // Act
        let result = run(args).await;

        // Assert
        let transcript_exists = store_dir.join("anon/recordings/1/transcript.json").exists();
        let state: Value = serde_json::from_str(
            &std::fs::read_to_string(store_dir.join("anon/state/1.transcript.json")).unwrap(),
        )
        .unwrap();
        let work_left = dir.join("work/1").exists();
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
    }
}
