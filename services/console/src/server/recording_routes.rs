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
    use super::*;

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
}
