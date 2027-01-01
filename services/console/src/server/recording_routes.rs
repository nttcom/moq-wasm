use http_body_util::{Either, Full};
use http_server::{empty_response, query_params, raw_json_response};
use hyper::{
    Response, StatusCode,
    header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue, LOCATION},
};

use super::{ApiResponse, ApiResult, Call, Refusal, app_read_token, app_token};
use crate::{
    apps::{self, TokenScope},
    recordings::{INVALID_FRAME_NAME, PublishAnswer, SearchAnswer},
};

const RECORDER_UNAVAILABLE: Refusal =
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "recorder_unavailable");
const NO_RECORDING: Refusal = Refusal(StatusCode::NOT_FOUND, "no_recording");
const SEARCH_FAILED: Refusal = Refusal(StatusCode::SERVICE_UNAVAILABLE, "search_failed");

pub(super) async fn app_recordings(call: Call<'_>, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let recorder = call.state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, call.state).await?;
    match recorder.recordings(&token, app_id).await {
        Ok(body) => Ok(raw_json_response(StatusCode::OK, body)),
        Err(error) => {
            tracing::warn!(app_id, error = format!("{error:#}"), "recordings not read");
            Err(RECORDER_UNAVAILABLE)
        }
    }
}

pub(super) async fn recording_file(call: Call<'_>, app_id: &str, id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let recorder = call.state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let name = query_params(call.query)
        .remove("name")
        .ok_or(Refusal(StatusCode::BAD_REQUEST, "no_name"))?;
    let token = app_read_token(&caller, app_id, call.state).await?;
    match recorder.file_url(&token, app_id, id, &name).await {
        Ok(Ok(url)) => {
            let mut response = empty_response(StatusCode::FOUND);
            let location = HeaderValue::from_str(url.as_str()).map_err(|_| RECORDER_UNAVAILABLE)?;
            response.headers_mut().insert(LOCATION, location);
            Ok(response)
        }
        Ok(Err(missing)) => Err(Refusal(StatusCode::NOT_FOUND, missing)),
        Err(error) => {
            tracing::warn!(
                app_id,
                recording_id = id,
                error = format!("{error:#}"),
                "file URL not read"
            );
            Err(RECORDER_UNAVAILABLE)
        }
    }
}

pub(super) async fn recording_transcript(call: Call<'_>, app_id: &str, id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let recorder = call.state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, call.state).await?;
    match recorder.transcript(&token, app_id, id).await {
        Ok(Ok(body)) => Ok(raw_json_response(StatusCode::OK, body)),
        Ok(Err(missing)) => Err(Refusal(StatusCode::NOT_FOUND, missing)),
        Err(error) => {
            tracing::warn!(
                app_id,
                recording_id = id,
                error = format!("{error:#}"),
                "transcript not read"
            );
            Err(RECORDER_UNAVAILABLE)
        }
    }
}

pub(super) async fn recording_frame(
    call: Call<'_>,
    app_id: &str,
    id: &str,
    name: &str,
) -> ApiResult {
    let caller = call.authenticate().await?;
    let recorder = call.state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, call.state).await?;
    match recorder.frame(&token, app_id, id, name).await {
        Ok(Ok(body)) => {
            let mut response = Response::new(Full::from(body));
            let headers = response.headers_mut();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            headers.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            );
            Ok(response)
        }
        Ok(Err(INVALID_FRAME_NAME)) => Err(Refusal(StatusCode::BAD_REQUEST, INVALID_FRAME_NAME)),
        Ok(Err(missing)) => Err(Refusal(StatusCode::NOT_FOUND, missing)),
        Err(error) => {
            tracing::warn!(
                app_id,
                recording_id = id,
                error = format!("{error:#}"),
                "frame not read"
            );
            Err(RECORDER_UNAVAILABLE)
        }
    }
}

pub(super) async fn recording_publish(
    call: Call<'_>,
    app_id: &str,
    id: &str,
) -> Result<ApiResponse, Refusal> {
    let caller = call.authenticate().await?;
    let recorder = call.state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let unavailable = |error: anyhow::Error| {
        tracing::warn!(
            app_id,
            recording_id = id,
            error = format!("{error:#}"),
            "replay not started"
        );
        RECORDER_UNAVAILABLE
    };
    let read_token = app_read_token(&caller, app_id, call.state).await?;
    let publish = recorder
        .room(&read_token, app_id, id)
        .await
        .map_err(unavailable)?
        .and_then(|room| replay_claim(app_id, &room, id))
        .ok_or(NO_RECORDING)?;
    // The recorder publishes the replay to the relay with this token and cannot
    // renew it, and the relay closes the session at expiry: hence the longest TTL.
    let token = app_token(
        &caller,
        app_id,
        call.state,
        TokenScope {
            publish: Some(publish),
            subscribe: Some(String::new()),
            ttl_seconds: apps::MAX_TOKEN_TTL_SECONDS,
        },
    )
    .await?;
    match recorder.publish(&token, app_id, id).await {
        Ok(PublishAnswer::Stream(response)) => Ok(replay_stream_response(response)),
        Ok(PublishAnswer::NotFound) => Err(NO_RECORDING),
        Ok(PublishAnswer::NotReplayable) => {
            Err(Refusal(StatusCode::CONFLICT, "recording_not_replayable"))
        }
        Ok(PublishAnswer::Busy) => Err(Refusal(StatusCode::SERVICE_UNAVAILABLE, "replay_busy")),
        Err(error) => Err(unavailable(error)),
    }
}

/// The claim that covers only the namespaces the recorder replays recording `id`
/// of `room` under; `None` when `room` is not the app's.
fn replay_claim(app_id: &str, room: &str, id: &str) -> Option<String> {
    let path = room.strip_prefix(app_id)?;
    if path.is_empty() {
        return Some(format!("recordings/{id}"));
    }
    Some(format!("{}/recordings/{id}", path.strip_prefix('/')?))
}

fn replay_stream_response(response: reqwest::Response) -> ApiResponse {
    let response = Response::<reqwest::Body>::from(response);
    let content_type = response.headers().get(CONTENT_TYPE).cloned();
    let (_, body) = response.into_parts();
    let mut response = Response::new(Either::Right(body));
    if let Some(content_type) = content_type {
        response.headers_mut().insert(CONTENT_TYPE, content_type);
    }
    response
}

pub(super) async fn app_search(call: Call<'_>, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let recorder = call.state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let mut params = query_params(call.query);
    let q = params.remove("q").unwrap_or_default();
    let token = app_read_token(&caller, app_id, call.state).await?;
    match recorder.search(&token, app_id, &q).await {
        Ok(SearchAnswer::Results(body)) => Ok(raw_json_response(StatusCode::OK, body)),
        Ok(SearchAnswer::InvalidQuery) => Err(Refusal(StatusCode::BAD_REQUEST, "invalid_query")),
        Ok(SearchAnswer::Unavailable) => Err(Refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "search_unavailable",
        )),
        Err(error) => {
            tracing::warn!(app_id, error = format!("{error:#}"), "search not read");
            Err(SEARCH_FAILED)
        }
    }
}

pub(super) async fn app_search_warm_up(call: Call<'_>, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let recorder = call.state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, call.state).await?;
    match recorder.warm_up_search(&token, app_id).await {
        Ok(()) => Ok(empty_response(StatusCode::NO_CONTENT)),
        Err(error) => {
            tracing::warn!(
                app_id,
                error = format!("{error:#}"),
                "search warm-up failed"
            );
            Err(SEARCH_FAILED)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        sync::Arc,
        task::{Context, Poll},
        time::Duration,
    };

    use http_server::{
        HttpServer,
        testing::{RecordedRequest, StubServer},
    };
    use hyper::{
        Method, Request,
        body::{Bytes, Incoming},
        header::{CONTENT_SECURITY_POLICY, ORIGIN, X_CONTENT_TYPE_OPTIONS},
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::server::{SEC_FETCH_SITE, test_support::*};

    #[test]
    fn a_replay_claim_covers_only_a_room_of_the_app() {
        // Act / Assert
        for (room, claim) in [
            ("app-1/a/b", Some("a/b/recordings/1")),
            ("app-1", Some("recordings/1")),
            ("app-10/a", None),
            ("app-2/a", None),
        ] {
            assert_eq!(replay_claim("app-1", room, "1").as_deref(), claim, "{room}");
        }
    }

    #[tokio::test]
    async fn an_apps_recordings_are_read_with_a_token_for_the_whole_app() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, r#"{"recordings":[]}"#).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.get("/api/apps/app-1/recordings").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), r#"{"recordings":[]}"#);
        let requests = recorder.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].uri, "/apps/app-1/recordings");
        let claims = bearer_claims(&requests[0]);
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["subscribe"], "");
        assert!(claims.get("publish").is_none());
    }

    #[tokio::test]
    async fn a_recording_file_redirects_to_the_url_the_recorder_signed() {
        // Arrange
        let signed =
            "https://storage.googleapis.com/bucket/app-1/recordings/1/a.mp4?X-Goog-Signature=00";
        let recorder = StubServer::run(StatusCode::OK, json!({ "url": signed }).to_string()).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .send(
                reqwest::Method::GET,
                "/api/apps/app-1/recordings/1700000000000-000001/file?name=app-1%2Froom%2Fa.mp4",
                None,
            )
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[LOCATION], signed);
        let requests = recorder.requests();
        assert_eq!(
            requests[0].uri,
            "/apps/app-1/recordings/1700000000000-000001/file?name=app-1%2Froom%2Fa.mp4"
        );
        assert_eq!(bearer_claims(&requests[0])["appId"], "app-1");
    }

    #[tokio::test]
    async fn what_the_recorder_does_not_have_is_answered_with_its_code() {
        for (route, code) in [
            ("file?name=a.mp4", "no_file"),
            ("file?name=a.mp4", "no_recording"),
            ("transcript", "no_transcript"),
            ("transcript", "no_recording"),
            ("frames/1000-a.jpg", "no_frame"),
            ("frames/1000-a.jpg", "no_recording"),
        ] {
            // Arrange
            let body = json!({ "error": code }).to_string();
            let recorder = StubServer::run(StatusCode::NOT_FOUND, body).await;
            let console = start_console_with_recorder(recorder.url()).await;

            // Act
            let path = format!("/api/apps/app-1/recordings/1700000000000-000001/{route}");
            let response = console.get(&path).await;

            // Assert
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{route}");
            assert_eq!(
                response.json::<Value>().await.unwrap()["error"],
                code,
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn another_employees_app_has_no_recordings_to_read() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.get("/api/apps/app-2/recordings").await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recording_transcript_is_read_with_a_token_for_the_whole_app() {
        // Arrange
        let transcript =
            r#"{"version":1,"asr":"cohere-transcribe-2","origin_unix_us":1,"segments":[]}"#;
        let recorder = StubServer::run(StatusCode::OK, transcript).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .get("/api/apps/app-1/recordings/1700000000000-000001/transcript")
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), transcript);
        let requests = recorder.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].uri,
            "/apps/app-1/recordings/1700000000000-000001/transcript"
        );
        let claims = bearer_claims(&requests[0]);
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["subscribe"], "");
        assert!(claims.get("publish").is_none());
    }

    #[tokio::test]
    async fn another_employees_app_has_no_transcript_to_read() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .get("/api/apps/app-2/recordings/1700000000000-000001/transcript")
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recording_frame_is_read_with_a_token_for_the_whole_app() {
        // Arrange
        let jpeg = vec![0xff, 0xd8, 0xff, 0xd9];
        let recorder = StubServer::run(StatusCode::OK, jpeg.clone()).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let path =
            "/api/apps/app-1/recordings/1700000000000-000001/frames/1000-app-1_room_a_camera.jpg";
        let response = console.get(path).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "image/jpeg");
        assert_eq!(response.headers()[CACHE_CONTROL], "private, max-age=3600");
        assert_eq!(response.bytes().await.unwrap().as_ref(), jpeg.as_slice());
        let requests = recorder.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].uri,
            "/apps/app-1/recordings/1700000000000-000001/frames/1000-app-1_room_a_camera.jpg"
        );
        let claims = bearer_claims(&requests[0]);
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["subscribe"], "");
        assert!(claims.get("publish").is_none());
    }

    #[tokio::test]
    async fn a_frame_name_the_recorder_refuses_is_answered_with_its_code() {
        // Arrange
        let recorder =
            StubServer::run(StatusCode::BAD_REQUEST, r#"{"error":"invalid_frame_name"}"#).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .get("/api/apps/app-1/recordings/1700000000000-000001/frames/a..b.jpg")
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "invalid_frame_name"
        );
        assert_eq!(recorder.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_recorder_error_during_frame_read_is_unavailable() {
        // Arrange
        let recorder = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, "{}").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .get("/api/apps/app-1/recordings/1700000000000-000001/frames/1000-a.jpg")
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "recorder_unavailable"
        );
    }

    #[tokio::test]
    async fn another_employees_app_has_no_frame_to_read() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .get("/api/apps/app-2/recordings/1700000000000-000001/frames/1000-a.jpg")
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn an_apps_recordings_can_be_searched_with_a_token_for_the_whole_app() {
        // Arrange
        let results = r#"{"results":[{"recording_id":"rec-1","room":"app-1/room","recorded_at_ms":1700000000000,"score":0.9,"passages":[{"speaker":"alice","start_ms":1000,"text":"hello","score":0.9}]}]}"#;
        let recorder = StubServer::run(StatusCode::OK, results).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.get("/api/apps/app-1/search?q=hello%20world").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), results);
        let requests = recorder.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].uri, "/apps/app-1/search?q=hello+world");
        let claims = bearer_claims(&requests[0]);
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["subscribe"], "");
        assert!(claims.get("publish").is_none());
    }

    #[tokio::test]
    async fn an_invalid_recording_search_query_is_rejected() {
        // Arrange
        let recorder =
            StubServer::run(StatusCode::BAD_REQUEST, r#"{"error":"invalid_query"}"#).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.get("/api/apps/app-1/search?q=").await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "invalid_query"
        );
    }

    #[tokio::test]
    async fn a_recording_search_without_configured_search_is_unavailable() {
        // Arrange
        let recorder = StubServer::run(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":"search_unavailable"}"#,
        )
        .await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.get("/api/apps/app-1/search?q=hello").await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "search_unavailable"
        );
    }

    #[tokio::test]
    async fn any_other_recorder_error_during_recording_search_is_search_failed() {
        for (status, body) in [
            (StatusCode::INTERNAL_SERVER_ERROR, "{}"),
            // A stopped VTS, and a proxy whose recorder is down.
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":"vts_unavailable"}"#,
            ),
            (StatusCode::SERVICE_UNAVAILABLE, "upstream unavailable"),
            (StatusCode::BAD_REQUEST, r#"{"error":"invalid_limit"}"#),
        ] {
            // Arrange
            let recorder = StubServer::run(status, body).await;
            let console = start_console_with_recorder(recorder.url()).await;

            // Act
            let response = console.get("/api/apps/app-1/search?q=hello").await;

            // Assert
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(
                response.json::<Value>().await.unwrap()["error"],
                "search_failed",
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn a_missing_route_of_the_recorder_does_not_claim_the_recording_is_missing() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NOT_FOUND, r#"{"error":"not_found"}"#).await;
        let console = start_console_with_recorder(recorder.url()).await;

        for (method, route) in [
            (reqwest::Method::GET, "file?name=a.mp4"),
            (reqwest::Method::GET, "transcript"),
            (reqwest::Method::GET, "frames/1000-a.jpg"),
            (reqwest::Method::POST, "publish"),
        ] {
            // Act
            let path = format!("/api/apps/app-1/recordings/1700000000000-000001/{route}");
            let response = console.send(method, &path, None).await;

            // Assert
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{route}"
            );
            assert_eq!(
                response.json::<Value>().await.unwrap()["error"],
                "recorder_unavailable",
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn another_employees_app_has_no_recordings_to_search() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.get("/api/apps/app-2/search?q=hello").await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recording_search_warm_up_is_sent_with_a_token_for_the_whole_app() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NO_CONTENT, "").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.post("/api/apps/app-1/search/warm-up", None).await;

        // Assert
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let requests = recorder.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, reqwest::Method::POST);
        assert_eq!(requests[0].uri, "/apps/app-1/search/warm-up");
        let claims = bearer_claims(&requests[0]);
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["subscribe"], "");
        assert!(claims.get("publish").is_none());
    }

    #[tokio::test]
    async fn a_failed_recording_search_warm_up_is_unavailable() {
        // Arrange
        let recorder = StubServer::run(StatusCode::SERVICE_UNAVAILABLE, "{}").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.post("/api/apps/app-1/search/warm-up", None).await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "search_failed"
        );
    }

    #[tokio::test]
    async fn another_employees_app_has_no_recording_search_warm_up() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NO_CONTENT, "").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console.post("/api/apps/app-2/search/warm-up", None).await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recording_search_warm_up_without_the_console_header_is_forbidden() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NO_CONTENT, "").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = reqwest::Client::new()
            .post(format!(
                "{}/api/apps/app-1/search/warm-up",
                console.base_url
            ))
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn recordings_without_a_recorder_are_unavailable() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = console.get("/api/apps/app-1/recordings").await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    async fn start_console_with_recorder(url: &str) -> TestConsole {
        start_console_with(development(ONE), None, None, Some(url)).await
    }

    struct ChannelBody {
        receiver: tokio::sync::mpsc::Receiver<Bytes>,
        closed: Option<Arc<tokio::sync::Notify>>,
    }

    impl hyper::body::Body for ChannelBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            match self.receiver.poll_recv(cx) {
                Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(hyper::body::Frame::data(bytes)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    impl Drop for ChannelBody {
        fn drop(&mut self) {
            if let Some(closed) = self.closed.take() {
                closed.notify_one();
            }
        }
    }

    fn recorded_request(request: &Request<Incoming>) -> RecordedRequest {
        RecordedRequest {
            method: request.method().clone(),
            uri: request.uri().to_string(),
            headers: request.headers().clone(),
            body: Bytes::new(),
        }
    }

    const RECORDED_ROOM: &str = r#"{"namespace_prefix":"app-1/room"}"#;

    fn whole_answer(status: StatusCode, body: &'static str) -> Response<ChannelBody> {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender
            .try_send(Bytes::from_static(body.as_bytes()))
            .unwrap();
        let mut response = Response::new(ChannelBody {
            receiver,
            closed: None,
        });
        *response.status_mut() = status;
        response
    }

    fn streaming_answer(body: ChannelBody) -> Response<ChannelBody> {
        let mut response = Response::new(body);
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-ndjson"),
        );
        response
    }

    async fn replay_recorder(
        replay: impl Fn() -> Response<ChannelBody> + Send + Sync + 'static,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
        HttpServer,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let server = HttpServer::run(listener, move |request: Request<Incoming>, _peer| {
            recorded.lock().unwrap().push(recorded_request(&request));
            let answer = if request.method() == Method::GET {
                whole_answer(StatusCode::OK, RECORDED_ROOM)
            } else {
                replay()
            };
            async move { answer }
        });
        (url, requests, server)
    }

    #[tokio::test]
    async fn a_recording_replay_streams_the_first_line_before_the_recorder_ends() {
        // Arrange: the recorder sends its second line only after the gate opens
        let (gate, gate_rx) = tokio::sync::watch::channel(false);
        let (url, requests, _server) = replay_recorder(move || {
            let mut gate = gate_rx.clone();
            let (sender, receiver) = tokio::sync::mpsc::channel(4);
            sender
                .try_send(Bytes::from_static(
                    b"{\"namespace_prefix\":\"app-1/room/recordings/id\"}\n",
                ))
                .unwrap();
            tokio::spawn(async move {
                if gate.changed().await.is_ok() {
                    let _ = sender.send(Bytes::from_static(b"second\n")).await;
                }
            });
            streaming_answer(ChannelBody {
                receiver,
                closed: None,
            })
        })
        .await;
        let console = start_console_with_recorder(&url).await;

        // Act
        let mut response = console
            .post(
                "/api/apps/app-1/recordings/1700000000000-000001/publish",
                None,
            )
            .await;
        let status = response.status();
        let content_type = response.headers()[CONTENT_TYPE].clone();
        let cache_control = response.headers()[CACHE_CONTROL].clone();
        let content_security_policy = response.headers()[CONTENT_SECURITY_POLICY].clone();
        let content_type_options = response.headers()[X_CONTENT_TYPE_OPTIONS].clone();
        let first = tokio::time::timeout(Duration::from_secs(2), response.chunk())
            .await
            .expect("the first line did not arrive while the recorder stream was open")
            .unwrap()
            .unwrap();
        gate.send(true).unwrap();
        let mut rest = Vec::new();
        while let Some(chunk) = response.chunk().await.unwrap() {
            rest.extend_from_slice(&chunk);
        }

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "application/x-ndjson");
        assert_eq!(cache_control, "no-store");
        assert_eq!(content_type_options, "nosniff");
        assert!(
            content_security_policy
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        assert_eq!(
            first,
            Bytes::from_static(b"{\"namespace_prefix\":\"app-1/room/recordings/id\"}\n")
        );
        assert_eq!(rest, b"second\n");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, reqwest::Method::POST);
        assert_eq!(
            requests[1].uri,
            "/apps/app-1/recordings/1700000000000-000001/publish"
        );
    }

    #[tokio::test]
    async fn a_recording_replay_is_requested_with_a_token_that_publishes_only_that_replay() {
        // Arrange
        let (url, requests, _server) = replay_recorder(|| {
            whole_answer(StatusCode::OK, "{\"namespace_prefix\":\"app-1/room\"}\n")
        })
        .await;
        let console = start_console_with_recorder(&url).await;

        // Act
        let response = console
            .post(
                "/api/apps/app-1/recordings/1700000000000-000001/publish",
                None,
            )
            .await;

        // Assert: the room is read with the short read token, the replay requested with its own
        assert_eq!(response.status(), StatusCode::OK);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, reqwest::Method::GET);
        assert_eq!(
            requests[0].uri,
            "/apps/app-1/recordings/1700000000000-000001"
        );
        assert!(bearer_claims(&requests[0]).get("publish").is_none());
        assert_eq!(requests[1].method, reqwest::Method::POST);
        let claims = bearer_claims(&requests[1]);
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["publish"], "room/recordings/1700000000000-000001");
        assert_eq!(claims["subscribe"], "");
        assert_eq!(
            claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
            apps::MAX_TOKEN_TTL_SECONDS
        );
    }

    #[tokio::test]
    async fn an_unknown_recording_is_not_replayed() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NOT_FOUND, r#"{"error":"no_recording"}"#).await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .post(
                "/api/apps/app-1/recordings/1700000000000-000001/publish",
                None,
            )
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "no_recording"
        );
        assert_eq!(recorder.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_recording_replay_maps_the_recorders_refusals_to_console_errors() {
        // Arrange
        for (status, body, expected_status, expected_error) in [
            (
                StatusCode::NOT_FOUND,
                r#"{"error":"no_recording"}"#,
                StatusCode::NOT_FOUND,
                "no_recording",
            ),
            (
                StatusCode::CONFLICT,
                r#"{"error":"recording_not_finished"}"#,
                StatusCode::CONFLICT,
                "recording_not_replayable",
            ),
            (
                StatusCode::CONFLICT,
                r#"{"error":"recording_not_moq"}"#,
                StatusCode::CONFLICT,
                "recording_not_replayable",
            ),
            (
                StatusCode::CONFLICT,
                r#"{"error":"recording_unreadable"}"#,
                StatusCode::CONFLICT,
                "recording_not_replayable",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":"replay_busy"}"#,
                StatusCode::SERVICE_UNAVAILABLE,
                "replay_busy",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":"vts_unavailable"}"#,
                StatusCode::SERVICE_UNAVAILABLE,
                "recorder_unavailable",
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "{}",
                StatusCode::SERVICE_UNAVAILABLE,
                "recorder_unavailable",
            ),
        ] {
            let (url, _requests, _server) =
                replay_recorder(move || whole_answer(status, body)).await;
            let console = start_console_with_recorder(&url).await;

            // Act
            let response = console
                .post(
                    "/api/apps/app-1/recordings/1700000000000-000001/publish",
                    None,
                )
                .await;

            // Assert
            assert_eq!(response.status(), expected_status, "{status} {body}");
            assert_eq!(
                response.json::<Value>().await.unwrap()["error"],
                expected_error,
                "{status} {body}"
            );
        }
    }

    #[tokio::test]
    async fn a_recording_replay_with_an_unreachable_recorder_is_unavailable() {
        // Arrange
        let console = start_console_with_recorder("http://127.0.0.1:1").await;

        // Act
        let response = console
            .post(
                "/api/apps/app-1/recordings/1700000000000-000001/publish",
                None,
            )
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "recorder_unavailable"
        );
    }

    #[tokio::test]
    async fn another_employees_app_has_no_recording_replay_to_start() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}\n").await;
        let console = start_console_with_recorder(recorder.url()).await;

        // Act
        let response = console
            .post(
                "/api/apps/app-2/recordings/1700000000000-000001/publish",
                None,
            )
            .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recording_replay_accepts_a_same_origin_request_without_the_console_header() {
        // Arrange
        let (recorder_url, requests, _server) =
            replay_recorder(|| whole_answer(StatusCode::OK, "{}\n")).await;
        let console = start_console_with_recorder(&recorder_url).await;
        let url = format!(
            "{}/api/apps/app-1/recordings/1700000000000-000001/publish",
            console.base_url
        );
        let client = reqwest::Client::new();
        let refused = [
            client
                .post(&url)
                .header(SEC_FETCH_SITE, "cross-site")
                .header(ORIGIN, &console.base_url),
            client.post(&url).header(ORIGIN, &console.base_url),
            client
                .post(&url)
                .header(SEC_FETCH_SITE, "same-origin")
                .header(ORIGIN, "https://attacker.example"),
            client.post(&url).header(SEC_FETCH_SITE, "same-origin"),
            client
                .post(format!(
                    "{}/api/apps/app-1/search/warm-up",
                    console.base_url
                ))
                .header(SEC_FETCH_SITE, "same-origin")
                .header(ORIGIN, &console.base_url),
        ];

        // Act
        let mut statuses = Vec::new();
        for request in refused {
            statuses.push(request.send().await.unwrap().status());
        }

        // Assert: every refused request is forbidden and none reached the recorder
        for status in statuses {
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        assert!(requests.lock().unwrap().is_empty());

        // Act
        let accepted = client
            .post(&url)
            .header(SEC_FETCH_SITE, "same-origin")
            .header(ORIGIN, &console.base_url)
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn dropping_the_console_response_closes_the_recorder_stream() {
        // Arrange: the recorder streams until its response is dropped
        let closed = Arc::new(tokio::sync::Notify::new());
        let closed_in_handler = Arc::clone(&closed);
        let (url, requests, _server) = replay_recorder(move || {
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(25));
                loop {
                    tick.tick().await;
                    if sender.send(Bytes::from_static(b"line\n")).await.is_err() {
                        break;
                    }
                }
            });
            streaming_answer(ChannelBody {
                receiver,
                closed: Some(Arc::clone(&closed_in_handler)),
            })
        })
        .await;
        let console = start_console_with_recorder(&url).await;
        let mut response = console
            .post(
                "/api/apps/app-1/recordings/1700000000000-000001/publish",
                None,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        response.chunk().await.unwrap().unwrap();

        // Act
        drop(response);

        // Assert
        tokio::time::timeout(Duration::from_secs(2), closed.notified())
            .await
            .expect("the recorder response was not dropped with the console response");
        assert_eq!(requests.lock().unwrap().len(), 2);
    }
}
