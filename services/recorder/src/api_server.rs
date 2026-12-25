use std::{collections::HashMap, convert::Infallible, sync::Arc};

use auth_token::AuthorizeError;
use http_body_util::{Either, Full, combinators::BoxBody};
use http_server::{HttpServer, bearer_token, query_params};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{
        ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
        CACHE_CONTROL, CONTENT_TYPE, HeaderValue, ORIGIN, VARY,
    },
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tracing::Instrument;

use crate::{
    api_auth::SearchScope,
    bot_recordings::{BotRecordings, BotRejection},
    recording_api::MAX_MEMBERS_BODY_BYTES,
    recordings::{PublishRejection, Recordings, Replay},
    replay_stream::replay_stream,
    search_index::SearchIndex,
    store::{self, RecordingKey},
};

const MAX_SEARCH_QUERY_CHARS: usize = 1000;
const DEFAULT_SEARCH_LIMIT: usize = 10;
const MAX_SEARCH_LIMIT: usize = 50;

/// A POST from a page outside `allowed_origins` is refused: CORS alone would
/// only hide the answer from that page, and a form or a `text/plain` fetch
/// needs no preflight.
pub(crate) struct ApiServer {
    pub(crate) http: HttpServer,
}

struct ApiState {
    recordings: Arc<Recordings>,
    allowed_origins: Vec<String>,
    search: Option<Arc<SearchIndex>>,
}

impl ApiServer {
    pub(crate) fn run(
        listener: TcpListener,
        recordings: Arc<Recordings>,
        allowed_origins: Vec<String>,
        search: Option<Arc<SearchIndex>>,
    ) -> Self {
        let state = Arc::new(ApiState {
            recordings,
            allowed_origins,
            search,
        });
        Self {
            http: HttpServer::run(listener, move |request, _peer| {
                let state = Arc::clone(&state);
                traced(
                    request,
                    |request| async move { route(request, &state).await },
                )
            }),
        }
    }

    /// The routes `recorder bot` calls, on a listener of their own so that no
    /// Ingress routes to them. No page calls them, so they carry no CORS
    /// headers.
    pub(crate) fn run_bot(listener: TcpListener, bots: Arc<BotRecordings>) -> Self {
        Self {
            http: HttpServer::run(listener, move |request, _peer| {
                let bots = Arc::clone(&bots);
                traced(
                    request,
                    |request| async move { bot_route(request, &bots).await },
                )
            }),
        }
    }
}

type ApiResponse = Response<Either<Full<Bytes>, BoxBody<Bytes, Infallible>>>;

async fn traced<F: Future<Output = ApiResponse>>(
    request: Request<Incoming>,
    route: impl FnOnce(Request<Incoming>) -> F,
) -> ApiResponse {
    let span = tracing::info_span!(
        "recorder.request",
        "http.request.method" = %request.method(),
        "url.path" = request.uri().path(),
        "http.response.status_code" = tracing::field::Empty,
    );
    telemetry_otlp::continue_trace_from(&span, request.headers());
    let response = route(request).instrument(span.clone()).await;
    span.record("http.response.status_code", response.status().as_u16());
    response
}

async fn route(request: Request<Incoming>, state: &ApiState) -> ApiResponse {
    let origin = allowed_origin(request.headers(), &state.allowed_origins);
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let query = query_params(request.uri().query());
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let foreign_page = request.headers().contains_key(ORIGIN) && origin.is_none();
    let headers = request.headers().clone();
    let scope = match authorized_scope(&method, &segments, &query, &headers, state).await {
        Ok(scope) => scope,
        Err(Refusal::Status(status, error)) => {
            return with_cors(error_response(status, error), origin);
        }
        Err(Refusal::Internal(error)) => return with_cors(internal_error(&error), origin),
    };
    let response = match (&method, segments.as_slice(), &scope) {
        (&Method::POST, _, _) if foreign_page => error_response(StatusCode::FORBIDDEN, "forbidden"),
        (&Method::OPTIONS, _, _) => {
            http_server::empty_response(StatusCode::NO_CONTENT).map(Either::Left)
        }
        (&Method::GET, ["healthz"], _) => http_server::healthz_response().map(Either::Left),
        (&Method::GET, ["recordings"], _) => match state
            .recordings
            .list(query.get("namespace_prefix").map_or("", String::as_str))
            .await
        {
            Ok(recordings) => json_response(StatusCode::OK, &recordings),
            Err(error) => internal_error(&error),
        },
        (&Method::GET, ["apps", app_id, "recordings"], _) => {
            match state.recordings.app_recordings(app_id).await {
                Ok(recordings) => json_response(StatusCode::OK, &recordings),
                Err(error) => internal_error(&error),
            }
        }
        (&Method::GET, ["apps", _, "recordings", _, "file"], Scope::Recording(key)) => {
            match query.get("name") {
                None => error_response(StatusCode::BAD_REQUEST, "no_name"),
                Some(name) => match state.recordings.file_url(key, name).await {
                    Ok(Some(url)) => json_response(StatusCode::OK, &url),
                    Ok(None) => error_response(StatusCode::NOT_FOUND, "no_file"),
                    Err(error) => internal_error(&error),
                },
            }
        }
        (&Method::GET, ["apps", _, "recordings", _], Scope::Recording(key)) => {
            match state.recordings.get(key).await {
                Ok(recording) => found(recording),
                Err(error) => internal_error(&error),
            }
        }
        (&Method::GET, ["apps", _, "recordings", _, "transcript"], Scope::Recording(key)) => {
            match state.recordings.transcript(key).await {
                Ok(Some(transcript)) => json_response(StatusCode::OK, &transcript),
                Ok(None) => error_response(StatusCode::NOT_FOUND, "no_transcript"),
                Err(error) => internal_error(&error),
            }
        }
        (&Method::GET, ["apps", _, "recordings", _, "frames", name], Scope::Recording(key)) => {
            if !store::valid_frame_name(name) {
                error_response(StatusCode::BAD_REQUEST, "invalid_frame_name")
            } else {
                match state.recordings.frame(key, name).await {
                    Ok(Some(jpeg)) => jpeg_response(jpeg),
                    Ok(None) => error_response(StatusCode::NOT_FOUND, "no_frame"),
                    Err(error) => internal_error(&error),
                }
            }
        }
        (&Method::GET, ["apps", _, "search"], Scope::Search { app, scope }) => {
            search(state, app, scope, &query).await
        }
        (&Method::POST, ["apps", _, "search", "warm-up"], Scope::Search { app, scope }) => {
            warm_up_search(state, app, scope).await
        }
        (&Method::POST, ["apps", _, "recordings", _, "publish"], Scope::Recording(key)) => {
            match state.recordings.publish(key, bearer_token(&headers)).await {
                Ok(Some(replay)) => replay_response(replay),
                Ok(None) => error_response(StatusCode::NOT_FOUND, "no_recording"),
                Err(PublishRejection::NotReady) => {
                    error_response(StatusCode::CONFLICT, "recording_not_finished")
                }
                Err(PublishRejection::NotMoq) => {
                    error_response(StatusCode::CONFLICT, "recording_not_moq")
                }
                Err(PublishRejection::Capacity) => {
                    error_response(StatusCode::SERVICE_UNAVAILABLE, "replay_busy")
                }
                Err(PublishRejection::Internal(error)) => internal_error(&error),
            }
        }
        _ => error_response(StatusCode::NOT_FOUND, "not_found"),
    };
    with_cors(response, origin)
}

async fn bot_route(request: Request<Incoming>, bots: &Arc<BotRecordings>) -> ApiResponse {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let headers = request.headers().clone();
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let result = match (&method, segments.as_slice()) {
        (&Method::POST, ["bot-recordings"]) => {
            let body = http_server::read_json(request.into_body()).await;
            bots.create(&headers, body)
                .await
                .map(|created| json_response(StatusCode::CREATED, &json!(created)))
        }
        (&Method::POST, ["bot-recordings", app, id, "state"]) => {
            let body = http_server::read_json_within(request.into_body(), MAX_MEMBERS_BODY_BYTES);
            let key = RecordingKey::new(app, id);
            bots.write_state(key, bearer_token(&headers), body)
                .await
                .map(|()| http_server::empty_response(StatusCode::NO_CONTENT).map(Either::Left))
        }
        (&Method::POST, ["bot-recordings", app, id, "storage-token"]) => {
            let key = RecordingKey::new(app, id);
            bots.storage_token(key, bearer_token(&headers))
                .await
                .map(|token| {
                    let mut response = json_response(StatusCode::OK, &json!(token));
                    response
                        .headers_mut()
                        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    response
                })
        }
        (&Method::POST, ["bot-recordings", app, id, "finish"]) => {
            let body = http_server::read_json_within(request.into_body(), MAX_MEMBERS_BODY_BYTES);
            let key = RecordingKey::new(app, id);
            bots.finish(key, bearer_token(&headers), body)
                .await
                .map(|()| http_server::empty_response(StatusCode::NO_CONTENT).map(Either::Left))
        }
        _ => return error_response(StatusCode::NOT_FOUND, "not_found"),
    };
    result.unwrap_or_else(|rejection| match rejection {
        BotRejection::Token(error) => {
            let (status, error) = error.http_error();
            error_response(status, error)
        }
        BotRejection::Key => error_response(StatusCode::UNAUTHORIZED, "invalid_recording_key"),
        BotRejection::Ended => error_response(StatusCode::CONFLICT, "recording_ended"),
        BotRejection::Unscoped => error_response(StatusCode::NOT_FOUND, "no_storage_token"),
        BotRejection::Invalid(error) => error_response(StatusCode::BAD_REQUEST, error),
        BotRejection::Internal(error) => internal_error(&error),
    })
}

#[derive(Debug, PartialEq)]
enum Scope {
    Open,
    Namespace(String),
    Recording(RecordingKey),
    Search { app: String, scope: SearchScope },
}

async fn authorized_scope(
    method: &Method,
    segments: &[&str],
    query: &HashMap<String, String>,
    headers: &HeaderMap,
    state: &ApiState,
) -> Result<Scope, Refusal> {
    if method == Method::OPTIONS {
        return Ok(Scope::Open);
    }
    let scope = scope(method, segments, query)?;
    authorize(scope, headers, state).await
}

fn scope(
    method: &Method,
    segments: &[&str],
    query: &HashMap<String, String>,
) -> Result<Scope, Refusal> {
    match segments {
        ["apps", app_id, "recordings"] => non_empty(app_id).map(Scope::Namespace),
        ["apps", app_id, "recordings", id, ..] => match RecordingKey::new(app_id, id) {
            Some(key) => Ok(Scope::Recording(key)),
            None if app_id.is_empty() || id.is_empty() => {
                Err(Refusal::Status(StatusCode::BAD_REQUEST, "invalid_request"))
            }
            None => Err(Refusal::Status(StatusCode::NOT_FOUND, "no_recording")),
        },
        ["recordings"] if method == Method::GET => {
            non_empty(query.get("namespace_prefix").map_or("", String::as_str))
                .map(Scope::Namespace)
        }
        ["apps", app_id, "search"] | ["apps", app_id, "search", "warm-up"] => non_empty(app_id)
            .map(|app| Scope::Search {
                app,
                scope: SearchScope::Nothing,
            }),
        _ => Ok(Scope::Open),
    }
}

/// Checks the token before the lookup and answers an out-of-scope recording
/// like a missing one (404), so no caller can probe for IDs.
async fn authorize(scope: Scope, headers: &HeaderMap, state: &ApiState) -> Result<Scope, Refusal> {
    match scope {
        Scope::Open => Ok(Scope::Open),
        Scope::Namespace(namespace) => {
            state.recordings.authorize(headers, &namespace).await?;
            Ok(Scope::Namespace(namespace))
        }
        Scope::Recording(key) => {
            let viewer = state.recordings.viewer(headers).await?;
            match state.recordings.namespace(&key).await {
                Ok(Some(namespace)) if viewer.may_view(&namespace) => Ok(Scope::Recording(key)),
                Ok(_) => Err(Refusal::Status(StatusCode::NOT_FOUND, "no_recording")),
                Err(error) => Err(Refusal::Internal(error)),
            }
        }
        Scope::Search { app, .. } => {
            let viewer = state.recordings.viewer(headers).await?;
            Ok(Scope::Search {
                app,
                scope: viewer.search_scope(),
            })
        }
    }
}

enum Refusal {
    Status(StatusCode, &'static str),
    Internal(anyhow::Error),
}

impl From<AuthorizeError> for Refusal {
    fn from(error: AuthorizeError) -> Self {
        let (status, error) = error.http_error();
        Self::Status(status, error)
    }
}

fn non_empty(namespace: &str) -> Result<String, Refusal> {
    if namespace.is_empty() {
        Err(Refusal::Status(StatusCode::BAD_REQUEST, "invalid_request"))
    } else {
        Ok(namespace.to_string())
    }
}

async fn search(
    state: &ApiState,
    app: &str,
    scope: &SearchScope,
    query: &HashMap<String, String>,
) -> ApiResponse {
    let q = query.get("q").map(|q| q.trim()).unwrap_or("");
    if q.is_empty() || q.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return error_response(StatusCode::BAD_REQUEST, "invalid_query");
    }
    let limit = match query.get("limit") {
        None => DEFAULT_SEARCH_LIMIT,
        Some(value) => match value.parse::<usize>() {
            Ok(limit) if (1..=MAX_SEARCH_LIMIT).contains(&limit) => limit,
            _ => {
                return error_response(StatusCode::BAD_REQUEST, "invalid_limit");
            }
        },
    };
    let Some(index) = &state.search else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "search_unavailable");
    };
    let hits = match scope {
        SearchScope::Nothing => Vec::new(),
        SearchScope::Everything => match index.search(app, None, q, limit).await {
            Ok(hits) => hits,
            Err(error) => return internal_error(&error),
        },
        SearchScope::Prefix(prefix) => match index.search(app, Some(prefix), q, limit).await {
            Ok(hits) => hits,
            Err(error) => return internal_error(&error),
        },
    };
    tracing::info!(app_id = %app, result_count = hits.len(), "recording search served");
    json_response(StatusCode::OK, &json!({ "results": hits }))
}

async fn warm_up_search(state: &ApiState, app: &str, scope: &SearchScope) -> ApiResponse {
    let Some(index) = &state.search else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "search_unavailable");
    };
    if matches!(scope, SearchScope::Nothing) {
        return http_server::empty_response(StatusCode::NO_CONTENT).map(Either::Left);
    }
    match index.warm_up().await {
        Ok(()) => http_server::empty_response(StatusCode::NO_CONTENT).map(Either::Left),
        Err(error) => {
            tracing::warn!(
                app_id = %app,
                error = format!("{error:#}"),
                "search warm-up failed"
            );
            error_response(StatusCode::SERVICE_UNAVAILABLE, "search_failed")
        }
    }
}

fn internal_error(error: &anyhow::Error) -> ApiResponse {
    tracing::error!(error = format!("{error:#}"), "recording API request failed");
    error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

fn allowed_origin(headers: &HeaderMap, allowed: &[String]) -> Option<HeaderValue> {
    let origin = headers.get(ORIGIN)?;
    let origin_str = origin.to_str().ok()?;
    allowed
        .iter()
        .any(|allowed| allowed == origin_str)
        .then(|| origin.clone())
}

fn with_cors(mut response: ApiResponse, origin: Option<HeaderValue>) -> ApiResponse {
    let headers = response.headers_mut();
    headers.insert(VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = origin {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Content-Type, Authorization"),
        );
    }
    response
}

fn found(value: Option<Value>) -> ApiResponse {
    match value {
        Some(value) => json_response(StatusCode::OK, &value),
        None => error_response(StatusCode::NOT_FOUND, "no_recording"),
    }
}

fn replay_response(replay: Replay) -> ApiResponse {
    let mut response = Response::new(Either::Right(replay_stream(
        &replay.description,
        replay.lease,
    )));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    response
}

fn json_response(status: StatusCode, body: &Value) -> ApiResponse {
    http_server::json_response(status, body).map(Either::Left)
}

fn jpeg_response(body: Bytes) -> ApiResponse {
    let mut response = Response::new(Either::Left(Full::new(body)));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    response
}

fn error_response(status: StatusCode, error: &'static str) -> ApiResponse {
    http_server::error_response(status, error).map(Either::Left)
}

#[cfg(test)]
mod tests {
    use auth_token::unix_now;
    use http_body_util::BodyExt;
    use http_server::testing::StubServer;
    use object_store::{ObjectStoreExt, PutPayload};
    use serde_json::json;

    use super::*;
    use crate::test_support::{
        authorized_recordings, fake_search_server, recordings, search_index,
    };

    #[test]
    fn a_route_naming_an_empty_app_or_room_is_refused_before_authorization() {
        // Arrange
        let no_query = HashMap::new();
        let empty_prefix = HashMap::from([("namespace_prefix".to_string(), String::new())]);
        let scope =
            |segments: &'static [&'static str], query| match scope(&Method::GET, segments, query) {
                Ok(scope) => Ok(scope),
                Err(Refusal::Status(status, error)) => {
                    assert_eq!(status, StatusCode::BAD_REQUEST);
                    Err(error)
                }
                Err(Refusal::Internal(error)) => panic!("{error:#}"),
            };

        // Act / Assert
        assert_eq!(
            scope(&["apps", "", "recordings"], &no_query),
            Err("invalid_request")
        );
        assert_eq!(
            scope(&["recordings"], &empty_prefix),
            Err("invalid_request")
        );
        assert_eq!(scope(&["recordings"], &no_query), Err("invalid_request"));
        assert_eq!(
            scope(&["apps", "", "recordings", "id"], &no_query),
            Err("invalid_request")
        );
        assert_eq!(
            scope(&["apps", "app", "recordings", "", "file"], &no_query),
            Err("invalid_request")
        );
        assert_eq!(
            scope(&["apps", "app", "recordings"], &no_query),
            Ok(Scope::Namespace("app".to_string()))
        );
        assert_eq!(
            scope(&["apps", "", "search"], &no_query),
            Err("invalid_request")
        );
        assert_eq!(
            scope(&["apps", "app", "search"], &no_query),
            Ok(Scope::Search {
                app: "app".to_string(),
                scope: SearchScope::Nothing,
            })
        );
        assert_eq!(
            scope(&["apps", "", "search", "warm-up"], &no_query),
            Err("invalid_request")
        );
        assert_eq!(
            scope(&["apps", "app", "search", "warm-up"], &no_query),
            Ok(Scope::Search {
                app: "app".to_string(),
                scope: SearchScope::Nothing,
            })
        );
        assert_eq!(scope(&["healthz"], &no_query), Ok(Scope::Open));
    }

    #[tokio::test]
    async fn a_caller_who_may_not_view_a_recording_cannot_tell_whether_it_exists() {
        // Arrange
        let now = unix_now();
        let token = |subscribe: &str| {
            json!({
                "appId": "anon",
                "isRelay": false,
                "claims": { "appId": "anon", "subscribe": subscribe, "iat": now, "exp": now + 60 },
            })
            .to_string()
        };
        let in_scope = StubServer::run(StatusCode::OK, token("room")).await;
        let out_of_scope = StubServer::run(StatusCode::OK, token("other")).await;
        let rejecting = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"bad"}"#).await;
        let callers = [
            ("no token", &in_scope, None, StatusCode::UNAUTHORIZED),
            (
                "invalid token",
                &rejecting,
                Some("jwt"),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "other room",
                &out_of_scope,
                Some("jwt"),
                StatusCode::NOT_FOUND,
            ),
        ];
        let routes = [
            (Method::GET, "apps/{app}/recordings/{id}"),
            (
                Method::GET,
                "apps/{app}/recordings/{id}/file?name=video.mp4",
            ),
            (Method::GET, "apps/{app}/recordings/{id}/transcript"),
            (Method::GET, "apps/{app}/recordings/{id}/frames/1000-a.jpg"),
            (Method::POST, "apps/{app}/recordings/{id}/publish"),
        ];
        let url =
            |route: &str, app: &str, id: &str| route.replace("{app}", app).replace("{id}", id);

        for (caller, vts, bearer, expected) in callers {
            let api = ApiClient::run(vts.url(), bearer).await;
            for (method, route) in &routes {
                // Act
                let existing = api.send(method, &url(route, "anon", "id")).await;
                let missing = api.send(method, &url(route, "anon", "missing")).await;
                let in_another_app = api.send(method, &url(route, "other", "id")).await;

                // Assert
                assert_eq!(existing, missing, "{caller}: {method} {route}");
                assert_eq!(existing, in_another_app, "{caller}: {method} {route}");
                assert_eq!(existing.0, expected, "{caller}: {method} {route}");
            }
        }
        // Act / Assert: a caller in scope finds the recording only under its own app
        let viewer = ApiClient::run(in_scope.url(), Some("jwt")).await;
        assert_eq!(
            viewer.send(&Method::GET, "apps/anon/recordings/id").await.0,
            StatusCode::OK
        );
        assert_eq!(
            viewer
                .send(&Method::GET, "apps/anon/recordings/missing")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            viewer
                .send(&Method::GET, "apps/other/recordings/id")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            viewer
                .send(&Method::GET, "apps/anon/recordings/id/transcript")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    struct ApiClient {
        _server: ApiServer,
        base_url: String,
        bearer: Option<&'static str>,
        http: reqwest::Client,
    }

    impl ApiClient {
        async fn run(vts_url: &str, bearer: Option<&'static str>) -> Self {
            let recordings = authorized_recordings(&format!("{vts_url}/verify")).await;
            Self::with_recordings(recordings, bearer, None).await
        }

        async fn with_recordings(
            recordings: Recordings,
            bearer: Option<&'static str>,
            search: Option<Arc<SearchIndex>>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            Self {
                _server: ApiServer::run(listener, Arc::new(recordings), Vec::new(), search),
                base_url,
                bearer,
                http: reqwest::Client::new(),
            }
        }

        async fn send(&self, method: &Method, route: &str) -> (StatusCode, String) {
            let method = reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap();
            let mut request = self
                .http
                .request(method, format!("{}/{route}", self.base_url));
            if let Some(bearer) = self.bearer {
                request = request.bearer_auth(bearer);
            }
            let response = request.send().await.unwrap();
            let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
            (status, response.text().await.unwrap())
        }

        async fn send_bytes(&self, route: &str) -> (StatusCode, Option<String>, Vec<u8>) {
            let response = self
                .http
                .get(format!("{}/{route}", self.base_url))
                .send()
                .await
                .unwrap();
            let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let bytes = response.bytes().await.unwrap().to_vec();
            (status, content_type, bytes)
        }
    }

    #[tokio::test]
    async fn serves_a_stored_frame_as_jpeg_and_rejects_missing_or_traversal_names() {
        // Arrange: one stored frame under the recording
        let dir = crate::test_support::scratch_dir();
        let store =
            crate::store::RecordingStore::open(&url::Url::from_directory_path(&dir).unwrap())
                .unwrap();
        let key = RecordingKey::new("anon", "id").unwrap();
        store
            .write_state(&crate::test_support::room_record(
                crate::room_state::RoomState::Finished,
            ))
            .await
            .unwrap();
        let jpeg = vec![0xff, 0xd8, 0xff, 0xd9];
        store
            .write_frame(&key, "1000-anon_room_a_camera.jpg", &jpeg)
            .await
            .unwrap();
        let api = ApiClient::with_recordings(
            crate::test_support::recordings_with_store(store),
            None,
            None,
        )
        .await;

        // Act
        let (status, content_type, body) = api
            .send_bytes("apps/anon/recordings/id/frames/1000-anon_room_a_camera.jpg")
            .await;
        let missing = api
            .send_bytes("apps/anon/recordings/id/frames/missing.jpg")
            .await;
        let traversal = [
            "apps/anon/recordings/id/frames/a..b.jpg",
            "apps/anon/recordings/id/frames/..%2Fsecret.jpg",
            "apps/anon/recordings/id/frames/a%2Fb.jpg",
            "apps/anon/recordings/id/frames/%2e%2e%2fsecret.jpg",
        ];
        let mut traversal_statuses = Vec::new();
        for route in traversal {
            traversal_statuses.push(api.send_bytes(route).await.0);
        }
        std::fs::remove_dir_all(&dir).unwrap();

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("image/jpeg"));
        assert_eq!(body, jpeg);
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
        for status in traversal_statuses {
            assert!(
                status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn lists_the_cover_frame_by_start_time_and_null_without_frames() {
        // Arrange: one recording with unsorted frames of mixed digit counts, one without frames
        let dir = crate::test_support::scratch_dir();
        let store =
            crate::store::RecordingStore::open(&url::Url::from_directory_path(&dir).unwrap())
                .unwrap();
        let key = RecordingKey::new("anon", "id").unwrap();
        store
            .write_state(&crate::test_support::room_record(
                crate::room_state::RoomState::Finished,
            ))
            .await
            .unwrap();
        let mut empty = crate::test_support::room_record(crate::room_state::RoomState::Finished);
        empty.id = "empty".to_string();
        store.write_state(&empty).await.unwrap();
        store
            .object_store()
            .put(
                &store
                    .recording_dir(&RecordingKey::new("anon", "empty").unwrap())
                    .join("composite.mp4"),
                PutPayload::from_static(b"1"),
            )
            .await
            .unwrap();
        let starts = [
            10000_u64, 900, 2000, 1000, 3000, 4000, 5000, 6000, 7000, 8000, 9000,
        ];
        for start in starts {
            store
                .write_frame(
                    &key,
                    &format!("{start}-camera.jpg"),
                    start.to_string().as_bytes(),
                )
                .await
                .unwrap();
        }
        let api = ApiClient::with_recordings(
            crate::test_support::recordings_with_store(store),
            None,
            None,
        )
        .await;

        // Act
        let (status, body) = api.send(&Method::GET, "apps/anon/recordings").await;
        std::fs::remove_dir_all(&dir).unwrap();
        let listed: Value = serde_json::from_str(&body).unwrap();

        // Assert
        assert_eq!(status, StatusCode::OK);
        let recordings = listed["recordings"].as_array().unwrap();
        let with_frames = recordings
            .iter()
            .find(|recording| recording["id"] == "id")
            .unwrap();
        let without_frames = recordings
            .iter()
            .find(|recording| recording["id"] == "empty")
            .unwrap();
        assert_eq!(with_frames["cover_frame"], "1000-camera.jpg");
        assert!(
            without_frames
                .as_object()
                .unwrap()
                .contains_key("cover_frame")
        );
        assert_eq!(without_frames["cover_frame"], Value::Null);
    }

    #[tokio::test]
    async fn search_refuses_missing_blank_and_too_long_queries() {
        // Arrange
        let fake = fake_search_server(768).await;
        let api =
            ApiClient::with_recordings(recordings(1), None, Some(Arc::new(search_index(&fake))))
                .await;
        let long = "a".repeat(1001);
        let routes = [
            "apps/anon/search".to_string(),
            "apps/anon/search?q=".to_string(),
            "apps/anon/search?q=%20%20".to_string(),
            format!("apps/anon/search?q={long}"),
        ];

        // Act / Assert
        for route in &routes {
            let (status, body) = api.send(&Method::GET, route).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{route}");
            assert_eq!(body, r#"{"error":"invalid_query"}"#, "{route}");
        }
        assert!(fake.requests.lock().unwrap().is_empty());
        let allowed = "a".repeat(1000);
        let (status, body) = api
            .send(&Method::GET, &format!("apps/anon/search?q={allowed}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"results":[]}"#);
    }

    #[tokio::test]
    async fn an_unreachable_vts_has_its_own_code_whether_or_not_search_is_configured() {
        // Arrange
        let fake = fake_search_server(768).await;
        for search in [None, Some(Arc::new(search_index(&fake)))] {
            let recordings = authorized_recordings("http://127.0.0.1:1/verify").await;
            let api = ApiClient::with_recordings(recordings, Some("jwt"), search).await;
            for (method, route) in [
                (Method::GET, "apps/anon/search?q=hello"),
                (Method::POST, "apps/anon/search/warm-up"),
            ] {
                // Act
                let (status, body) = api.send(&method, route).await;

                // Assert
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{route}");
                assert_eq!(body, r#"{"error":"vts_unavailable"}"#, "{route}");
            }
        }
    }

    #[tokio::test]
    async fn a_refusal_names_what_is_missing_or_wrong() {
        // Arrange: `id` is a finished MP4 recording, `active` one still being made
        let dir = crate::test_support::scratch_dir();
        let store =
            crate::store::RecordingStore::open(&url::Url::from_directory_path(&dir).unwrap())
                .unwrap();
        let finished = crate::test_support::room_record(crate::room_state::RoomState::Finished);
        let mut active = crate::test_support::room_record(crate::room_state::RoomState::Recording);
        active.id = "active".to_string();
        for record in [&finished, &active] {
            store.write_state(record).await.unwrap();
        }
        let fake = fake_search_server(768).await;
        let api = ApiClient::with_recordings(
            crate::test_support::recordings_with_store(store),
            None,
            Some(Arc::new(search_index(&fake))),
        )
        .await;
        let (get, post) = (Method::GET, Method::POST);

        for (method, route, expected, code) in [
            (&get, "recordings/missing", 404, "no_recording"),
            (&get, "recordings/id/file", 400, "no_name"),
            (&get, "recordings/id/file?name=a.mp4", 404, "no_file"),
            (&get, "recordings/id/transcript", 404, "no_transcript"),
            (&get, "recordings/id/frames/a.jpg", 404, "no_frame"),
            (
                &get,
                "recordings/id/frames/a..b.jpg",
                400,
                "invalid_frame_name",
            ),
            (&get, "recordings/id/unknown", 404, "not_found"),
            (
                &post,
                "recordings/active/publish",
                409,
                "recording_not_finished",
            ),
            (&post, "recordings/id/publish", 409, "recording_not_moq"),
            (&get, "search?q=hello&limit=51", 400, "invalid_limit"),
        ] {
            // Act
            let (status, body) = api.send(method, &format!("apps/anon/{route}")).await;

            // Assert
            assert_eq!(status, expected, "{route}");
            assert_eq!(body, json!({ "error": code }).to_string(), "{route}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn search_answers_503_when_it_is_not_configured() {
        // Arrange
        let api = ApiClient::with_recordings(recordings(1), None, None).await;

        // Act
        let (status, body) = api.send(&Method::GET, "apps/anon/search?q=hello").await;

        // Assert
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, r#"{"error":"search_unavailable"}"#);
    }

    #[tokio::test]
    async fn search_filters_by_the_viewers_prefix_and_anyone_filters_by_app_only() {
        // Arrange
        let now = unix_now();
        let token = json!({
            "appId": "anon",
            "isRelay": false,
            "claims": { "appId": "anon", "subscribe": "room", "iat": now, "exp": now + 60 },
        })
        .to_string();
        let vts = StubServer::run(StatusCode::OK, token).await;
        let fake = fake_search_server(768).await;
        fake.set_groups(json!([{
            "id": "rec-1",
            "hits": [{
                "id": "point-1",
                "score": 0.9,
                "payload": {
                    "app": "anon", "recording_id": "rec-1", "room": "anon/room/r1",
                    "scopes": ["anon", "anon/room", "anon/room/r1"],
                    "speaker": "alice", "start_ms": 1_000, "text": "こんにちは",
                    "recorded_at": 1_700_000_000_000_u64,
                }
            }]
        }]));
        let search = Some(Arc::new(search_index(&fake)));
        let scoped = ApiClient::with_recordings(
            authorized_recordings(&format!("{}/verify", vts.url())).await,
            Some("jwt"),
            search.clone(),
        )
        .await;

        // Act
        let (status, body) = scoped
            .send(&Method::GET, "apps/anon/search?q=hello&limit=5")
            .await;

        // Assert: a room-scoped token sends its prefix as the scopes filter
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["results"][0]["recording_id"], "rec-1");
        let requests = fake.requests.lock().unwrap().clone();
        let embedding = requests
            .iter()
            .find(|request| request.uri == "/v1/embeddings")
            .unwrap();
        assert_eq!(
            embedding.body["input"],
            json!(["task: search result | query: hello"])
        );
        let query = requests
            .iter()
            .find(|request| request.uri.ends_with("/points/query/groups"))
            .unwrap();
        assert_eq!(
            query.body["filter"]["must"],
            json!([
                {"key": "app", "match": {"value": "anon"}},
                {"key": "scopes", "match": {"value": "anon/room"}},
            ])
        );
        assert_eq!(query.body["limit"], 5_u64);

        // Act: Viewer::Anyone sends no scope filter
        let before = requests.len();
        let anonymous = ApiClient::with_recordings(recordings(1), None, search).await;
        let (status, _) = anonymous
            .send(&Method::GET, "apps/anon/search?q=hello")
            .await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        let requests = fake.requests.lock().unwrap().clone();
        let query = requests[before..]
            .iter()
            .find(|request| request.uri.ends_with("/points/query/groups"))
            .unwrap();
        assert_eq!(
            query.body["filter"]["must"],
            json!([{"key": "app", "match": {"value": "anon"}}])
        );
        assert_eq!(query.body["limit"], 10_u64);
    }

    #[tokio::test]
    async fn search_returns_no_results_for_a_relay_token() {
        // Arrange
        let now = unix_now();
        let relay = json!({
            "appId": "anon",
            "isRelay": true,
            "claims": { "appId": "anon", "subscribe": "room", "iat": now, "exp": now + 60 },
        })
        .to_string();
        let vts = StubServer::run(StatusCode::OK, relay).await;
        let fake = fake_search_server(768).await;
        let api = ApiClient::with_recordings(
            authorized_recordings(&format!("{}/verify", vts.url())).await,
            Some("jwt"),
            Some(Arc::new(search_index(&fake))),
        )
        .await;

        // Act
        let (status, body) = api.send(&Method::GET, "apps/anon/search?q=hello").await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"results":[]}"#);
        assert!(fake.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_warm_up_requests_health_once_and_answers_204() {
        // Arrange
        let fake = fake_search_server(768).await;
        let api =
            ApiClient::with_recordings(recordings(1), None, Some(Arc::new(search_index(&fake))))
                .await;

        // Act
        let (status, body) = api.send(&Method::POST, "apps/anon/search/warm-up").await;

        // Assert
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(body.is_empty());
        let requests = fake.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].uri, "/health");
    }

    #[tokio::test]
    async fn search_warm_up_answers_503_when_the_embedding_server_is_unhealthy() {
        // Arrange
        let fake = fake_search_server(768).await;
        fake.set_health_status(503);
        let api =
            ApiClient::with_recordings(recordings(1), None, Some(Arc::new(search_index(&fake))))
                .await;

        // Act
        let (status, body) = api.send(&Method::POST, "apps/anon/search/warm-up").await;

        // Assert
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, r#"{"error":"search_failed"}"#);
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn search_warm_up_without_a_valid_token_contacts_nothing() {
        // Arrange
        let rejecting = StubServer::run(StatusCode::UNAUTHORIZED, r#"{"error":"bad"}"#).await;
        let fake = fake_search_server(768).await;
        let api = ApiClient::with_recordings(
            authorized_recordings(&format!("{}/verify", rejecting.url())).await,
            Some("jwt"),
            Some(Arc::new(search_index(&fake))),
        )
        .await;

        // Act
        let (status, _) = api.send(&Method::POST, "apps/anon/search/warm-up").await;

        // Assert
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(fake.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_warm_up_for_a_relay_token_contacts_nothing_and_answers_204() {
        // Arrange
        let now = unix_now();
        let relay = json!({
            "appId": "anon",
            "isRelay": true,
            "claims": { "appId": "anon", "subscribe": "room", "iat": now, "exp": now + 60 },
        })
        .to_string();
        let vts = StubServer::run(StatusCode::OK, relay).await;
        let fake = fake_search_server(768).await;
        let api = ApiClient::with_recordings(
            authorized_recordings(&format!("{}/verify", vts.url())).await,
            Some("jwt"),
            Some(Arc::new(search_index(&fake))),
        )
        .await;

        // Act
        let (status, _) = api.send(&Method::POST, "apps/anon/search/warm-up").await;

        // Assert
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(fake.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_warm_up_answers_503_when_search_is_not_configured() {
        // Arrange
        let api = ApiClient::with_recordings(recordings(1), None, None).await;

        // Act
        let (status, body) = api.send(&Method::POST, "apps/anon/search/warm-up").await;

        // Assert
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, r#"{"error":"search_unavailable"}"#);
    }

    #[tokio::test]
    async fn an_internal_error_answers_500_without_its_detail() {
        // Act
        let response = internal_error(&anyhow::anyhow!("gs://recordings/app/room unreadable"));

        // Assert
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, r#"{"error":"internal_error"}"#);
    }

    #[test]
    fn answers_cors_only_for_an_allowed_origin() {
        // Arrange
        let allowed = vec!["http://localhost:5173".to_string()];
        let mut from_meeting = HeaderMap::new();
        from_meeting.insert(ORIGIN, HeaderValue::from_static("http://localhost:5173"));
        let mut from_elsewhere = HeaderMap::new();
        from_elsewhere.insert(ORIGIN, HeaderValue::from_static("http://evil.example"));

        // Act / Assert
        assert_eq!(
            allowed_origin(&from_meeting, &allowed),
            Some(HeaderValue::from_static("http://localhost:5173"))
        );
        assert_eq!(allowed_origin(&from_elsewhere, &allowed), None);
        assert_eq!(allowed_origin(&HeaderMap::new(), &allowed), None);
    }
}
