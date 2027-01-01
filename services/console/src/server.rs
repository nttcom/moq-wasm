mod app_routes;
mod project_routes;
mod recording_routes;
#[cfg(test)]
mod test_support;

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use app_registry::{App, Apps, DocumentStore, RegistryStore};
use auth_token::unix_now;
use http_body_util::{Either, Full};
use http_server::{HttpServer, JsonResponse, error_response, json_response};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{
        CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, HeaderValue, ORIGIN,
        X_CONTENT_TYPE_OPTIONS,
    },
};
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::{
    apps::{self, TokenScope},
    identity::{Caller, Identity},
    input::InvalidInput,
    projects::Projects,
    recordings::RecorderClient,
    static_files::StaticFiles,
    usage::ObservabilityClient,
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

    async fn load_apps(&self) -> Result<Apps, Refusal> {
        self.store.load().await.map_err(registry_unavailable)
    }

    async fn load_projects(&self) -> Result<Projects, Refusal> {
        self.projects.load().await.map_err(registry_unavailable)
    }
}

pub fn run(listener: TcpListener, state: Arc<ConsoleState>) -> HttpServer {
    HttpServer::run(listener, move |request, _peer| {
        handle(request, state.clone())
    })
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

type ApiResult = Result<JsonResponse, Refusal>;

/// What every API handler takes from the request. Holding the `Caller`, it
/// exists only for an authenticated request.
#[derive(Clone, Copy)]
struct Call<'a> {
    caller: &'a Caller,
    query: Option<&'a str>,
    state: &'a ConsoleState,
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
    let mut response = telemetry_otlp::record_response_status(span, async {
        if head.method != Method::GET
            && !is_same_origin_request(&head.headers)
            && !(replay.is_some() && is_same_origin_fetch(&head.headers))
        {
            json_body(error_response(StatusCode::FORBIDDEN, "forbidden"))
        } else if !head.uri.path().starts_with("/api/") {
            json_body(if head.method == Method::GET {
                static_file(head.uri.path(), &state).await
            } else {
                NOT_FOUND.response()
            })
        } else {
            match authenticate(&head.headers, &state).await {
                Err(refusal) => json_body(refusal.response()),
                Ok(caller) => {
                    let call = Call {
                        caller: &caller,
                        query: head.uri.query(),
                        state: &state,
                    };
                    if let Some((app_id, id)) = replay {
                        recording_routes::recording_publish(call, app_id, id)
                            .await
                            .unwrap_or_else(|refusal| json_body(refusal.response()))
                    } else {
                        json_body(route(head.method.clone(), head.uri.path(), call, body).await)
                    }
                }
            }
        }
    })
    .await;
    let headers = response.headers_mut();
    headers.insert(CONTENT_SECURITY_POLICY, state.content_security.clone());
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers
        .entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

async fn route(method: Method, path: &str, call: Call<'_>, body: Incoming) -> JsonResponse {
    let handled = if let Some((app_id, action)) = resource_route(path, "/api/apps/") {
        match (method, action.as_slice()) {
            (Method::POST, ["tokens"]) => app_routes::issue_token(call, body, app_id).await,
            (Method::POST, ["secret"]) => app_routes::rotate_secret(call, app_id).await,
            (Method::PATCH, []) => app_routes::rename_app(call, body, app_id).await,
            (Method::GET, ["usage"]) => app_routes::app_usage(call, app_id).await,
            (Method::GET, ["recordings"]) => recording_routes::app_recordings(call, app_id).await,
            (Method::GET, ["recordings", id, "file"]) => {
                recording_routes::recording_file(call, app_id, id).await
            }
            (Method::GET, ["recordings", id, "transcript"]) => {
                recording_routes::recording_transcript(call, app_id, id).await
            }
            (Method::GET, ["recordings", id, "frames", name]) => {
                recording_routes::recording_frame(call, app_id, id, name).await
            }
            (Method::GET, ["search"]) => recording_routes::app_search(call, app_id).await,
            (Method::POST, ["search", "warm-up"]) => {
                recording_routes::app_search_warm_up(call, app_id).await
            }
            (Method::GET, ["stream-keys"]) => app_routes::list_stream_keys(call, app_id).await,
            (Method::POST, ["stream-keys"]) => {
                app_routes::create_stream_key(call, body, app_id).await
            }
            (Method::DELETE, ["stream-keys", key_id]) => {
                app_routes::delete_stream_key(call, app_id, key_id).await
            }
            (Method::DELETE, []) => app_routes::delete_app(call, app_id).await,
            _ => Err(NOT_FOUND),
        }
    } else if let Some((project_id, action)) = resource_route(path, "/api/projects/") {
        project_routes::route(method, project_id, &action, call, body).await
    } else {
        match (method, path) {
            (Method::GET, "/api/me") => me(call).await,
            (Method::GET, "/api/projects") => project_routes::list(call).await,
            (Method::POST, "/api/projects") => project_routes::create(call, body).await,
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

async fn me(call: Call<'_>) -> ApiResult {
    Ok(json_response(
        StatusCode::OK,
        &json!({
            "email": call.caller.email.as_str(),
            "relayUrl": call.state.relay_url,
            "ingestHost": call.state.ingest_host,
        }),
    ))
}

const NO_APP: Refusal = Refusal(StatusCode::NOT_FOUND, "no_app");
const NOT_FOUND: Refusal = Refusal(StatusCode::NOT_FOUND, "not_found");

/// The IDs of the projects `caller` is a member of: the apps the per-app routes may reach.
async fn caller_projects(
    caller: &Caller,
    state: &ConsoleState,
) -> Result<HashSet<String>, Refusal> {
    let projects = state.load_projects().await?;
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

fn invalid_input(invalid: InvalidInput) -> Refusal {
    Refusal(StatusCode::BAD_REQUEST, invalid.0)
}

fn registry_unavailable(error: anyhow::Error) -> Refusal {
    tracing::warn!(error = format!("{error:#}"), "registry access failed");
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
}

#[cfg(test)]
mod tests {
    use google_cloud::testing::TestIapKey;
    use http_server::testing::StubServer;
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
        let response = console.get("/").await;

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
        let response = console.get("/assets/app-1.js").await;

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
        let response = console.get("/api/unknown").await;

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
        let response = console.get("/api/me").await;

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

    fn iap_only() -> Identity {
        Identity::new(
            IdentitySettings {
                iap_audience: Some(AUDIENCE.into()),
                development_sub: None,
                development_email: None,
                on_cloud_run: true,
            },
            Url::parse("http://127.0.0.1:9/keys").unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn every_api_path_rejects_a_request_without_credentials_before_routing() {
        // Arrange
        let console = start_console(iap_only()).await;

        // Act: the replay `publish` is dispatched apart from the other routes
        let unknown = console.get("/api/no-such-route").await;
        let replay = console
            .post(
                "/api/apps/app-1/recordings/1700000000000-000001/publish",
                None,
            )
            .await;

        // Assert
        assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn me_rejects_a_request_without_an_iap_assertion() {
        // Arrange
        let console = start_console(iap_only()).await;

        // Act
        let response = get_me(&console, None).await;

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
