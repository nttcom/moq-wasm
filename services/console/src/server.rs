use std::{path::PathBuf, sync::Arc};

use app_registry::{App, RegistryStore, StreamKey};
use auth_token::unix_now;
use google_cloud::IapCaller;
use http_body_util::Full;
use http_server::{
    HttpServer, JsonResponse, empty_response, error_response, json_response, query_params,
    raw_json_response,
};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::Incoming,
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
    identity::Identity,
    input::{CreateAppRequest, CreateStreamKeyRequest, InvalidInput, IssueTokenRequest},
    recordings::RecorderClient,
    static_files::StaticFiles,
    usage::{ObservabilityClient, UsageAnswer},
};

pub(crate) const CSRF_HEADER: &str = "x-console-request";
const READ_TOKEN_TTL_SECONDS: u64 = 60;
const CONTENT_SECURITY: &str = "default-src 'self'; img-src 'self' data:; media-src 'self' https://storage.googleapis.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

pub struct ConsoleState {
    identity: Identity,
    store: RegistryStore,
    static_files: Option<StaticFiles>,
    relay_url: Option<String>,
    ingest_host: Option<String>,
    observability: Option<ObservabilityClient>,
    recorder: Option<RecorderClient>,
}

impl ConsoleState {
    pub fn new(
        identity: Identity,
        store: RegistryStore,
        static_dir: Option<PathBuf>,
        relay_url: Option<String>,
    ) -> Self {
        Self {
            identity,
            store,
            static_files: static_dir.map(StaticFiles::new),
            relay_url,
            ingest_host: None,
            observability: None,
            recorder: None,
        }
    }

    pub fn with_ingest_host(mut self, host: String) -> Self {
        self.ingest_host = Some(host);
        self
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

async fn handle(request: Request<Incoming>, state: Arc<ConsoleState>) -> JsonResponse {
    let (head, body) = request.into_parts();
    let span = tracing::info_span!(
        "console.request",
        "http.request.method" = %head.method,
        "url.path" = head.uri.path(),
        "http.response.status_code" = tracing::field::Empty,
    );
    telemetry_otlp::continue_trace_from(&span, &head.headers);
    let mut response = async {
        if head.method != Method::GET && !is_same_origin_request(&head.headers) {
            error_response(StatusCode::FORBIDDEN, "forbidden")
        } else {
            route(
                head.method.clone(),
                head.uri.path(),
                head.uri.query(),
                &head.headers,
                body,
                &state,
            )
            .await
        }
    }
    .instrument(span.clone())
    .await;
    span.record("http.response.status_code", response.status().as_u16());
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY),
    );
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
    let handled = if let Some((app_id, action)) = app_route(path) {
        let action: Vec<&str> = action.map_or_else(Vec::new, |action| action.split('/').collect());
        match (method, action.as_slice()) {
            (Method::POST, ["tokens"]) => issue_token(headers, body, app_id, state).await,
            (Method::POST, ["secret"]) => rotate_secret(headers, app_id, state).await,
            (Method::GET, ["usage"]) => app_usage(headers, query, app_id, state).await,
            (Method::GET, ["recordings"]) => app_recordings(headers, app_id, state).await,
            (Method::GET, ["recordings", id, "file"]) => {
                recording_file(headers, query, app_id, id, state).await
            }
            (Method::GET, ["stream-keys"]) => list_stream_keys(headers, app_id, state).await,
            (Method::POST, ["stream-keys"]) => {
                create_stream_key(headers, body, app_id, state).await
            }
            (Method::DELETE, ["stream-keys", key_id]) => {
                delete_stream_key(headers, app_id, key_id, state).await
            }
            (Method::DELETE, []) => delete_app(headers, app_id, state).await,
            _ => Err(Refusal(StatusCode::NOT_FOUND, "not_found")),
        }
    } else {
        match (method, path) {
            (Method::GET, "/api/me") => me(headers, state).await,
            (Method::GET, "/api/apps") => list_apps(headers, state).await,
            (Method::POST, "/api/apps") => create_app(headers, body, state).await,
            (Method::GET, path) if !path.starts_with("/api/") => {
                return static_file(path, state).await;
            }
            _ => Err(Refusal(StatusCode::NOT_FOUND, "not_found")),
        }
    };
    handled.unwrap_or_else(Refusal::response)
}

fn app_route(path: &str) -> Option<(&str, Option<&str>)> {
    let rest = path.strip_prefix("/api/apps/")?;
    Some(match rest.split_once('/') {
        Some((app_id, action)) => (app_id, Some(action)),
        None => (rest, None),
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
            "email": caller.email,
            "relayUrl": state.relay_url,
            "ingestHost": state.ingest_host,
        }),
    ))
}

async fn list_apps(headers: &HeaderMap, state: &ConsoleState) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let apps: Vec<Value> = state
        .store
        .load()
        .await
        .map_err(registry_unavailable)?
        .iter()
        .filter(|app| apps::owned_by(app, &caller.sub))
        .map(app_json)
        .collect();
    Ok(json_response(StatusCode::OK, &json!({ "apps": apps })))
}

async fn create_app(
    headers: &HeaderMap,
    body: Incoming,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: CreateAppRequest = read_json(body).await?;
    let name = request.name().map_err(invalid_input)?;
    match apps::create_app(&state.store, &caller.sub, name, unix_now())
        .await
        .map_err(registry_unavailable)?
    {
        Creation::Created(app) => {
            tracing::info!(app_id = %app.app_id, "app created");
            Ok(json_response(
                StatusCode::CREATED,
                &app_with_secret_json(&app),
            ))
        }
        Creation::LimitReached => Err(Refusal(StatusCode::BAD_REQUEST, "too_many_apps")),
    }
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
    respond(
        apps::issue_token(&state.store, &caller.sub, app_id, scope, unix_now()).await,
        |issued| {
            tracing::info!(app_id, expires_at = issued.expires_at, "token issued");
            json_response(
                StatusCode::OK,
                &json!({ "token": issued.token, "expiresAt": issued.expires_at }),
            )
        },
    )
}

async fn rotate_secret(
    headers: &HeaderMap,
    app_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    respond(
        apps::rotate_secret(&state.store, &caller.sub, app_id, unix_now()).await,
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
    respond(
        apps::delete_app(&state.store, &caller.sub, app_id).await,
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
    let apps = state.store.load().await.map_err(registry_unavailable)?;
    let app = apps
        .get(app_id)
        .filter(|app| apps::owned_by(app, &caller.sub))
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
    let created =
        apps::create_stream_key(&state.store, &caller.sub, app_id, stream_key, unix_now())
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
    let removed = apps::delete_stream_key(&state.store, &caller.sub, app_id, key_id)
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
    let observability = state.observability.as_ref().ok_or(Refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "observability_unavailable",
    ))?;
    let token = app_read_token(&caller, app_id, state).await?;
    match observability.usage(&token, query).await {
        Ok(UsageAnswer::Usage(body)) => Ok(raw_json_response(StatusCode::OK, body)),
        Ok(UsageAnswer::InvalidRange) => Err(Refusal(StatusCode::BAD_REQUEST, "invalid_range")),
        Err(error) => {
            tracing::warn!(app_id, error = format!("{error:#}"), "usage not read");
            Err(Refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "observability_unavailable",
            ))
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

const RECORDER_UNAVAILABLE: Refusal =
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "recorder_unavailable");
const NO_APP: Refusal = Refusal(StatusCode::NOT_FOUND, "no_app");

async fn app_read_token(
    caller: &IapCaller,
    app_id: &str,
    state: &ConsoleState,
) -> Result<String, Refusal> {
    let scope = TokenScope {
        publish: None,
        subscribe: Some(String::new()),
        ttl_seconds: READ_TOKEN_TTL_SECONDS,
    };
    let issued = apps::issue_token(&state.store, &caller.sub, app_id, scope, unix_now())
        .await
        .map_err(registry_unavailable)?
        .ok_or(NO_APP)?;
    Ok(issued.token)
}

async fn authenticate(headers: &HeaderMap, state: &ConsoleState) -> Result<IapCaller, Refusal> {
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
    if !headers.contains_key(CSRF_HEADER) {
        return false;
    }
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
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
    use app_registry::testing::TemporaryRegistryFile;
    use google_cloud::testing::TestIapKey;
    use http_server::{
        bearer_token,
        testing::{RecordedRequest, StubServer},
    };
    use reqwest::Url;

    use super::*;
    use crate::identity::{IAP_ASSERTION_HEADER, IdentitySettings};

    const AUDIENCE: &str = "/projects/123/locations/region/services/console";

    const RELAY_URL: &str = "https://relay.example.com";

    const INGEST_HOST: &str = "ingest.example.com";

    struct TestConsole {
        base_url: String,
        registry_file: TemporaryRegistryFile,
        _server: ConsoleServer,
    }

    async fn start_console(identity: Identity) -> TestConsole {
        start_console_with_static_dir(identity, None).await
    }

    async fn start_console_with_static_dir(
        identity: Identity,
        static_dir: Option<PathBuf>,
    ) -> TestConsole {
        start_console_with(identity, static_dir, None, None).await
    }

    async fn start_console_with(
        identity: Identity,
        static_dir: Option<PathBuf>,
        observability_url: Option<&str>,
        recorder_url: Option<&str>,
    ) -> TestConsole {
        let registry_file = TemporaryRegistryFile::new();
        registry_file.put(&json!([
            { "appId": "app-1", "name": "camera", "secret": "s", "isRelay": false,
              "sub": "accounts.google.com:1", "createdAt": 1760900000 },
            { "appId": "app-2", "name": "other", "secret": "t", "isRelay": false,
              "sub": "accounts.google.com:2", "createdAt": 1760900000 },
            { "appId": "relay", "secret": "r", "isRelay": true },
        ]));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let mut state = ConsoleState::new(
            identity,
            registry_file.store(),
            static_dir,
            Some(RELAY_URL.into()),
        )
        .with_ingest_host(INGEST_HOST.into());
        if let Some(url) = observability_url {
            state = state.with_observability(url).unwrap();
        }
        if let Some(url) = recorder_url {
            state = state.with_recorder(url).unwrap();
        }
        let state = Arc::new(state);
        TestConsole {
            base_url,
            registry_file,
            _server: ConsoleServer::run(listener, state),
        }
    }

    fn development(sub: &str) -> Identity {
        Identity::Development { sub: sub.into() }
    }

    async fn get_me(console: &TestConsole, assertion: Option<&str>) -> reqwest::Response {
        let mut request = reqwest::Client::new().get(format!("{}/api/me", console.base_url));
        if let Some(assertion) = assertion {
            request = request.header(IAP_ASSERTION_HEADER, assertion);
        }
        request.send().await.unwrap()
    }

    async fn send(
        console: &TestConsole,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> reqwest::Response {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut request = client
            .request(method, format!("{}{path}", console.base_url))
            .header(CSRF_HEADER, "1");
        if let Some(body) = body {
            request = request.json(&body);
        }
        request.send().await.unwrap()
    }

    fn row<'a>(registry: &'a Value, app_id: &str) -> Option<&'a Value> {
        registry
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["appId"] == app_id)
    }

    #[tokio::test]
    async fn create_app_registers_an_app_owned_by_the_caller_and_returns_its_secret_once() {
        // Arrange
        let console = start_console(development("dev")).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps",
            Some(json!({ "name": "  site 2  " })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = response.json::<Value>().await.unwrap();
        let app_id = created["app"]["appId"].as_str().unwrap().to_owned();
        let registry = console.registry_file.body();
        let stored = row(&registry, &app_id).unwrap();
        assert_eq!(stored["sub"], "dev");
        assert_eq!(stored["name"], "site 2");
        assert_eq!(stored["isRelay"], false);
        assert!(!stored["secret"].as_str().unwrap().is_empty());
        assert_eq!(created["secret"], stored["secret"]);
        assert!(created["app"].get("secret").is_none());
    }

    #[tokio::test]
    async fn create_app_lets_the_caller_own_several_apps() {
        // Arrange
        let console = start_console(development("accounts.google.com:1")).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps",
            Some(json!({ "name": "again" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::CREATED);
        let registry = console.registry_file.body();
        let owned = registry
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["sub"] == "accounts.google.com:1")
            .count();
        assert_eq!(owned, 2);
    }

    #[tokio::test]
    async fn create_app_refuses_an_app_beyond_the_limit_per_owner() {
        // Arrange
        let console = start_console(development("dev")).await;
        let owned: Vec<Value> = (0..apps::MAX_APPS_PER_OWNER)
            .map(|index| json!({ "appId": format!("app-{index}"), "secret": "s", "isRelay": false, "sub": "dev" }))
            .collect();
        console.registry_file.put(&Value::Array(owned));
        let before = console.registry_file.body();

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps",
            Some(json!({ "name": "one more" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "too_many_apps"
        );
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn create_app_rejects_an_invalid_name() {
        // Arrange
        let console = start_console(development("dev")).await;

        // Act
        let response = send(
            &console,
            reqwest::Method::POST,
            "/api/apps",
            Some(json!({ "name": "" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "invalid_name"
        );
    }

    #[tokio::test]
    async fn issue_token_signs_the_requested_scope_with_the_app_secret() {
        // Arrange
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;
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
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;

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
    async fn create_stream_key_stores_a_key_for_the_namespace_and_returns_its_secret_once() {
        // Arrange
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;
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
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;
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
        let console = start_console(development("accounts.google.com:1")).await;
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
        let console = start_console(development("accounts.google.com:1")).await;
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
        let console = start_console(development("accounts.google.com:1")).await;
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
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;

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
        let console = start_console(development("accounts.google.com:1")).await;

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

    async fn get(console: &TestConsole, path: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("{}{path}", console.base_url))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_root_serves_the_index_without_caching() {
        // Arrange
        let static_dir = StaticDir::with_index_and_asset();
        let console =
            start_console_with_static_dir(development("dev"), Some(static_dir.0.clone())).await;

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
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(response.text().await.unwrap(), "<!doctype html>");
    }

    #[tokio::test]
    async fn assets_are_cached_for_a_year() {
        // Arrange
        let static_dir = StaticDir::with_index_and_asset();
        let console =
            start_console_with_static_dir(development("dev"), Some(static_dir.0.clone())).await;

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
            start_console_with_static_dir(development("dev"), Some(static_dir.0.clone())).await;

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
        let console = start_console(development("accounts.google.com:1")).await;

        // Act
        let response = get(&console, "/api/me").await;

        // Assert
        assert_eq!(response.headers()["cache-control"], "no-store");
    }

    #[tokio::test]
    async fn list_apps_returns_only_the_callers_apps_without_their_secrets() {
        // Arrange
        let console = start_console(development("accounts.google.com:1")).await;

        // Act
        let response = get(&console, "/api/apps").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "apps": [{ "appId": "app-1", "name": "camera", "createdAt": 1760900000,
                               "rotatedAt": null }] })
        );
    }

    #[tokio::test]
    async fn list_apps_is_empty_for_a_caller_without_apps() {
        // Arrange
        let console = start_console(development("accounts.google.com:3")).await;

        // Act
        let response = get(&console, "/api/apps").await;

        // Assert
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "apps": [] })
        );
    }

    #[tokio::test]
    async fn me_has_no_email_for_a_development_identity() {
        // Arrange
        let console = start_console(development("accounts.google.com:1")).await;

        // Act
        let response = get_me(&console, None).await;

        // Assert
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "email": null, "relayUrl": RELAY_URL, "ingestHost": INGEST_HOST })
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
    async fn list_apps_answers_503_when_the_registry_cannot_be_read() {
        // Arrange
        let console = start_console(development("accounts.google.com:1")).await;
        console.registry_file.write("not a registry");

        // Act
        let response = get(&console, "/api/apps").await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn an_apps_usage_is_read_with_a_token_for_the_whole_app() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, r#"{"relays":[]}"#).await;
        let console = start_console_with(
            development("accounts.google.com:1"),
            None,
            Some(observability.url()),
            None,
        )
        .await;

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
        let console = start_console_with(
            development("accounts.google.com:1"),
            None,
            Some(observability.url()),
            None,
        )
        .await;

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
        let console = start_console_with(
            development("accounts.google.com:1"),
            None,
            Some(observability.url()),
            None,
        )
        .await;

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
        let console = start_console(development("accounts.google.com:1")).await;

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

    async fn start_console_with_recorder(recorder: &StubServer) -> TestConsole {
        start_console_with(
            development("accounts.google.com:1"),
            None,
            None,
            Some(recorder.url()),
        )
        .await
    }

    fn bearer_claims(request: &RecordedRequest) -> serde_json::Map<String, Value> {
        let token = bearer_token(&request.headers).unwrap();
        auth_token::verify_signature(token, "s").unwrap();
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
    async fn recordings_without_a_recorder_are_unavailable() {
        // Arrange
        let console = start_console(development("accounts.google.com:1")).await;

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
}
