use auth_token::unix_now;
use http_server::testing::StubServer;
use hyper::StatusCode;
use object_store::ObjectStoreExt;
use serde_json::{Value, json};

use std::future::ready;

use google_cloud::testing::FakeTokenExchange;

use super::*;
use crate::{
    ServeArgs,
    manifest::MANIFEST_NAME,
    recording_api::{MAX_MEMBERS_BODY_BYTES, OwnRecording, RecordingApiClient},
    room_state::JobState,
    room_state::MemberStatus,
    test_support::{
        ALLOWED_ORIGIN, BotApi, ErrorLogs, fake_search_server, recorded_meeting_with_store,
        room_record, room_record_key, search_index, serve_args, transcript_record,
    },
};

async fn post(api: &BotApi, path: &str, bearer: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut request = reqwest::Client::new()
        .post(format!("{}/{path}", api.url))
        .header("origin", ALLOWED_ORIGIN)
        .json(&body);
    if let Some(bearer) = bearer {
        request = request.bearer_auth(bearer);
    }
    let response = request.send().await.unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-origin")
    );
    (status, response.json().await.unwrap_or_default())
}

/// Creates a recording of `anon/room` on an API without a VTS, and uploads
/// the manifest a recording job would leave.
async fn create(api: &BotApi, options: Value) -> (RecordingKey, String) {
    let body = json!({ "options": options, "namespace_prefix": "anon/room" });
    let (status, created) = post(api, "bot-recordings", None, body).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["recording_id"].as_str().unwrap();
    let key = RecordingKey::new("anon", id).unwrap();
    let manifest = api.store.recording_dir(&key).join(MANIFEST_NAME);
    api.store
        .object_store()
        .put(&manifest, r#"{"members":[]}"#.into())
        .await
        .unwrap();
    (key, created["recording_key"].as_str().unwrap().to_string())
}

async fn finish(
    api: &BotApi,
    key: &RecordingKey,
    recording_key: Option<&str>,
    report: Value,
) -> (StatusCode, Value) {
    let path = format!("bot-recordings/{}/{}/finish", key.app(), key.id());
    post(api, &path, recording_key, report).await
}

async fn report(
    api: &BotApi,
    key: &RecordingKey,
    recording_key: &str,
    report: Value,
) -> (StatusCode, Value) {
    let path = format!("bot-recordings/{}/{}/state", key.app(), key.id());
    post(api, &path, Some(recording_key), report).await
}

async fn storage_token(
    api: &BotApi,
    key: &RecordingKey,
    recording_key: &str,
) -> (StatusCode, Value) {
    let path = format!("bot-recordings/{}/{}/storage-token", key.app(), key.id());
    post(api, &path, Some(recording_key), json!({})).await
}

fn member(namespace: &str) -> Value {
    json!({ "namespace": namespace, "started_at_ms": 1, "finished": false, "error": null })
}

async fn finished(api: &BotApi, key: &RecordingKey, recording_key: &str) -> StatusCode {
    let report = json!({ "state": "finished" });
    finish(api, key, Some(recording_key), report).await.0
}

fn transcribing_args() -> ServeArgs {
    let mut args = serve_args(1, None);
    args.asr_url = Some("http://asr.example".to_string());
    args
}

fn bot_token(subscribe: Option<&str>, publish: Option<&str>, is_relay: bool) -> String {
    let now = unix_now();
    json!({
        "appId": "anon",
        "isRelay": is_relay,
        "claims": {
            "appId": "anon", "subscribe": subscribe, "publish": publish,
            "iat": now, "exp": now + 60,
        },
    })
    .to_string()
}

async fn api_verifying(vts: &StubServer) -> BotApi {
    BotApi::run(serve_args(1, Some(format!("{}/verify", vts.url())))).await
}

#[tokio::test]
async fn only_a_recorder_bot_token_creates_a_recording() {
    let bot = bot_token(Some("room"), Some("room/bots/recorder"), false);
    let callers = [
        ("a viewer", bot_token(Some("room"), None, false)),
        (
            "a participant",
            bot_token(Some("room"), Some("room"), false),
        ),
        (
            "another bot type",
            bot_token(Some("room"), Some("room/bots/transcriber"), false),
        ),
        (
            "another room's presence",
            bot_token(Some("room"), Some("other/bots/recorder"), false),
        ),
        (
            "the whole app",
            bot_token(Some(""), Some("bots/recorder"), false),
        ),
        (
            "a relay",
            bot_token(Some("room"), Some("room/bots/recorder"), true),
        ),
    ];
    let callers = callers
        .map(|(caller, token)| (caller, token, Some("jwt"), StatusCode::FORBIDDEN))
        .into_iter()
        .chain([("no token", bot, None, StatusCode::UNAUTHORIZED)]);
    for (caller, token, bearer, expected) in callers {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, token).await;
        let api = api_verifying(&vts).await;
        let body = json!({ "options": {}, "namespace_prefix": "anon/room" });

        // Act
        let (status, _) = post(&api, "bot-recordings", bearer, body).await;

        // Assert
        let recordings = api.store.room_recordings("anon/room").await.unwrap();
        assert_eq!(status, expected, "{caller}");
        assert!(recordings.is_empty(), "{caller}");
    }
}

#[tokio::test]
async fn the_room_comes_from_the_token_not_the_body() {
    // Arrange
    let token = bot_token(Some("room"), Some("room/bots/recorder"), false);
    let vts = StubServer::run(StatusCode::OK, token).await;
    let api = api_verifying(&vts).await;
    let body = json!({ "options": {}, "namespace_prefix": "other/elsewhere" });

    // Act
    let (status, created) = post(&api, "bot-recordings", Some("jwt"), body).await;

    // Assert
    assert_eq!(status, StatusCode::CREATED);
    let id = created["recording_id"].as_str().unwrap();
    let key = RecordingKey::new("anon", id).unwrap();
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    assert_eq!(record.namespace_prefix, "anon/room");
    assert_eq!(record.state, RoomState::Starting);
}

#[tokio::test]
async fn a_created_recording_is_listed_in_its_room_and_stores_only_the_key_digest() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;

    // Act
    let (key, recording_key) = create(&api, json!({})).await;

    // Assert
    let access = api.store.read_bot_access(&key).await.unwrap().unwrap();
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    let url = format!("{}/recordings?namespace_prefix=anon/room", api.public_url);
    let listed: Value = reqwest::get(url).await.unwrap().json().await.unwrap();
    assert_eq!(recording_key.len(), 64);
    assert_eq!(access.key_sha256, key_digest(&recording_key));
    assert_eq!(
        access.expires_at_ms - record.updated_at_ms,
        3 * 60 * 60 * 1000
    );
    let listed = listed["recordings"].as_array().map(Vec::len);
    assert_eq!(listed, Some(1));
    let public = format!("{}/bot-recordings", api.public_url);
    let public = reqwest::Client::new().post(public).send().await.unwrap();
    assert_eq!(public.status().as_u16(), 404);
}

#[tokio::test]
async fn wrong_expired_and_other_recordings_keys_are_refused_alike() {
    // Arrange
    let google = FakeTokenExchange::run().await;
    let api = BotApi::with_tokens(serve_args(1, None), Some(google.tokens("bucket"))).await;
    let (key, own_key) = create(&api, json!({})).await;
    let (_, other_key) = create(&api, json!({})).await;
    let (expired, expired_key) = create(&api, json!({})).await;
    let access = api.store.read_bot_access(&expired).await.unwrap().unwrap();
    api.store
        .write_bot_access(
            &expired,
            &BotAccess {
                expires_at_ms: now_ms(),
                ..access
            },
        )
        .await
        .unwrap();
    let unknown = RecordingKey::new("anon", "missing").unwrap();
    let another_app = RecordingKey::new("other", key.id()).unwrap();
    // Held to show that a refusal takes no lock.
    let _held = api.bots.lock_record(&key).await;
    let (errors, _guard) = ErrorLogs::capture();
    let callers = [
        ("no key", &key, None),
        ("a wrong key", &key, Some("wrong")),
        ("another recording's key", &key, Some(other_key.as_str())),
        ("an expired key", &expired, Some(expired_key.as_str())),
        ("an unknown recording", &unknown, Some(own_key.as_str())),
        ("another app", &another_app, Some(own_key.as_str())),
    ];

    for (caller, recording, recording_key) in callers {
        for (route, body) in [
            ("state", json!({ "state": "recording", "members": [] })),
            ("storage-token", json!({})),
            ("finish", json!({ "state": "finished" })),
        ] {
            // Act
            let (app, id) = (recording.app(), recording.id());
            let path = format!("bot-recordings/{app}/{id}/{route}");
            let answer = post(&api, &path, recording_key, body);
            let answer = tokio::time::timeout(Duration::from_secs(5), answer)
                .await
                .expect("a refusal waits for no lock");

            // Assert
            assert_eq!(
                answer,
                (
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "invalid_recording_key" })
                ),
                "{caller}: {route}"
            );
        }
    }
    let long = "a".repeat(300);
    let dotted = format!("{}.key", key.id());
    for (app, id) in [("anon", &dotted), ("anon", &long), (&long, &dotted)] {
        let path = format!("bot-recordings/{app}/{id}/finish");
        let report = json!({ "state": "finished" });
        let (status, _) = post(&api, &path, Some(&own_key), report).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let url = format!("{}/apps/anon/recordings/{dotted}", api.public_url);
    assert_eq!(reqwest::get(url).await.unwrap().status().as_u16(), 404);
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    assert_eq!(record.state, RoomState::Starting);
    assert_eq!(errors.take(), []);
    assert!(google.expressions().is_empty());
}

#[tokio::test]
async fn concurrent_finishes_end_a_recording_once() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;
    let (key, _) = create(&api, json!({})).await;

    // Act
    let ends = (0..8).map(|_| {
        let request = FinishRequest::new(FinishReport::Finished, Vec::new());
        api.bots.end(&key, request)
    });
    let ended = futures_util::future::join_all(ends).await;

    // Assert: only one of them is left to start the jobs
    let ending = ended.iter().filter(|end| matches!(end, Ok(Some(_))));
    assert_eq!(ending.count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_shutdown_waits_for_a_finish_to_start_its_jobs() {
    // Arrange: a finish held before it ends the recording
    let mut api = BotApi::run(serve_args(1, None)).await;
    api.install("composite");
    let (key, recording_key) = create(&api, json!({ "composite": true })).await;
    let bots = Arc::clone(&api.bots);
    let held = bots.lock_record(&key).await;
    let finishing = tokio::spawn({
        let bots = Arc::clone(&bots);
        async move {
            let request = Some(FinishRequest::new(FinishReport::Finished, Vec::new()));
            bots.finish(Some(key), Some(&recording_key), ready(request))
                .await
        }
    });
    while bots.running.try_write().is_ok() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // Act
    let stopping = api.server.take().unwrap().stop();
    tokio::pin!(stopping);
    // A shutdown that waits for the finish holds off later ones.
    let waits_for_the_finish = async {
        while bots.running.try_read().is_ok() {
            tokio::task::yield_now().await;
        }
    };
    let waited = tokio::select! {
        biased;
        _ = &mut stopping => false,
        () = waits_for_the_finish => true,
    };
    drop(held);
    let _drained = stopping.await;

    // Assert
    assert!(waited);
    assert!(finishing.await.unwrap().is_ok());
    let args = api.started("composite").await;
    assert_eq!(args.first().map(String::as_str), Some("composite"));
}

#[cfg(unix)]
#[tokio::test]
async fn finishing_twice_starts_one_job_and_keeps_its_state() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;
    api.install("composite");
    let (key, recording_key) = create(&api, json!({ "composite": true })).await;

    // Act: the job writes its state, and a second launch would fail
    let first = finished(&api, &key, &recording_key).await;
    let args = api.started("composite").await;
    api.uninstall("composite");
    api.store
        .write_composite(&key, &JobState::Done)
        .await
        .unwrap();
    let second = finished(&api, &key, &recording_key).await;

    // Assert
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    assert_eq!(first, StatusCode::NO_CONTENT);
    assert_eq!(second, StatusCode::NO_CONTENT);
    assert_eq!(args.first().map(String::as_str), Some("composite"));
    assert_eq!(record.state, RoomState::Finished);
    assert_eq!(
        api.store.read_composite(&key).await.unwrap(),
        Some(JobState::Done)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_job_that_cannot_start_is_written_as_failed_and_blocks_nothing() {
    // Arrange: the transcribe job can start, the composite job cannot
    let api = BotApi::run(transcribing_args()).await;
    api.install("transcribe");
    let options = json!({ "composite": true, "transcribe": "cohere-transcribe-2" });
    let (key, recording_key) = create(&api, options).await;

    let (errors, _guard) = ErrorLogs::capture();

    // Act
    let status = finished(&api, &key, &recording_key).await;
    api.started("transcribe").await;

    // Assert
    let composite = api.store.read_composite(&key).await.unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(matches!(
        composite,
        Some(JobState::Failed(error)) if error.starts_with("cannot launch the composite job:")
    ));
    assert_eq!(
        api.store.read_transcript_state(&key).await.unwrap(),
        Some(JobState::Waiting)
    );
    assert_eq!(
        errors.take(),
        [(
            "cannot launch the composite job".to_string(),
            Some(key.id().to_string())
        )]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_finished_recording_starts_the_transcribe_and_visual_index_jobs() {
    // Arrange
    let mut args = transcribing_args();
    args.asr_identity_token = true;
    args.search = crate::SearchArgs {
        search_qdrant_url: Some(url::Url::parse("http://qdrant.invalid").unwrap()),
        search_embedding_url: Some(url::Url::parse("http://embedding.invalid").unwrap()),
        search_qdrant_api_key: None,
    };
    let api = BotApi::run(args).await;
    api.install("transcribe");
    api.install("index-visual");
    let options = json!({ "transcribe": "cohere-transcribe-2", "transcribe_language": "en" });
    let (key, recording_key) = create(&api, options).await;
    let job = |name: &str| {
        [
            name,
            "--app",
            "anon",
            "--id",
            key.id(),
            "--store",
            api.store_url.as_str(),
            "--work-dir",
            "out",
        ]
        .map(str::to_string)
        .to_vec()
    };

    // Act
    let status = finished(&api, &key, &recording_key).await;

    // Assert
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mut transcribe = job("transcribe");
    transcribe.extend(
        [
            "--asr-url",
            "http://asr.example",
            "--asr-model",
            "cohere-transcribe-2",
            "--asr-language",
            "en",
            "--asr-identity-token",
        ]
        .map(str::to_string),
    );
    assert_eq!(api.started("transcribe").await, transcribe);
    assert_eq!(api.started("index-visual").await, job("index-visual"));
}

#[tokio::test]
async fn jobs_that_have_nothing_to_run_on_are_written_as_skipped() {
    // Arrange: a failed recording, one without a manifest, and one whose
    // transcription is not configured
    let api = BotApi::run(serve_args(1, None)).await;
    let options = json!({ "composite": true, "transcribe": "cohere-transcribe-2" });
    let (failed, failed_key) = create(&api, options.clone()).await;
    let (empty, empty_key) = create(&api, options.clone()).await;
    let manifest = api.store.recording_dir(&empty).join(MANIFEST_NAME);
    api.store.object_store().delete(&manifest).await.unwrap();
    let (kept, kept_key) = create(&api, options).await;

    // Act: the failed recording is then reported as finished
    let report = json!({ "state": "failed", "error": "relay gone" });
    finish(&api, &failed, Some(&failed_key), report).await;
    let repeat = finished(&api, &failed, &failed_key).await;
    finished(&api, &empty, &empty_key).await;
    finished(&api, &kept, &kept_key).await;

    // Assert
    let record = api.store.read_state(&failed).await.unwrap().unwrap();
    assert_eq!(repeat, StatusCode::NO_CONTENT);
    assert_eq!(record.state, RoomState::Failed("relay gone".to_string()));
    let skipped = |reason: &str| Some(JobState::Skipped(reason.to_string()));
    for (key, reason) in [
        (&failed, "the recording failed"),
        (&empty, "the recording has no manifest"),
    ] {
        let composite = api.store.read_composite(key).await.unwrap();
        let transcript = api.store.read_transcript_state(key).await.unwrap();
        assert_eq!(composite, skipped(reason));
        assert_eq!(transcript, skipped(reason));
    }
    assert_eq!(
        api.store.read_transcript_state(&kept).await.unwrap(),
        skipped("--asr-url is not configured")
    );
}

#[tokio::test]
async fn a_state_report_changes_only_the_state_members_and_time() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;
    let (key, recording_key) = create(&api, json!({ "composite": true })).await;
    let created = api.store.read_state(&key).await.unwrap().unwrap();
    let body = json!({
        "state": "recording",
        "members": [member("anon/room/alice")],
        "composite": false,
        "namespace_prefix": "other/room",
    });
    let before = now_ms();

    // Act
    let (status, _) = report(&api, &key, &recording_key, body).await;

    // Assert
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!((before..=now_ms()).contains(&record.updated_at_ms));
    assert_eq!(
        record,
        RoomRecord {
            state: RoomState::Recording,
            members: vec![serde_json::from_value(member("anon/room/alice")).unwrap()],
            updated_at_ms: record.updated_at_ms,
            ..created
        }
    );
}

#[tokio::test]
async fn a_state_report_of_a_long_member_list_is_accepted() {
    // Arrange: more members than a 16 KiB body holds
    let api = BotApi::run(serve_args(1, None)).await;
    let (key, recording_key) = create(&api, json!({})).await;
    let members: Vec<Value> = (0..500)
        .map(|index| member(&format!("anon/room/member-{index}")))
        .collect();
    let body = json!({ "state": "stopping", "members": members });

    // Act
    let (status, _) = report(&api, &key, &recording_key, body).await;

    // Assert
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(record.members.len(), 500);
}

#[tokio::test]
async fn a_finish_stores_its_members_and_without_them_keeps_the_reported_ones() {
    let ended_as = json!([member("anon/room/bob")]);
    for (members, expected) in [
        (Some(&ended_as), "anon/room/bob"),
        (None, "anon/room/alice"),
    ] {
        // Arrange
        let api = BotApi::run(serve_args(1, None)).await;
        let (key, recording_key) = create(&api, json!({})).await;
        let reported = json!({ "state": "recording", "members": [member("anon/room/alice")] });
        report(&api, &key, &recording_key, reported).await;
        let mut body = json!({ "state": "finished" });
        if let Some(members) = members {
            body["members"] = members.clone();
        }

        // Act
        let (status, _) = finish(&api, &key, Some(&recording_key), body).await;

        // Assert
        let record = api.store.read_state(&key).await.unwrap().unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(record.state, RoomState::Finished);
        assert_eq!(record.members.len(), 1);
        assert_eq!(record.members[0].namespace, expected);
    }
}

#[tokio::test]
async fn a_finish_with_more_members_than_a_body_holds_still_ends_the_recording() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;
    let (key, recording_key) = create(&api, json!({})).await;
    let failed: MemberStatus = serde_json::from_value(member("anon/room/alice")).unwrap();
    let failed = MemberStatus {
        error: Some("e".repeat(MAX_MEMBERS_BODY_BYTES)),
        ..failed
    };
    let request = FinishRequest::new(FinishReport::Finished, vec![failed]);
    let api_client = RecordingApiClient::new(&api.url);
    let recording = OwnRecording::new(api_client, key.clone(), recording_key);

    // Act
    let finished = recording.finish(&request).await;

    // Assert
    assert!(finished.is_ok());
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    assert_eq!(record.state, RoomState::Finished);
}

#[tokio::test]
async fn the_state_of_one_recording_does_not_wait_for_another() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;
    let (busy, _) = create(&api, json!({})).await;
    let (key, recording_key) = create(&api, json!({})).await;
    let _held = api.bots.lock_record(&busy).await;
    let body = json!({ "state": "recording", "members": [] });

    // Act
    let report = report(&api, &key, &recording_key, body);
    let answered = tokio::time::timeout(Duration::from_secs(5), report).await;

    // Assert
    assert!(matches!(answered, Ok((StatusCode::NO_CONTENT, _))));
}

#[tokio::test]
async fn a_state_report_cannot_end_a_recording() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;
    let (key, recording_key) = create(&api, json!({})).await;

    for state in ["finished", "failed", "cancelled"] {
        // Act
        let body = json!({ "state": state, "members": [] });
        let (status, _) = report(&api, &key, &recording_key, body).await;

        // Assert
        assert_eq!(status, StatusCode::BAD_REQUEST, "{state}");
    }
    let record = api.store.read_state(&key).await.unwrap().unwrap();
    assert_eq!(record.state, RoomState::Starting);
}

#[tokio::test]
async fn an_ended_recording_takes_no_state_and_gets_no_token() {
    // Arrange
    let google = FakeTokenExchange::run().await;
    let api = BotApi::with_tokens(serve_args(1, None), Some(google.tokens("bucket"))).await;
    let (key, recording_key) = create(&api, json!({})).await;
    let failed = json!({ "state": "failed", "error": "relay gone" });
    finish(&api, &key, Some(&recording_key), failed).await;
    let ended = api.store.read_state(&key).await.unwrap().unwrap();

    // Act
    let body = json!({ "state": "recording", "members": [member("anon/room/alice")] });
    let state = report(&api, &key, &recording_key, body).await;
    let token = storage_token(&api, &key, &recording_key).await;

    // Assert
    let refused = (StatusCode::CONFLICT, json!({ "error": "recording_ended" }));
    assert_eq!(state, refused);
    assert_eq!(token, refused);
    assert_eq!(api.store.read_state(&key).await.unwrap(), Some(ended));
    assert!(google.expressions().is_empty());
}

#[tokio::test]
async fn a_storage_token_is_narrowed_to_the_recordings_directory() {
    // Arrange
    let google = FakeTokenExchange::run().await;
    let api = BotApi::with_tokens(serve_args(1, None), Some(google.tokens("bucket"))).await;
    let (key, recording_key) = create(&api, json!({})).await;
    let url = format!("{}/bot-recordings/anon/{}/storage-token", api.url, key.id());
    let before = now_ms();

    // Act
    let response = reqwest::Client::new()
        .post(url)
        .bearer_auth(&recording_key)
        .send()
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let token: Value = response.json().await.unwrap();
    assert_eq!(token["access_token"], "scoped-token");
    let expires_at_ms = token["expires_at_ms"].as_u64().unwrap();
    assert!((before + 3_600_000..=now_ms() + 3_600_000).contains(&expires_at_ms));
    assert_eq!(
        google.expressions(),
        [format!(
            "resource.name.startsWith('projects/_/buckets/bucket/objects/{}/')",
            api.store.recording_dir(&key)
        )]
    );
}

#[tokio::test]
async fn a_store_that_is_not_gs_hands_out_no_token() {
    // Arrange
    let api = BotApi::run(serve_args(1, None)).await;
    let (key, recording_key) = create(&api, json!({})).await;

    // Act
    let (status, _) = storage_token(&api, &key, &recording_key).await;

    // Assert
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_gs_store_refuses_an_app_whose_files_no_token_could_reach() {
    // Arrange: `object_store` stores the backslash as `%5C`
    let google = FakeTokenExchange::run().await;
    let api = BotApi::with_tokens(serve_args(1, None), Some(google.tokens("bucket"))).await;

    for room in ["a+b/room", "a%b/room", r"a\b/room"] {
        // Act
        let body = json!({ "options": {}, "namespace_prefix": room });
        let (status, answer) = post(&api, "bot-recordings", None, body).await;

        // Assert
        let recordings = api.store.room_recordings(room).await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{room}");
        let error = answer["error"].as_str().unwrap();
        assert!(error.contains("`%` or `+`"), "{error}");
        assert!(recordings.is_empty(), "{room}");
    }
}

#[tokio::test]
async fn a_finish_answers_while_search_indexing_waits() {
    // Arrange: an ended MoQ recording with captions, and a held embedding request
    let (store, _) =
        recorded_meeting_with_store(vec![json!([transcript_record(1_000, "alice")])]).await;
    let record = RoomRecord {
        format: RecordingFormat::Moq,
        ..room_record(RoomState::Stopping)
    };
    store.write_state(&record).await.unwrap();
    let access = BotAccess {
        key_sha256: key_digest("secret"),
        expires_at_ms: now_ms() + 60_000,
    };
    store
        .write_bot_access(&room_record_key(), &access)
        .await
        .unwrap();
    let server = fake_search_server(crate::search_index::EMBEDDING_DIMENSIONS).await;
    let _release = server.hold_embeddings();
    let follow_ups = FollowUps::from_args(&serve_args(1, None), store.clone()).unwrap();
    let search = Some(Arc::new(search_index(&server)));
    let bots = Arc::new(BotRecordings::new(store, None, follow_ups, search, None));
    let within = Duration::from_secs(5);

    // Act
    let request = Some(FinishRequest::new(FinishReport::Finished, Vec::new()));
    let finish = bots.finish(Some(room_record_key()), Some("secret"), ready(request));
    let finished = tokio::time::timeout(within, finish).await;

    // Assert: the indexing is still waiting for its embedding, and holds up
    // neither the answer nor a shutdown
    assert!(matches!(finished, Ok(Ok(()))));
    server.wait_for_embedding_requests(1).await;
    assert!(tokio::time::timeout(within, bots.drain()).await.is_ok());
}
