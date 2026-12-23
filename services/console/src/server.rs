mod project_routes;
#[cfg(test)]
mod test_support;

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use app_registry::{App, DocumentStore, RegistryStore, StreamKey};
use auth_token::unix_now;
use http_body_util::{Either, Full};
use http_server::{
    HttpServer, JsonResponse, empty_response, error_response, json_response, query_params,
    raw_json_response,
};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{
        CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, HeaderValue, LOCATION, ORIGIN,
        X_CONTENT_TYPE_OPTIONS,
    },
};
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tracing::Instrument;

use crate::{
    apps::{self, Creation, TokenScope},
    identity::{Caller, Identity},
    input::{CreateStreamKeyRequest, InvalidInput, IssueTokenRequest, NameRequest},
    projects::Projects,
    recordings::{PublishAnswer, RecorderClient, SearchAnswer},
    static_files::StaticFiles,
    usage::{ObservabilityClient, UsageAnswer},
};

pub(crate) const CSRF_HEADER: &str = "x-console-request";
const SEC_FETCH_SITE: &str = "sec-fetch-site";
const READ_TOKEN_TTL_SECONDS: u64 = 60;
const CONTENT_SECURITY: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; img-src 'self' data:; media-src 'self' https://storage.googleapis.com blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

fn content_security(relay_url: Option<&str>, connect_src: Option<&str>) -> String {
    let mut sources = vec!["'self'".to_owned()];
    if let Some(origin) = relay_url
        .and_then(|url| Url::parse(url).ok())
        .map(|url| url.origin().ascii_serialization())
        .filter(|origin| origin != "null")
    {
        let websocket = origin
            .strip_prefix("https://")
            .map(|rest| format!("wss://{rest}"));
        sources.push(origin);
        sources.extend(websocket);
    }
    if let Some(connect_src) = connect_src {
        sources.extend(connect_src.split_whitespace().map(str::to_owned));
    }
    CONTENT_SECURITY.replace(
        "connect-src 'self';",
        &format!("connect-src {};", sources.join(" ")),
    )
}

fn validate_connect_src(value: &str) -> anyhow::Result<()> {
    for source in value.split_whitespace() {
        if source.contains(';') || source.contains(',') || allows_any_host(source) {
            anyhow::bail!("CONSOLE_RELAY_CONNECT_SRC has an invalid CSP source: {source}");
        }
    }
    Ok(())
}

/// Rejects CSP sources that match any host: a bare or port-only wildcard, a
/// scheme-only source (`https:`), or a wildcard host (`https://*`).
fn allows_any_host(source: &str) -> bool {
    let rest = match source.split_once("://") {
        Some((scheme, rest)) => {
            if scheme.is_empty() || scheme == "*" {
                return true;
            }
            rest
        }
        None => {
            if let Some((scheme, port)) = source.split_once(':')
                && port.is_empty()
                && !scheme.is_empty()
                && !scheme.contains('/')
            {
                return true;
            }
            source
        }
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if let Some(inner) = authority.strip_prefix('[') {
        inner.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.is_empty()
        || host == "*"
        || host == "*."
        || (host.starts_with('*') && !host.starts_with("*."))
}

pub struct ConsoleState {
    identity: Identity,
    store: RegistryStore,
    projects: DocumentStore<Projects>,
    static_files: Option<StaticFiles>,
    relay_url: Option<String>,
    ingest_host: Option<String>,
    observability: Option<ObservabilityClient>,
    recorder: Option<RecorderClient>,
    content_security: HeaderValue,
}

impl ConsoleState {
    pub fn new(
        identity: Identity,
        store: RegistryStore,
        projects: DocumentStore<Projects>,
        static_dir: Option<PathBuf>,
        relay_url: Option<String>,
    ) -> Self {
        let content_security = HeaderValue::from_str(&content_security(relay_url.as_deref(), None))
            .unwrap_or_else(|_| HeaderValue::from_static(CONTENT_SECURITY));
        Self {
            identity,
            store,
            projects,
            static_files: static_dir.map(StaticFiles::new),
            relay_url,
            ingest_host: None,
            observability: None,
            recorder: None,
            content_security,
        }
    }

    pub fn with_ingest_host(mut self, host: String) -> Self {
        self.ingest_host = Some(host);
        self
    }

    /// Extra CSP `connect-src` sources, space-separated, for relay hosts other than
    /// `CONSOLE_RELAY_URL`'s origin (for example per-pod relay hosts after GOAWAY).
    pub fn with_relay_connect_src(mut self, connect_src: &str) -> anyhow::Result<Self> {
        validate_connect_src(connect_src)?;
        let policy = content_security(self.relay_url.as_deref(), Some(connect_src));
        self.content_security = HeaderValue::from_str(&policy).map_err(|_| {
            anyhow::anyhow!("CONSOLE_RELAY_CONNECT_SRC has invalid header characters")
        })?;
        Ok(self)
    }

    pub fn with_observability(mut self, base_url: &str) -> anyhow::Result<Self> {
        self.observability = Some(ObservabilityClient::new(base_url)?);
        Ok(self)
    }

    pub fn with_recorder(mut self, base_url: &str) -> anyhow::Result<Self> {
        self.recorder = Some(RecorderClient::new(base_url)?);
        Ok(self)
    }
}

pub struct ConsoleServer {
    _http: HttpServer,
}

impl ConsoleServer {
    pub fn run(listener: TcpListener, state: Arc<ConsoleState>) -> Self {
        Self {
            _http: HttpServer::run(listener, move |request, _peer| {
                handle(request, state.clone())
            }),
        }
    }
}

struct Refusal(StatusCode, &'static str);

impl Refusal {
    fn response(self) -> JsonResponse {
        error_response(self.0, self.1)
    }
}

type ApiResponse = Response<Either<Full<Bytes>, reqwest::Body>>;

fn json_body(response: JsonResponse) -> ApiResponse {
    response.map(Either::Left)
}

async fn handle(request: Request<Incoming>, state: Arc<ConsoleState>) -> ApiResponse {
    let (head, body) = request.into_parts();
    let span = tracing::info_span!(
        "console.request",
        "http.request.method" = %head.method,
        "url.path" = head.uri.path(),
        "http.response.status_code" = tracing::field::Empty,
    );
    telemetry_otlp::continue_trace_from(&span, &head.headers);
    let replay = replay_route(&head.method, head.uri.path());
    let mut response = async {
        if head.method != Method::GET
            && !is_same_origin_request(&head.headers)
            && !(replay.is_some() && is_same_origin_fetch(&head.headers))
        {
            json_body(error_response(StatusCode::FORBIDDEN, "forbidden"))
        } else if let Some((app_id, id)) = replay {
            recording_publish(&head.headers, app_id, id, &state)
                .await
                .unwrap_or_else(|refusal| json_body(refusal.response()))
        } else {
            json_body(
                route(
                    head.method.clone(),
                    head.uri.path(),
                    head.uri.query(),
                    &head.headers,
                    body,
                    &state,
                )
                .await,
            )
        }
    }
    .instrument(span.clone())
    .await;
    span.record("http.response.status_code", response.status().as_u16());
    let headers = response.headers_mut();
    headers.insert(CONTENT_SECURITY_POLICY, state.content_security.clone());
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers
        .entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

async fn route(
    method: Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Incoming,
    state: &ConsoleState,
) -> JsonResponse {
    let handled = if let Some((app_id, action)) = resource_route(path, "/api/apps/") {
        match (method, action.as_slice()) {
            (Method::POST, ["tokens"]) => issue_token(headers, body, app_id, state).await,
            (Method::POST, ["secret"]) => rotate_secret(headers, app_id, state).await,
            (Method::PATCH, []) => rename_app(headers, body, app_id, state).await,
            (Method::GET, ["usage"]) => app_usage(headers, query, app_id, state).await,
            (Method::GET, ["recordings"]) => app_recordings(headers, app_id, state).await,
            (Method::GET, ["recordings", id, "file"]) => {
                recording_file(headers, query, app_id, id, state).await
            }
            (Method::GET, ["recordings", id, "transcript"]) => {
                recording_transcript(headers, app_id, id, state).await
            }
            (Method::GET, ["recordings", id, "frames", name]) => {
                recording_frame(headers, app_id, id, name, state).await
            }
            (Method::GET, ["search"]) => app_search(headers, query, app_id, state).await,
            (Method::POST, ["search", "warm-up"]) => {
                app_search_warm_up(headers, app_id, state).await
            }
            (Method::GET, ["stream-keys"]) => list_stream_keys(headers, app_id, state).await,
            (Method::POST, ["stream-keys"]) => {
                create_stream_key(headers, body, app_id, state).await
            }
            (Method::DELETE, ["stream-keys", key_id]) => {
                delete_stream_key(headers, app_id, key_id, state).await
            }
            (Method::DELETE, []) => delete_app(headers, app_id, state).await,
            _ => Err(NOT_FOUND),
        }
    } else if let Some((project_id, action)) = resource_route(path, "/api/projects/") {
        project_routes::route(method, project_id, &action, query, headers, body, state).await
    } else {
        match (method, path) {
            (Method::GET, "/api/me") => me(headers, state).await,
            (Method::GET, "/api/projects") => project_routes::list(headers, state).await,
            (Method::POST, "/api/projects") => project_routes::create(headers, body, state).await,
            (Method::GET, path) if !path.starts_with("/api/") => {
                return static_file(path, state).await;
            }
            _ => Err(NOT_FOUND),
        }
    };
    handled.unwrap_or_else(Refusal::response)
}

/// The app and recording IDs of the replay route, the only one that answers a stream.
fn replay_route<'a>(method: &Method, path: &'a str) -> Option<(&'a str, &'a str)> {
    let (app_id, action) = resource_route(path, "/api/apps/")?;
    match action.as_slice() {
        ["recordings", id, "publish"] if *method == Method::POST => Some((app_id, id)),
        _ => None,
    }
}

/// Splits `{prefix}{id}/{action...}` into the ID and the action's `/`-separated elements.
fn resource_route<'a>(path: &'a str, prefix: &str) -> Option<(&'a str, Vec<&'a str>)> {
    let rest = path.strip_prefix(prefix)?;
    Some(match rest.split_once('/') {
        Some((id, action)) => (id, action.split('/').collect()),
        None => (rest, Vec::new()),
    })
}

async fn static_file(path: &str, state: &ConsoleState) -> JsonResponse {
    let file = match &state.static_files {
        Some(static_files) => static_files.get(path).await,
        None => None,
    };
    let Some(file) = file else {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    };
    let cache_control = file.cache_control();
    let mut response = Response::new(Full::from(file.bytes));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(file.content_type));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    response
}

async fn me(headers: &HeaderMap, state: &ConsoleState) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    Ok(json_response(
        StatusCode::OK,
        &json!({
            "email": caller.email.as_str(),
            "relayUrl": state.relay_url,
            "ingestHost": state.ingest_host,
        }),
    ))
}

async fn issue_token(
    headers: &HeaderMap,
    body: Incoming,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: IssueTokenRequest = read_json(body).await?;
    let scope = request.scope().map_err(invalid_input)?;
    let project_ids = caller_projects(&caller, state).await?;
    respond(
        apps::issue_token(&state.store, &project_ids, app_id, scope, unix_now()).await,
        |issued| {
            tracing::info!(app_id, expires_at = issued.expires_at, "token issued");
            json_response(
                StatusCode::OK,
                &json!({ "token": issued.token, "expiresAt": issued.expires_at }),
            )
        },
    )
}

async fn rename_app(
    headers: &HeaderMap,
    body: Incoming,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: NameRequest = read_json(body).await?;
    let name = request.name().map_err(invalid_input)?;
    let project_ids = caller_projects(&caller, state).await?;
    respond(
        apps::rename_app(&state.store, &project_ids, app_id, name).await,
        |app| {
            tracing::info!(app_id, "app renamed");
            json_response(StatusCode::OK, &json!({ "app": app_json(&app) }))
        },
    )
}

async fn rotate_secret(
    headers: &HeaderMap,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let project_ids = caller_projects(&caller, state).await?;
    respond(
        apps::rotate_secret(&state.store, &project_ids, app_id, unix_now()).await,
        |app| {
            tracing::info!(app_id = %app.app_id, "secret rotated");
            json_response(StatusCode::OK, &app_with_secret_json(&app))
        },
    )
}

async fn delete_app(
    headers: &HeaderMap,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let project_ids = caller_projects(&caller, state).await?;
    respond(
        apps::delete_app(&state.store, &project_ids, app_id).await,
        |()| {
            tracing::info!(app_id, "app deleted");
            empty_response(StatusCode::NO_CONTENT)
        },
    )
}

async fn list_stream_keys(
    headers: &HeaderMap,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let project_ids = caller_projects(&caller, state).await?;
    let apps = state.store.load().await.map_err(registry_unavailable)?;
    let app = apps
        .get(app_id)
        .filter(|app| apps::reachable(app, &project_ids))
        .ok_or(NO_APP)?;
    let stream_keys: Vec<Value> = app.stream_keys.iter().map(stream_key_json).collect();
    Ok(json_response(
        StatusCode::OK,
        &json!({ "streamKeys": stream_keys }),
    ))
}

async fn create_stream_key(
    headers: &HeaderMap,
    body: Incoming,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: CreateStreamKeyRequest = read_json(body).await?;
    let stream_key = request.stream_key().map_err(invalid_input)?;
    let project_ids = caller_projects(&caller, state).await?;
    let created =
        apps::create_stream_key(&state.store, &project_ids, app_id, stream_key, unix_now())
            .await
            .map_err(registry_unavailable)?
            .ok_or(NO_APP)?;
    match created {
        Creation::Created(key) => {
            tracing::info!(app_id, stream_key_id = %key.key_id, "stream key created");
            Ok(json_response(
                StatusCode::CREATED,
                &json!({ "streamKey": stream_key_json(&key), "secret": key.secret }),
            ))
        }
        Creation::LimitReached => Err(Refusal(StatusCode::BAD_REQUEST, "too_many_stream_keys")),
    }
}

async fn delete_stream_key(
    headers: &HeaderMap,
    app_id: &str,
    key_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let project_ids = caller_projects(&caller, state).await?;
    let removed = apps::delete_stream_key(&state.store, &project_ids, app_id, key_id)
        .await
        .map_err(registry_unavailable)?
        .ok_or(NO_APP)?;
    if !removed {
        return Err(Refusal(StatusCode::NOT_FOUND, "no_stream_key"));
    }
    tracing::info!(app_id, stream_key_id = key_id, "stream key deleted");
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn app_usage(
    headers: &HeaderMap,
    query: Option<&str>,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    if app_id == apps::DEMO_APP_ID {
        return demo_usage(&caller, query, state).await;
    }
    let observability = state
        .observability
        .as_ref()
        .ok_or(OBSERVABILITY_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, state).await?;
    usage_answer(observability.usage(&token, query).await, app_id)
}

async fn demo_usage(
    caller: &Caller,
    query: Option<&str>,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let in_demo_project = {
        let projects = state.projects.load().await.map_err(registry_unavailable)?;
        projects
            .of_member(&caller.email)
            .any(|(project, _)| project.name == apps::DEMO_PROJECT_NAME)
    };
    if !in_demo_project {
        return Err(NO_APP);
    }
    let observability = state
        .observability
        .as_ref()
        .ok_or(OBSERVABILITY_UNAVAILABLE)?;
    let token = demo_read_token(state).await?;
    usage_answer(
        observability.demo_usage(&token, query).await,
        apps::DEMO_APP_ID,
    )
}

async fn demo_read_token(state: &ConsoleState) -> Result<String, Refusal> {
    match apps::demo_read_token(&state.store, unix_now(), READ_TOKEN_TTL_SECONDS).await {
        Ok(Some(token)) => Ok(token),
        Ok(None) => {
            tracing::warn!("relay app missing from the registry");
            Err(OBSERVABILITY_UNAVAILABLE)
        }
        Err(error) => Err(registry_unavailable(error)),
    }
}

fn usage_answer(
    answer: anyhow::Result<UsageAnswer>,
    app_id: &str,
) -> Result<JsonResponse, Refusal> {
    match answer {
        Ok(UsageAnswer::Usage(body)) => Ok(raw_json_response(StatusCode::OK, body)),
        Ok(UsageAnswer::InvalidRange) => Err(Refusal(StatusCode::BAD_REQUEST, "invalid_range")),
        Err(error) => {
            tracing::warn!(app_id, error = format!("{error:#}"), "usage not read");
            Err(OBSERVABILITY_UNAVAILABLE)
        }
    }
}

async fn app_recordings(
    headers: &HeaderMap,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let recorder = state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, state).await?;
    match recorder.recordings(&token, app_id).await {
        Ok(body) => Ok(raw_json_response(StatusCode::OK, body)),
        Err(error) => {
            tracing::warn!(app_id, error = format!("{error:#}"), "recordings not read");
            Err(RECORDER_UNAVAILABLE)
        }
    }
}

async fn recording_file(
    headers: &HeaderMap,
    query: Option<&str>,
    app_id: &str,
    id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let recorder = state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let name = query_params(query)
        .remove("name")
        .ok_or(Refusal(StatusCode::BAD_REQUEST, "no_name"))?;
    let token = app_read_token(&caller, app_id, state).await?;
    match recorder.file_url(&token, app_id, id, &name).await {
        Ok(Some(url)) => {
            let mut response = empty_response(StatusCode::FOUND);
            let location = HeaderValue::from_str(url.as_str()).map_err(|_| RECORDER_UNAVAILABLE)?;
            response.headers_mut().insert(LOCATION, location);
            Ok(response)
        }
        Ok(None) => Err(Refusal(StatusCode::NOT_FOUND, "no_file")),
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

async fn recording_transcript(
    headers: &HeaderMap,
    app_id: &str,
    id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let recorder = state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, state).await?;
    match recorder.transcript(&token, app_id, id).await {
        Ok(Some(body)) => Ok(raw_json_response(StatusCode::OK, body)),
        Ok(None) => Err(Refusal(StatusCode::NOT_FOUND, "no_transcript")),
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

async fn recording_frame(
    headers: &HeaderMap,
    app_id: &str,
    id: &str,
    name: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let recorder = state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    if !valid_frame_name(name) {
        return Err(Refusal(StatusCode::BAD_REQUEST, "invalid_frame_name"));
    }
    let token = app_read_token(&caller, app_id, state).await?;
    match recorder.frame(&token, app_id, id, name).await {
        Ok(Some(body)) => {
            let mut response = Response::new(Full::from(body));
            let headers = response.headers_mut();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            headers.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            );
            Ok(response)
        }
        Ok(None) => Err(Refusal(StatusCode::NOT_FOUND, "no_frame")),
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

async fn recording_publish(
    headers: &HeaderMap,
    app_id: &str,
    id: &str,
    state: &ConsoleState,
) -> Result<ApiResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let recorder = state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let unavailable = |error: anyhow::Error| {
        tracing::warn!(
            app_id,
            recording_id = id,
            error = format!("{error:#}"),
            "replay not started"
        );
        RECORDER_UNAVAILABLE
    };
    let read_token = app_read_token(&caller, app_id, state).await?;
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
        state,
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

fn valid_frame_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

async fn app_search(
    headers: &HeaderMap,
    query: Option<&str>,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let recorder = state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let mut params = query_params(query);
    let q = params.remove("q").unwrap_or_default();
    let token = app_read_token(&caller, app_id, state).await?;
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

async fn app_search_warm_up(
    headers: &HeaderMap,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let recorder = state.recorder.as_ref().ok_or(RECORDER_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, state).await?;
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

const OBSERVABILITY_UNAVAILABLE: Refusal =
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "observability_unavailable");
const RECORDER_UNAVAILABLE: Refusal =
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "recorder_unavailable");
const NO_RECORDING: Refusal = Refusal(StatusCode::NOT_FOUND, "no_recording");
const SEARCH_FAILED: Refusal = Refusal(StatusCode::SERVICE_UNAVAILABLE, "search_failed");
const NO_APP: Refusal = Refusal(StatusCode::NOT_FOUND, "no_app");
const NOT_FOUND: Refusal = Refusal(StatusCode::NOT_FOUND, "not_found");

/// The IDs of the projects `caller` is a member of: the apps the per-app routes may reach.
async fn caller_projects(
    caller: &Caller,
    state: &ConsoleState,
) -> Result<HashSet<String>, Refusal> {
    let projects = state.projects.load().await.map_err(registry_unavailable)?;
    Ok(projects
        .of_member(&caller.email)
        .map(|(project, _)| project.project_id.clone())
        .collect())
}

async fn app_read_token(
    caller: &Caller,
    app_id: &str,
    state: &ConsoleState,
) -> Result<String, Refusal> {
    app_token(
        caller,
        app_id,
        state,
        TokenScope {
            publish: None,
            subscribe: Some(String::new()),
            ttl_seconds: READ_TOKEN_TTL_SECONDS,
        },
    )
    .await
}

async fn app_token(
    caller: &Caller,
    app_id: &str,
    state: &ConsoleState,
    scope: TokenScope,
) -> Result<String, Refusal> {
    let project_ids = caller_projects(caller, state).await?;
    let issued = apps::issue_token(&state.store, &project_ids, app_id, scope, unix_now())
        .await
        .map_err(registry_unavailable)?
        .ok_or(NO_APP)?;
    Ok(issued.token)
}

async fn authenticate(headers: &HeaderMap, state: &ConsoleState) -> Result<Caller, Refusal> {
    state
        .identity
        .caller(headers, unix_now())
        .await
        .map_err(|error| {
            tracing::info!(error = format!("{error:#}"), "request not authenticated");
            Refusal(StatusCode::UNAUTHORIZED, "unauthenticated")
        })
}

fn is_same_origin_request(headers: &HeaderMap) -> bool {
    headers.contains_key(CSRF_HEADER)
        && headers
            .get(ORIGIN)
            .is_none_or(|origin| origin_matches_host(headers, origin))
}

/// The browser SDK's `openRecording` cannot send `CSRF_HEADER`; browsers set
/// `Sec-Fetch-Site` themselves and pages cannot change it.
fn is_same_origin_fetch(headers: &HeaderMap) -> bool {
    headers
        .get(SEC_FETCH_SITE)
        .is_some_and(|site| site == "same-origin")
        && headers
            .get(ORIGIN)
            .is_some_and(|origin| origin_matches_host(headers, origin))
}

fn origin_matches_host(headers: &HeaderMap, origin: &HeaderValue) -> bool {
    let host = headers.get(HOST).and_then(|host| host.to_str().ok());
    let origin = origin
        .to_str()
        .ok()
        .and_then(|origin| Url::parse(origin).ok());
    match (origin, host) {
        (Some(origin), Some(host)) => authority(&origin).is_some_and(|authority| authority == host),
        _ => false,
    }
}

fn authority(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

async fn read_json<T: DeserializeOwned>(body: Incoming) -> Result<T, Refusal> {
    http_server::read_json(body)
        .await
        .ok_or(Refusal(StatusCode::BAD_REQUEST, "invalid_request"))
}

fn respond<T>(
    result: anyhow::Result<Option<T>>,
    done: impl FnOnce(T) -> JsonResponse,
) -> Result<JsonResponse, Refusal> {
    match result.map_err(registry_unavailable)? {
        Some(value) => Ok(done(value)),
        None => Err(NO_APP),
    }
}

fn app_with_secret_json(app: &App) -> Value {
    json!({ "app": app_json(app), "secret": app.secret })
}

fn app_json(app: &App) -> Value {
    json!({
        "appId": app.app_id,
        "name": app.name,
        "createdAt": app.created_at,
        "rotatedAt": app.rotated_at,
    })
}

fn stream_key_json(key: &StreamKey) -> Value {
    json!({
        "keyId": key.key_id,
        "name": key.name,
        "namespace": key.namespace,
        "createdAt": key.created_at,
    })
}

fn invalid_input(invalid: InvalidInput) -> Refusal {
    Refusal(StatusCode::BAD_REQUEST, invalid.0)
}

fn registry_unavailable(error: anyhow::Error) -> Refusal {
    tracing::warn!(error = format!("{error:#}"), "registry access failed");
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };

    use google_cloud::testing::TestIapKey;
    use http_server::{
        bearer_token,
        testing::{RecordedRequest, StubServer},
    };
    use reqwest::Url;

    use super::{test_support::*, *};
    use crate::identity::{IAP_ASSERTION_HEADER, IdentitySettings};

    const AUDIENCE: &str = "/projects/123/locations/region/services/console";

    async fn get_me(console: &TestConsole, assertion: Option<&str>) -> reqwest::Response {
        let mut request = reqwest::Client::new().get(format!("{}/api/me", console.base_url));
        if let Some(assertion) = assertion {
            request = request.header(IAP_ASSERTION_HEADER, assertion);
        }
        request.send().await.unwrap()
    }

    #[tokio::test]
    async fn issue_token_signs_the_requested_scope_with_the_app_secret() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/tokens",
            Some(json!({ "publish": "cam1", "ttlSeconds": 3600 })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.json::<Value>().await.unwrap();
        let token = body["token"].as_str().unwrap();
        assert!(auth_token::verify_signature(token, "s").is_ok());
        let claims = auth_token::decode_unverified_payload(token).unwrap();
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["publish"], "cam1");
        assert!(claims.get("subscribe").is_none());
        assert_eq!(
            claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
            3600
        );
        assert_eq!(body["expiresAt"], claims["exp"]);
    }

    #[tokio::test]
    async fn issue_token_rejects_a_request_with_an_unknown_field() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/tokens",
            Some(json!({ "publish": "", "ttlSeconds": 60, "appId": "relay" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn issue_token_answers_404_for_an_app_of_another_caller() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-2/tokens",
            Some(json!({ "publish": "", "ttlSeconds": 60 })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn rotate_secret_returns_the_new_secret_records_when_and_invalidates_tokens_issued_before()
     {
        // Arrange
        let console = start_console(development(ONE)).await;
        let issued = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/tokens",
            Some(json!({ "publish": "", "ttlSeconds": 60 })),
        )
        .await
        .json::<Value>()
        .await
        .unwrap();

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/secret",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let rotated = response.json::<Value>().await.unwrap();
        let registry = console.registry_file.body();
        let secret = row(&registry, "app-1").unwrap()["secret"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(secret, "s");
        assert_eq!(rotated["secret"], secret.as_str());
        assert!(rotated["app"]["rotatedAt"].as_u64().is_some());
        assert_eq!(
            row(&registry, "app-1").unwrap()["rotatedAt"],
            rotated["app"]["rotatedAt"]
        );
        assert!(auth_token::verify_signature(issued["token"].as_str().unwrap(), &secret).is_err());
    }

    #[tokio::test]
    async fn delete_app_removes_only_the_named_app() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(&console, reqwest::Method::DELETE, "/api/apps/app-1", None).await;

        // Assert
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let registry = console.registry_file.body();
        assert!(row(&registry, "app-1").is_none());
        assert!(row(&registry, "app-2").is_some());
        assert!(row(&registry, "relay").is_some());
    }

    #[tokio::test]
    async fn delete_app_answers_404_for_an_app_of_another_caller() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(&console, reqwest::Method::DELETE, "/api/apps/app-2", None).await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(row(&console.registry_file.body(), "app-2").is_some());
    }

    fn put_stream_keys(console: &TestConsole, app_id: &str, keys: Value) {
        let mut registry = console.registry_file.body();
        let row = registry
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["appId"] == app_id)
            .unwrap();
        row["streamKeys"] = keys;
        console.registry_file.put(&registry);
    }

    fn key_id(index: usize) -> String {
        format!("sk_{index:032x}")
    }

    fn stream_key_row(key_id: &str) -> Value {
        json!({ "keyId": key_id, "secret": "0123456789abcdef", "namespace": "live/obs",
                "name": "studio", "createdAt": 1760900000 })
    }

    #[tokio::test]
    async fn rename_app_stores_the_trimmed_name_and_keeps_the_rest_of_the_app() {
        // Arrange
        let console = start_console(development(ONE)).await;
        put_stream_keys(&console, "app-1", json!([stream_key_row(&key_id(1))]));
        let mut registry = console.registry_file.body();
        registry
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["appId"] == "app-1")
            .unwrap()["rotatedAt"] = json!(1760900100);
        console.registry_file.put(&registry);
        let before = row(&console.registry_file.body(), "app-1").unwrap().clone();

        // Act
        let response = send(
            &console,
            reqwest::Method::PATCH,
            "/api/apps/app-1",
            Some(json!({ "name": "  studio  " })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.json::<Value>().await.unwrap();
        assert_eq!(
            body,
            json!({ "app": { "appId": "app-1", "name": "studio", "createdAt": 1760900000,
                             "rotatedAt": 1760900100 } })
        );
        assert!(body["app"].get("secret").is_none());
        let registry = console.registry_file.body();
        let after = row(&registry, "app-1").unwrap();
        assert_eq!(after["name"], "studio");
        assert_eq!(after["secret"], before["secret"]);
        assert_eq!(after["streamKeys"], before["streamKeys"]);
        assert_eq!(after["createdAt"], before["createdAt"]);
        assert_eq!(after["rotatedAt"], before["rotatedAt"]);
    }

    #[tokio::test]
    async fn rename_app_answers_404_for_an_app_outside_the_callers_projects() {
        // Arrange
        let console = start_console(development(ONE)).await;
        let before = console.registry_file.body();
        let rename = Some(json!({ "name": "renamed" }));

        // Act
        let other = send(
            &console,
            reqwest::Method::PATCH,
            "/api/apps/app-2",
            rename.clone(),
        )
        .await;
        let relay = send(
            &console,
            reqwest::Method::PATCH,
            "/api/apps/relay",
            rename.clone(),
        )
        .await;
        let unknown = send(&console, reqwest::Method::PATCH, "/api/apps/app-9", rename).await;

        // Assert
        for response in [other, relay, unknown] {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        }
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn rename_app_rejects_a_blank_name() {
        // Arrange
        let console = start_console(development(ONE)).await;
        let before = console.registry_file.body();

        // Act
        let response = send(
            &console,
            reqwest::Method::PATCH,
            "/api/apps/app-1",
            Some(json!({ "name": "   " })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "invalid_name"
        );
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn an_app_rename_without_the_console_header_is_forbidden() {
        // Arrange
        let console = start_console(development(ONE)).await;
        let before = console.registry_file.body();

        // Act
        let response = reqwest::Client::new()
            .patch(format!("{}/api/apps/app-1", console.base_url))
            .json(&json!({ "name": "renamed" }))
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn create_stream_key_stores_a_key_for_the_namespace_and_returns_its_secret_once() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/stream-keys",
            Some(json!({ "namespace": "live/obs", "name": " studio " })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = response.json::<Value>().await.unwrap();
        let key = &created["streamKey"];
        let key_id = key["keyId"].as_str().unwrap();
        assert!(key_id.starts_with("sk_"), "{key_id}");
        assert_eq!(key["name"], "studio");
        assert_eq!(key["namespace"], "live/obs");
        assert!(key["createdAt"].as_u64().is_some());
        assert!(key.get("secret").is_none());
        assert_eq!(created["secret"].as_str().unwrap().len(), 32);
        let registry = console.registry_file.body();
        let stored = &row(&registry, "app-1").unwrap()["streamKeys"][0];
        assert_eq!(stored["keyId"], key_id);
        assert_eq!(stored["secret"], created["secret"]);
    }

    #[tokio::test]
    async fn create_stream_key_refuses_a_key_beyond_the_limit_per_app() {
        // Arrange
        let console = start_console(development(ONE)).await;
        let keys: Vec<Value> = (0..apps::MAX_STREAM_KEYS_PER_APP)
            .map(|index| stream_key_row(&key_id(index)))
            .collect();
        put_stream_keys(&console, "app-1", Value::Array(keys));
        let before = console.registry_file.body();

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/stream-keys",
            Some(json!({ "namespace": "live" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "too_many_stream_keys"
        );
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn create_stream_key_rejects_a_request_with_an_unknown_field() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/stream-keys",
            Some(json!({ "namespace": "live", "secret": "chosen-by-caller" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(row(&console.registry_file.body(), "app-1").unwrap()["streamKeys"].is_null());
    }

    #[tokio::test]
    async fn list_stream_keys_returns_the_apps_keys_without_their_secrets() {
        // Arrange
        let console = start_console(development(ONE)).await;
        put_stream_keys(&console, "app-1", json!([stream_key_row(&key_id(1))]));

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/stream-keys",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "streamKeys": [{ "keyId": key_id(1), "name": "studio", "namespace": "live/obs",
                                     "createdAt": 1760900000 }] })
        );
    }

    #[tokio::test]
    async fn delete_stream_key_revokes_only_the_named_key() {
        // Arrange
        let console = start_console(development(ONE)).await;
        put_stream_keys(
            &console,
            "app-1",
            json!([stream_key_row(&key_id(1)), stream_key_row(&key_id(2))]),
        );

        // Act
        let response = send(
            &console,
            reqwest::Method::DELETE,
            &format!("/api/apps/app-1/stream-keys/{}", key_id(1)),
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let registry = console.registry_file.body();
        assert_eq!(
            row(&registry, "app-1").unwrap()["streamKeys"],
            json!([stream_key_row(&key_id(2))])
        );
    }

    #[tokio::test]
    async fn delete_stream_key_answers_404_for_a_key_the_app_does_not_have() {
        // Arrange
        let console = start_console(development(ONE)).await;
        put_stream_keys(&console, "app-2", json!([stream_key_row(&key_id(2))]));

        // Act
        let response = send(
            &console,
            reqwest::Method::DELETE,
            &format!("/api/apps/app-1/stream-keys/{}", key_id(2)),
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "no_stream_key"
        );
        assert!(row(&console.registry_file.body(), "app-2").unwrap()["streamKeys"].is_array());
    }

    #[tokio::test]
    async fn another_employees_app_has_no_stream_keys_to_list_create_or_delete() {
        // Arrange
        let console = start_console(development(ONE)).await;
        put_stream_keys(&console, "app-2", json!([stream_key_row(&key_id(2))]));
        let before = console.registry_file.body();

        // Act
        let listed = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-2/stream-keys",
            None,
        )
        .await;
        let created = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-2/stream-keys",
            Some(json!({ "namespace": "live" })),
        )
        .await;
        let deleted = send(
            &console,
            reqwest::Method::DELETE,
            &format!("/api/apps/app-2/stream-keys/{}", key_id(2)),
            None,
        )
        .await;

        // Assert
        for response in [listed, created, deleted] {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        }
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn a_write_without_the_console_header_is_forbidden() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = reqwest::Client::new()
            .delete(format!("{}/api/apps/app-1", console.base_url))
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(row(&console.registry_file.body(), "app-1").is_some());
    }

    #[tokio::test]
    async fn a_write_from_another_origin_is_forbidden() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = reqwest::Client::new()
            .delete(format!("{}/api/apps/app-1", console.base_url))
            .header(CSRF_HEADER, "1")
            .header("origin", "https://attacker.example")
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_write_from_the_consoles_own_origin_is_accepted() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = reqwest::Client::new()
            .delete(format!("{}/api/apps/app-1", console.base_url))
            .header(CSRF_HEADER, "1")
            .header("origin", &console.base_url)
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    struct StaticDir(PathBuf);

    impl StaticDir {
        fn with_index_and_asset() -> Self {
            let root = std::env::temp_dir().join(format!(
                "console-static-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(root.join("assets")).unwrap();
            std::fs::write(root.join("index.html"), "<!doctype html>").unwrap();
            std::fs::write(root.join("assets/app-1.js"), "export {}").unwrap();
            Self(root)
        }
    }

    impl Drop for StaticDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn the_root_serves_the_index_without_caching() {
        // Arrange
        let static_dir = StaticDir::with_index_and_asset();
        let console =
            start_console_with_static_dir(development(ONE), Some(static_dir.0.clone())).await;

        // Act
        let response = get(&console, "/").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        assert_eq!(response.headers()["cache-control"], "no-cache");
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("media-src 'self' https://storage.googleapis.com blob:")
        );
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("script-src 'self' 'wasm-unsafe-eval'")
        );
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("connect-src 'self' https://relay.example.com wss://relay.example.com;")
        );
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(response.text().await.unwrap(), "<!doctype html>");
    }

    #[test]
    fn content_security_allows_the_configured_relay_origin_and_wasm() {
        // Arrange / Act
        let policy = content_security(Some("https://relay.example.com:8443/moq?x=1"), None);

        // Assert
        assert!(policy.contains("script-src 'self' 'wasm-unsafe-eval'"));
        assert!(policy.contains(
            "connect-src 'self' https://relay.example.com:8443 wss://relay.example.com:8443;"
        ));
        assert!(!policy.contains('*'));
    }

    #[test]
    fn content_security_uses_the_default_port_of_the_relay_origin() {
        // Arrange / Act
        let policy = content_security(Some("https://relay.example.com/moq"), None);

        // Assert
        assert!(
            policy
                .contains("connect-src 'self' https://relay.example.com wss://relay.example.com;")
        );
    }

    #[test]
    fn content_security_without_a_relay_allows_only_same_origin_connections() {
        // Arrange / Act
        let policy = content_security(None, None);

        // Assert
        assert!(policy.contains("connect-src 'self';"));
        assert!(!policy.contains("https://relay.example.com"));
    }

    #[test]
    fn content_security_ignores_an_unparseable_relay_url() {
        // Arrange / Act
        let policy = content_security(Some("not a url"), None);

        // Assert
        assert!(policy.contains("connect-src 'self';"));
        assert!(!policy.contains("not a url"));
    }

    #[test]
    fn content_security_appends_extra_connect_sources() {
        // Arrange / Act
        let policy = content_security(
            Some("https://relay.example.com"),
            Some("https://*.example.com:443 https://other.example.com"),
        );

        // Assert
        assert!(policy.contains(
            "connect-src 'self' https://relay.example.com wss://relay.example.com https://*.example.com:443 https://other.example.com;"
        ));
    }

    #[test]
    fn content_security_allows_extra_connect_sources_without_a_relay() {
        // Arrange / Act
        let policy = content_security(None, Some("https://*.example.com:443"));

        // Assert
        assert!(policy.contains("connect-src 'self' https://*.example.com:443;"));
    }

    #[test]
    fn connect_src_rejects_injection_characters_and_a_bare_wildcard() {
        // Arrange / Act / Assert
        for value in [
            "https://a.example; script-src 'self'",
            "https://a.example,https://b.example",
            "*",
            "https://a.example *",
        ] {
            assert!(validate_connect_src(value).is_err(), "{value}");
        }
        assert!(
            validate_connect_src("https://*.example.com:443 https://other.example.com").is_ok()
        );
    }

    #[test]
    fn connect_src_rejects_sources_that_allow_any_host() {
        // Arrange / Act / Assert
        for value in [
            "*",
            "*:443",
            "https:",
            "wss:",
            "https://*",
            "https://*:443",
            "wss://*/moq",
            "https://",
            "https://*.",
            "https://*foo.example.com",
        ] {
            assert!(validate_connect_src(value).is_err(), "{value}");
        }
        for value in [
            "https://*.example.com:443",
            "https://*.example.com",
            "*.example.com:443",
            "https://relay.example.com:8443",
        ] {
            assert!(validate_connect_src(value).is_ok(), "{value}");
        }
    }

    #[tokio::test]
    async fn assets_are_cached_for_a_year() {
        // Arrange
        let static_dir = StaticDir::with_index_and_asset();
        let console =
            start_console_with_static_dir(development(ONE), Some(static_dir.0.clone())).await;

        // Act
        let response = get(&console, "/assets/app-1.js").await;

        // Assert
        assert_eq!(
            response.headers()["content-type"],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            response.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
    }

    #[tokio::test]
    async fn an_unknown_api_path_is_not_answered_with_a_static_file() {
        // Arrange
        let static_dir = StaticDir::with_index_and_asset();
        let console =
            start_console_with_static_dir(development(ONE), Some(static_dir.0.clone())).await;

        // Act
        let response = get(&console, "/api/unknown").await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "not_found"
        );
    }

    #[tokio::test]
    async fn api_answers_are_never_stored() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = get(&console, "/api/me").await;

        // Assert
        assert_eq!(response.headers()["cache-control"], "no-store");
    }

    #[tokio::test]
    async fn me_returns_the_email_of_a_development_identity() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = get_me(&console, None).await;

        // Assert
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "email": ONE, "relayUrl": RELAY_URL, "ingestHost": INGEST_HOST })
        );
    }

    #[tokio::test]
    async fn me_returns_the_email_of_a_valid_iap_assertion() {
        // Arrange
        let key = TestIapKey::new("key-1");
        let keys =
            StubServer::run(StatusCode::OK, json!({ "keys": [key.jwk()] }).to_string()).await;
        let identity = Identity::new(
            IdentitySettings {
                iap_audience: Some(AUDIENCE.into()),
                development_sub: None,
                development_email: None,
                on_cloud_run: true,
            },
            Url::parse(&format!("{}/keys", keys.url())).unwrap(),
        )
        .unwrap();
        let console = start_console(identity).await;
        let now = unix_now();
        let claims = json!({
            "iss": "https://cloud.google.com/iap",
            "aud": AUDIENCE,
            "sub": "accounts.google.com:1",
            "email": "someone@example.com",
            "iat": now,
            "exp": now + 600,
        });

        // Act
        let response = get_me(&console, Some(&key.sign(&claims))).await;

        // Assert
        assert_eq!(
            response.json::<Value>().await.unwrap()["email"],
            "someone@example.com"
        );
    }

    #[tokio::test]
    async fn me_rejects_a_request_without_an_iap_assertion() {
        // Arrange
        let identity = Identity::new(
            IdentitySettings {
                iap_audience: Some(AUDIENCE.into()),
                development_sub: None,
                development_email: None,
                on_cloud_run: true,
            },
            Url::parse("http://127.0.0.1:9/keys").unwrap(),
        )
        .unwrap();
        let console = start_console(identity).await;

        // Act
        let response = get_me(&console, None).await;

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_apps_usage_is_read_with_a_token_for_the_whole_app() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, r#"{"relays":[]}"#).await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/usage?from=1&to=2&points=30&app_id=app-2",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), r#"{"relays":[]}"#);
        let requests = observability.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].uri, "/api/usage?from=1&to=2&points=30");
        let claims = bearer_claims(&requests[0]);
        assert_eq!(claims["appId"], "app-1");
        assert_eq!(claims["subscribe"], "");
        assert!(claims.get("publish").is_none());
        assert_eq!(
            claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
            READ_TOKEN_TTL_SECONDS
        );
    }

    #[tokio::test]
    async fn another_employees_app_has_no_usage_to_read() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, "{}").await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-2/usage?from=1&to=2",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(observability.requests().is_empty());
    }

    #[tokio::test]
    async fn a_usage_range_the_observability_server_refuses_is_invalid() {
        // Arrange
        let observability =
            StubServer::run(StatusCode::BAD_REQUEST, r#"{"error":"too long"}"#).await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/usage?from=1&to=999999999999",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "invalid_range"
        );
    }

    #[tokio::test]
    async fn usage_without_an_observability_server_is_unavailable() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/usage?from=1&to=2",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    async fn name_p1_demo_project(console: &TestConsole) {
        let response = send(
            console,
            reqwest::Method::PATCH,
            "/api/projects/p-1",
            Some(json!({ "name": apps::DEMO_PROJECT_NAME })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_member_of_the_developer_project_reads_the_demo_usage_with_a_relay_token() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, r#"{"relays":[]}"#).await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;
        name_p1_demo_project(&console).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/demo/usage?from=1&to=2&points=30&app_id=app-2",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), r#"{"relays":[]}"#);
        let requests = observability.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].uri, "/api/demo-usage?from=1&to=2&points=30");
        let claims = signed_claims(&requests[0], "r");
        assert_eq!(claims["appId"], "relay");
        assert!(claims.get("publish").is_none());
        assert!(claims.get("subscribe").is_none());
        assert_eq!(
            claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
            READ_TOKEN_TTL_SECONDS
        );
    }

    #[tokio::test]
    async fn a_caller_in_no_developer_project_has_no_demo_usage_to_read() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, "{}").await;
        let other_project =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;
        let no_project =
            start_console_with(development(THREE), None, Some(observability.url()), None).await;

        // Act
        let from_other_project = send(
            &other_project,
            reqwest::Method::GET,
            "/api/apps/demo/usage?from=1&to=2",
            None,
        )
        .await;
        let from_no_project = send(
            &no_project,
            reqwest::Method::GET,
            "/api/apps/demo/usage?from=1&to=2",
            None,
        )
        .await;

        // Assert
        for response in [from_other_project, from_no_project] {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        }
        assert!(observability.requests().is_empty());
    }

    #[tokio::test]
    async fn demo_usage_without_a_relay_app_is_unavailable() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, "{}").await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;
        name_p1_demo_project(&console).await;
        let mut registry = console.registry_file.body();
        registry
            .as_array_mut()
            .unwrap()
            .retain(|row| row["appId"] != "relay");
        console.registry_file.put(&registry);

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/demo/usage?from=1&to=2",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "observability_unavailable"
        );
        assert!(observability.requests().is_empty());
    }

    #[tokio::test]
    async fn a_demo_usage_range_the_observability_server_refuses_is_invalid() {
        // Arrange
        let observability =
            StubServer::run(StatusCode::BAD_REQUEST, r#"{"error":"too long"}"#).await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;
        name_p1_demo_project(&console).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/demo/usage?from=1&to=999999999999",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "invalid_range"
        );
    }

    #[tokio::test]
    async fn the_console_has_no_demo_usage_route_of_its_own() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, "{}").await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/demo-usage?from=1&to=2",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(observability.requests().is_empty());
    }

    #[tokio::test]
    async fn the_relay_app_has_no_per_app_usage_to_read() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, "{}").await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/relay/usage?from=1&to=2",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(observability.requests().is_empty());
    }

    async fn start_console_with_recorder(recorder: &StubServer) -> TestConsole {
        start_console_with(development(ONE), None, None, Some(recorder.url())).await
    }

    fn bearer_claims(request: &RecordedRequest) -> serde_json::Map<String, Value> {
        signed_claims(request, "s")
    }

    fn signed_claims(request: &RecordedRequest, secret: &str) -> serde_json::Map<String, Value> {
        let token = bearer_token(&request.headers).unwrap();
        auth_token::verify_signature(token, secret).unwrap();
        auth_token::decode_unverified_payload(token).unwrap()
    }

    #[tokio::test]
    async fn an_apps_recordings_are_read_with_a_token_for_the_whole_app() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, r#"{"recordings":[]}"#).await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings",
            None,
        )
        .await;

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
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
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
    async fn a_file_the_recorder_refuses_for_the_app_is_not_found() {
        // Arrange: the recording belongs to another app, outside the token's claim
        let recorder = StubServer::run(StatusCode::FORBIDDEN, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings/1700000000000-000001/file?name=a.mp4",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_file");
    }

    #[tokio::test]
    async fn another_employees_app_has_no_recordings_to_read() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-2/recordings",
            None,
        )
        .await;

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
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings/1700000000000-000001/transcript",
            None,
        )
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
    async fn a_recording_without_a_transcript_is_not_found() {
        // Arrange
        let recorder =
            StubServer::run(StatusCode::NOT_FOUND, r#"{"error":"no such transcript"}"#).await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings/1700000000000-000001/transcript",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "no_transcript"
        );
    }

    #[tokio::test]
    async fn another_employees_app_has_no_transcript_to_read() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-2/recordings/1700000000000-000001/transcript",
            None,
        )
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
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings/1700000000000-000001/frames/1000-app-1_room_a_camera.jpg",
            None,
        )
        .await;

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
    async fn a_recording_without_a_frame_is_not_found() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NOT_FOUND, r#"{"error":"no such frame"}"#).await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings/1700000000000-000001/frames/missing.jpg",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_frame");
    }

    #[tokio::test]
    async fn a_traversal_frame_name_is_rejected_without_calling_the_recorder() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(&recorder).await;
        let paths = [
            "/api/apps/app-1/recordings/1700000000000-000001/frames/",
            "/api/apps/app-1/recordings/1700000000000-000001/frames/a..b.jpg",
            "/api/apps/app-1/recordings/1700000000000-000001/frames/..%2Fsecret.jpg",
            "/api/apps/app-1/recordings/1700000000000-000001/frames/bad!name.jpg",
        ];

        // Act
        let mut answers = Vec::new();
        for path in paths {
            let response = send(&console, reqwest::Method::GET, path, None).await;
            let status = response.status();
            let error = response.json::<Value>().await.unwrap()["error"].clone();
            answers.push((status, error));
        }

        // Assert
        for (status, error) in answers {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(error, "invalid_frame_name");
        }
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recorder_error_during_frame_read_is_unavailable() {
        // Arrange
        let recorder = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings/1700000000000-000001/frames/1000-a.jpg",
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
    async fn another_employees_app_has_no_frame_to_read() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-2/recordings/1700000000000-000001/frames/1000-a.jpg",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn an_apps_recordings_can_be_searched_with_a_token_for_the_whole_app() {
        // Arrange
        let results = r#"{"results":[{"recording_id":"rec-1","room":"app-1/room","recorded_at":1700000000000,"score":0.9,"passages":[{"speaker":"alice","start_ms":1000,"text":"hello","score":0.9}]}]}"#;
        let recorder = StubServer::run(StatusCode::OK, results).await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/search?q=hello%20world",
            None,
        )
        .await;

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
            StubServer::run(StatusCode::BAD_REQUEST, r#"{"error":"q is required"}"#).await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/search?q=",
            None,
        )
        .await;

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
            r#"{"error":"search is not configured"}"#,
        )
        .await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/search?q=hello",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "search_unavailable"
        );
    }

    #[tokio::test]
    async fn a_recorder_error_during_recording_search_is_search_failed() {
        // Arrange
        let recorder = StubServer::run(StatusCode::INTERNAL_SERVER_ERROR, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/search?q=hello",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "search_failed"
        );
    }

    #[tokio::test]
    async fn another_employees_app_has_no_recordings_to_search() {
        // Arrange
        let recorder = StubServer::run(StatusCode::OK, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-2/search?q=hello",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recording_search_warm_up_is_sent_with_a_token_for_the_whole_app() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NO_CONTENT, "").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/search/warm-up",
            None,
        )
        .await;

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
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-1/search/warm-up",
            None,
        )
        .await;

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
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps/app-2/search/warm-up",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(recorder.requests().is_empty());
    }

    #[tokio::test]
    async fn a_recording_search_warm_up_without_the_console_header_is_forbidden() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NO_CONTENT, "").await;
        let console = start_console_with_recorder(&recorder).await;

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
        let response = send(
            &console,
            reqwest::Method::GET,
            "/api/apps/app-1/recordings",
            None,
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    async fn start_console_with_recorder_url(url: &str) -> TestConsole {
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

    /// Answers the room of a recording, and its replay request with `status` and `body`.
    async fn replay_recorder(
        status: StatusCode,
        body: &'static str,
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
                whole_answer(status, body)
            };
            async move { answer }
        });
        (url, requests, server)
    }

    async fn gated_streaming_recorder() -> (
        String,
        Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
        tokio::sync::watch::Sender<bool>,
        HttpServer,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let (gate, gate_rx) = tokio::sync::watch::channel(false);
        let server = HttpServer::run(listener, move |request: Request<Incoming>, _peer| {
            let recorded = Arc::clone(&recorded);
            let mut gate = gate_rx.clone();
            async move {
                recorded.lock().unwrap().push(recorded_request(&request));
                if request.method() == Method::GET {
                    return whole_answer(StatusCode::OK, RECORDED_ROOM);
                }
                let (sender, receiver) = tokio::sync::mpsc::channel(4);
                sender
                    .send(Bytes::from_static(
                        b"{\"namespace_prefix\":\"app-1/room/recordings/id\"}\n",
                    ))
                    .await
                    .unwrap();
                tokio::spawn(async move {
                    if gate.changed().await.is_ok() {
                        let _ = sender.send(Bytes::from_static(b"second\n")).await;
                    }
                });
                let mut response = Response::new(ChannelBody {
                    receiver,
                    closed: None,
                });
                *response.status_mut() = StatusCode::OK;
                response.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/x-ndjson"),
                );
                response
            }
        });
        (url, requests, gate, server)
    }

    async fn drop_detecting_recorder() -> (
        String,
        Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
        Arc<tokio::sync::Notify>,
        HttpServer,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let closed = Arc::new(tokio::sync::Notify::new());
        let closed_in_handler = Arc::clone(&closed);
        let server = HttpServer::run(listener, move |request: Request<Incoming>, _peer| {
            let recorded = Arc::clone(&recorded);
            let closed = Arc::clone(&closed_in_handler);
            async move {
                recorded.lock().unwrap().push(recorded_request(&request));
                if request.method() == Method::GET {
                    return whole_answer(StatusCode::OK, RECORDED_ROOM);
                }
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
                let mut response = Response::new(ChannelBody {
                    receiver,
                    closed: Some(closed),
                });
                *response.status_mut() = StatusCode::OK;
                response.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/x-ndjson"),
                );
                response
            }
        });
        (url, requests, closed, server)
    }

    #[tokio::test]
    async fn a_recording_replay_streams_the_first_line_before_the_recorder_ends() {
        // Arrange
        let (url, requests, gate, _server) = gated_streaming_recorder().await;
        let console = start_console_with_recorder_url(&url).await;

        // Act
        let mut response = send(
            &console,
            reqwest::Method::POST,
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
        let (url, requests, _server) =
            replay_recorder(StatusCode::OK, "{\"namespace_prefix\":\"app-1/room\"}\n").await;
        let console = start_console_with_recorder_url(&url).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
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
    async fn an_unknown_recording_is_not_replayed() {
        // Arrange
        let recorder = StubServer::run(StatusCode::NOT_FOUND, "{}").await;
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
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
        for (status, expected_status, expected_error) in [
            (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND, "no_recording"),
            (
                StatusCode::CONFLICT,
                StatusCode::CONFLICT,
                "recording_not_replayable",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::SERVICE_UNAVAILABLE,
                "replay_busy",
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                StatusCode::SERVICE_UNAVAILABLE,
                "recorder_unavailable",
            ),
        ] {
            let (url, _requests, _server) = replay_recorder(status, "{}").await;
            let console = start_console_with_recorder_url(&url).await;

            // Act
            let response = send(
                &console,
                reqwest::Method::POST,
                "/api/apps/app-1/recordings/1700000000000-000001/publish",
                None,
            )
            .await;

            // Assert
            assert_eq!(response.status(), expected_status, "{status}");
            assert_eq!(
                response.json::<Value>().await.unwrap()["error"],
                expected_error,
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn a_recording_replay_with_an_unreachable_recorder_is_unavailable() {
        // Arrange
        let console = start_console_with_recorder_url("http://127.0.0.1:1").await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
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
        let console = start_console_with_recorder(&recorder).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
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
        let (recorder_url, requests, _server) = replay_recorder(StatusCode::OK, "{}\n").await;
        let console = start_console_with_recorder_url(&recorder_url).await;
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
        // Arrange
        let (url, requests, closed, _server) = drop_detecting_recorder().await;
        let console = start_console_with_recorder_url(&url).await;
        let mut response = send(
            &console,
            reqwest::Method::POST,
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
