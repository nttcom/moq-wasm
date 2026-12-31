use std::{collections::HashMap, convert::Infallible, sync::Arc};

use auth_token::AuthorizeError;
use http_body_util::{Either, Full, combinators::BoxBody};
use http_server::{HttpServer, bearer_token, query_params};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    header::{
        ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
        CACHE_CONTROL, CONTENT_TYPE, HeaderValue, ORIGIN, VARY,
    },
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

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

struct ApiState {
    recordings: Arc<Recordings>,
    allowed_origins: Vec<String>,
    search: Option<Arc<SearchIndex>>,
}

/// A POST from a page outside `allowed_origins` is refused: CORS alone would
/// only hide the answer from that page, and a form or a `text/plain` fetch
/// needs no preflight.
pub(crate) fn run(
    listener: TcpListener,
    recordings: Arc<Recordings>,
    allowed_origins: Vec<String>,
    search: Option<Arc<SearchIndex>>,
) -> HttpServer {
    let state = Arc::new(ApiState {
        recordings,
        allowed_origins,
        search,
    });
    HttpServer::run(listener, move |request, _peer| {
        let state = Arc::clone(&state);
        traced(
            request,
            |request| async move { route(request, &state).await },
        )
    })
}

/// The routes `recorder bot` calls, on a listener of their own so that no
/// Ingress routes to them. No page calls them, so they carry no CORS
/// headers.
pub(crate) fn run_bot(listener: TcpListener, bots: Arc<BotRecordings>) -> HttpServer {
    HttpServer::run(listener, move |request, _peer| {
        let bots = Arc::clone(&bots);
        traced(
            request,
            |request| async move { bot_route(request, &bots).await },
        )
    })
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
    telemetry_otlp::record_response_status(span, route(request)).await
}

async fn route(request: Request<Incoming>, state: &ApiState) -> ApiResponse {
    let (parts, _body) = request.into_parts();
    let headers = &parts.headers;
    let origin = allowed_origin(headers, &state.allowed_origins);
    let foreign_post =
        parts.method == Method::POST && headers.contains_key(ORIGIN) && origin.is_none();
    let response = async {
        let route = authorize(parse(&parts.method, &parts.uri)?, headers, state).await?;
        if foreign_post {
            return Err(Refusal::Status(StatusCode::FORBIDDEN, "forbidden"));
        }
        respond(route, bearer_token(headers), state).await
    }
    .await
    .unwrap_or_else(|refusal| match refusal {
        Refusal::Status(status, error) => error_response(status, error),
        Refusal::Internal(error) => internal_error(&error),
    });
    with_cors(response, origin)
}

/// `Scope` is `()` as parsed. Only `authorize` makes a `Route<SearchScope>`,
/// the one `respond` takes, and it must rebuild every variant to do so: a new
/// route does not compile until it says there who may call it. Every
/// `RecordingRoute` is open to whoever may view the recording.
#[derive(Debug, PartialEq)]
enum Route<Scope> {
    Preflight,
    Health,
    RoomRecordings(String),
    AppRecordings(String),
    Recording(RecordingKey, RecordingRoute),
    Search(String, Scope, HashMap<String, String>),
    WarmUpSearch(String, Scope),
}

#[derive(Debug, PartialEq)]
enum RecordingRoute {
    State,
    File(Option<String>),
    Transcript,
    Frame(String),
    Publish,
}

fn parse(method: &Method, uri: &Uri) -> Result<Route<()>, Refusal> {
    let mut query = query_params(uri.query());
    let segments: Vec<&str> = uri.path().trim_matches('/').split('/').collect();
    Ok(match (method, segments.as_slice()) {
        (&Method::OPTIONS, _) => Route::Preflight,
        (&Method::GET, ["healthz"]) => Route::Health,
        (&Method::GET, ["recordings"]) => {
            let namespace = query.get("namespace_prefix").map_or("", String::as_str);
            Route::RoomRecordings(non_empty(namespace)?)
        }
        (&Method::GET, ["apps", app, "recordings"]) => Route::AppRecordings(non_empty(app)?),
        (_, ["apps", app, "recordings", id, rest @ ..]) => {
            let route = match (method, rest) {
                (&Method::GET, []) => RecordingRoute::State,
                (&Method::GET, ["file"]) => RecordingRoute::File(query.remove("name")),
                (&Method::GET, ["transcript"]) => RecordingRoute::Transcript,
                (&Method::GET, ["frames", name]) => RecordingRoute::Frame(name.to_string()),
                (&Method::POST, ["publish"]) => RecordingRoute::Publish,
                _ => return Err(not_found()),
            };
            let key = RecordingKey::new(&non_empty(app)?, &non_empty(id)?)
                .ok_or(Refusal::Status(StatusCode::NOT_FOUND, "no_recording"))?;
            Route::Recording(key, route)
        }
        (&Method::GET, ["apps", app, "search"]) => Route::Search(non_empty(app)?, (), query),
        (&Method::POST, ["apps", app, "search", "warm-up"]) => {
            Route::WarmUpSearch(non_empty(app)?, ())
        }
        _ => return Err(not_found()),
    })
}

/// Checks the token before the lookup and answers an out-of-scope recording
/// like a missing one (404), so no caller can probe for IDs.
async fn authorize(
    route: Route<()>,
    headers: &HeaderMap,
    state: &ApiState,
) -> Result<Route<SearchScope>, Refusal> {
    let recordings = &state.recordings;
    Ok(match route {
        Route::Preflight => Route::Preflight,
        Route::Health => Route::Health,
        Route::RoomRecordings(namespace) => {
            recordings.authorize(headers, &namespace).await?;
            Route::RoomRecordings(namespace)
        }
        Route::AppRecordings(app) => {
            recordings.authorize(headers, &app).await?;
            Route::AppRecordings(app)
        }
        Route::Recording(key, route) => {
            let viewer = recordings.viewer(headers).await?;
            match recordings.namespace(&key).await? {
                Some(namespace) if viewer.may_view(&namespace) => Route::Recording(key, route),
                _ => return Err(Refusal::Status(StatusCode::NOT_FOUND, "no_recording")),
            }
        }
        Route::Search(app, (), query) => {
            let viewer = recordings.viewer(headers).await?;
            Route::Search(app, viewer.search_scope(), query)
        }
        Route::WarmUpSearch(app, ()) => {
            let viewer = recordings.viewer(headers).await?;
            Route::WarmUpSearch(app, viewer.search_scope())
        }
    })
}

async fn respond(
    route: Route<SearchScope>,
    bearer: Option<&str>,
    state: &ApiState,
) -> Result<ApiResponse, Refusal> {
    let recordings = &state.recordings;
    Ok(match route {
        Route::Preflight => http_server::empty_response(StatusCode::NO_CONTENT).map(Either::Left),
        Route::Health => http_server::healthz_response().map(Either::Left),
        Route::RoomRecordings(namespace) => {
            json_response(StatusCode::OK, &recordings.list(&namespace).await?)
        }
        Route::AppRecordings(app) => {
            json_response(StatusCode::OK, &recordings.app_recordings(&app).await?)
        }
        Route::Recording(key, RecordingRoute::State) => {
            found(recordings.get(&key).await?, "no_recording")
        }
        Route::Recording(key, RecordingRoute::File(name)) => match name {
            None => error_response(StatusCode::BAD_REQUEST, "no_name"),
            Some(name) => found(recordings.file_url(&key, &name).await?, "no_file"),
        },
        Route::Recording(key, RecordingRoute::Transcript) => {
            found(recordings.transcript(&key).await?, "no_transcript")
        }
        Route::Recording(_, RecordingRoute::Frame(name)) if !store::valid_frame_name(&name) => {
            error_response(StatusCode::BAD_REQUEST, "invalid_frame_name")
        }
        Route::Recording(key, RecordingRoute::Frame(name)) => {
            match recordings.frame(&key, &name).await? {
                Some(jpeg) => jpeg_response(jpeg),
                None => error_response(StatusCode::NOT_FOUND, "no_frame"),
            }
        }
        Route::Recording(key, RecordingRoute::Publish) => {
            match recordings.publish(&key, bearer).await {
                Ok(Some(replay)) => replay_response(replay),
                Ok(None) => error_response(StatusCode::NOT_FOUND, "no_recording"),
                Err(PublishRejection::NotReady) => {
                    error_response(StatusCode::CONFLICT, "recording_not_finished")
                }
                Err(PublishRejection::NotMoq) => {
                    error_response(StatusCode::CONFLICT, "recording_not_moq")
                }
                Err(PublishRejection::Unreadable(error)) => {
                    tracing::warn!(recording_id = %key.id(), %error, "recording replay refused");
                    error_response(StatusCode::CONFLICT, "recording_unreadable")
                }
                Err(PublishRejection::Capacity) => {
                    error_response(StatusCode::SERVICE_UNAVAILABLE, "replay_busy")
                }
                Err(PublishRejection::Internal(error)) => return Err(error.into()),
            }
        }
        Route::Search(app, scope, query) => search(state, &app, &scope, &query).await?,
        Route::WarmUpSearch(app, scope) => warm_up_search(state, &app, &scope).await,
    })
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

impl From<anyhow::Error> for Refusal {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

fn not_found() -> Refusal {
    Refusal::Status(StatusCode::NOT_FOUND, "not_found")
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
) -> Result<ApiResponse, Refusal> {
    let q = query.get("q").map(|q| q.trim()).unwrap_or("");
    if q.is_empty() || q.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return Err(Refusal::Status(StatusCode::BAD_REQUEST, "invalid_query"));
    }
    let limit = match query.get("limit") {
        None => DEFAULT_SEARCH_LIMIT,
        Some(value) => match value.parse::<usize>() {
            Ok(limit) if (1..=MAX_SEARCH_LIMIT).contains(&limit) => limit,
            _ => {
                return Err(Refusal::Status(StatusCode::BAD_REQUEST, "invalid_limit"));
            }
        },
    };
    let Some(index) = &state.search else {
        return Err(Refusal::Status(
            StatusCode::SERVICE_UNAVAILABLE,
            "search_unavailable",
        ));
    };
    let hits = match scope {
        SearchScope::Nothing => Vec::new(),
        SearchScope::Everything => index.search(app, None, q, limit).await?,
        SearchScope::Prefix(prefix) => index.search(app, Some(prefix), q, limit).await?,
    };
    tracing::info!(app_id = %app, result_count = hits.len(), "recording search served");
    Ok(json_response(StatusCode::OK, &json!({ "results": hits })))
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

fn found(value: Option<Value>, missing: &'static str) -> ApiResponse {
    match value {
        Some(value) => json_response(StatusCode::OK, &value),
        None => error_response(StatusCode::NOT_FOUND, missing),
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
        authorized_recordings, fake_search_server, recorded_video_archive, recordings,
        search_index, stored_room_at, with_unreadable_catalog,
    };

    #[test]
    fn a_route_naming_an_empty_app_or_room_is_refused_before_authorization() {
        // Arrange
        let parse = |method, uri: &'static str| match parse(&method, &Uri::from_static(uri)) {
            Ok(route) => Ok(route),
            Err(Refusal::Status(status, error)) => Err((status.as_u16(), error)),
            Err(Refusal::Internal(error)) => panic!("{error:#}"),
        };

        // Act / Assert
        for (method, uri) in [
            (Method::GET, "/apps//recordings"),
            (Method::GET, "/recordings?namespace_prefix="),
            (Method::GET, "/recordings"),
            (Method::GET, "/apps//recordings/id"),
            (Method::GET, "/apps/app/recordings//file"),
            (Method::GET, "/apps//search"),
            (Method::POST, "/apps//search/warm-up"),
        ] {
            assert_eq!(parse(method, uri), Err((400, "invalid_request")), "{uri}");
        }
        assert_eq!(
            parse(Method::GET, "/apps/app/recordings/a.b"),
            Err((404, "no_recording"))
        );
        assert_eq!(
            parse(Method::GET, "/apps/app/recordings"),
            Ok(Route::AppRecordings("app".to_string()))
        );
        assert_eq!(
            parse(Method::POST, "/apps/app/search/warm-up"),
            Ok(Route::WarmUpSearch("app".to_string(), ()))
        );
    }

    #[tokio::test]
    async fn every_route_but_the_health_check_and_preflight_needs_a_token() {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, "{}").await;
        let api = ApiClient::run(vts.url(), None).await;

        for (method, route) in [
            (Method::GET, "recordings?namespace_prefix=anon/room"),
            (Method::GET, "apps/anon/recordings"),
            (Method::GET, "apps/anon/recordings/id"),
            (Method::GET, "apps/anon/recordings/id/file?name=a.mp4"),
            (Method::GET, "apps/anon/recordings/id/transcript"),
            (Method::GET, "apps/anon/recordings/id/frames/1000-a.jpg"),
            (Method::POST, "apps/anon/recordings/id/publish"),
            (Method::GET, "apps/anon/search?q=hello"),
            (Method::POST, "apps/anon/search/warm-up"),
        ] {
            // Act
            let (status, body) = api.send(&method, route).await;
            let preflight = api.send(&Method::OPTIONS, route).await;

            // Assert
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {route}");
            assert_eq!(body, r#"{"error":"unauthorized"}"#, "{method} {route}");
            assert_eq!(preflight.0, StatusCode::NO_CONTENT, "OPTIONS {route}");
        }
        // Act / Assert: the health check is open
        let health = api.send(&Method::GET, "healthz").await;
        assert_eq!(health.0, StatusCode::OK);
        // Act / Assert: what is no route says so without asking for a token
        for (method, route) in [
            (Method::GET, "apps/anon/unknown"),
            (Method::POST, "apps/anon/recordings"),
            (Method::GET, "apps/anon/recordings/id/unknown"),
            (Method::DELETE, "apps//recordings/id"),
            (Method::POST, "apps/anon/search"),
        ] {
            let (status, body) = api.send(&method, route).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {route}");
            assert_eq!(body, r#"{"error":"not_found"}"#, "{method} {route}");
        }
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

    #[tokio::test]
    async fn a_token_scoped_outside_the_namespace_may_not_list_it() {
        // Arrange
        let now = unix_now();
        let token = json!({
            "appId": "anon",
            "isRelay": false,
            "claims": { "appId": "anon", "subscribe": "other", "iat": now, "exp": now + 60 },
        });
        let vts = StubServer::run(StatusCode::OK, token.to_string()).await;
        let api = ApiClient::run(vts.url(), Some("jwt")).await;

        for route in [
            "recordings?namespace_prefix=anon/room",
            "apps/anon/recordings",
        ] {
            // Act
            let (status, body) = api.send(&Method::GET, route).await;

            // Assert
            assert_eq!(status, StatusCode::FORBIDDEN, "{route}");
            assert_eq!(body, r#"{"error":"forbidden"}"#, "{route}");
        }
    }

    struct ApiClient {
        _server: HttpServer,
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
                _server: run(listener, Arc::new(recordings), Vec::new(), search),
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
        // `future` is a finished MoQ recording of a draft this build cannot read
        let mut future = finished.clone();
        future.id = "future".to_string();
        future.format = crate::room_state::RecordingFormat::Moq;
        // `garbled` is one whose only catalog cannot be parsed
        let mut garbled = future.clone();
        garbled.id = "garbled".to_string();
        for record in [&finished, &active, &future, &garbled] {
            store.write_state(record).await.unwrap();
        }
        let archive = with_unreadable_catalog(recorded_video_archive(0));
        stored_room_at(
            &store,
            &RecordingKey::in_room(&garbled.namespace_prefix, &garbled.id).unwrap(),
            &garbled.namespace_prefix,
            vec![("anon/room/alice", vec![archive])],
        )
        .await;
        let key = RecordingKey::in_room(&future.namespace_prefix, &future.id).unwrap();
        store
            .object_store()
            .put(
                &store.recording_dir(&key).join("manifest.json"),
                PutPayload::from(
                    r#"{"version":2,"format":"moq","drafts":{"msf":"draft-99","loc":"draft-04"}}"#,
                ),
            )
            .await
            .unwrap();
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
            (
                &post,
                "recordings/future/publish",
                409,
                "recording_unreadable",
            ),
            (
                &post,
                "recordings/garbled/publish",
                409,
                "recording_unreadable",
            ),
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
        assert_eq!(body["results"][0]["recorded_at_ms"], 1_700_000_000_000_u64);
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
    async fn a_post_from_a_page_of_another_origin_is_refused_before_it_acts() {
        // Arrange
        let fake = fake_search_server(768).await;
        let api =
            ApiClient::with_recordings(recordings(1), None, Some(Arc::new(search_index(&fake))))
                .await;

        // Act
        let response = api
            .http
            .post(format!("{}/apps/anon/search/warm-up", api.base_url))
            .header("Origin", "http://evil.example")
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status().as_u16(), 403);
        assert_eq!(response.text().await.unwrap(), r#"{"error":"forbidden"}"#);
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
