use std::{sync::Arc, time::Duration};

use auth_token::{Rejection, unix_now_ms};
use http_server::{
    HttpServer, JsonResponse, bearer_token, empty_response, error_response, healthz_response,
    json_response, query_params, read_json,
};
use hyper::{HeaderMap, Method, Request, StatusCode, body::Incoming};
use serde_json::json;
use tokio::{net::TcpListener, sync::RwLock, time::Instant};
use tracing::Instrument;

use crate::{
    bots::{BotError, Bots, Heartbeat, StartError, StartRequest},
    launch_auth::LaunchAuth,
    store::{BotRecord, BotState},
};

const BOT_BINDING_KEY_HEADER: &str = "x-bot-binding-key";

/// How long a shutdown waits for the requests and launches under way. Cloud Run
/// kills the process 10 s after `SIGTERM` and telemetry still has to flush.
const DRAIN_LIMIT: Duration = Duration::from_secs(8);

fn binding_key(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(BOT_BINDING_KEY_HEADER)?
        .to_str()
        .ok()
        .filter(|key| !key.is_empty())
}

struct ServerState {
    bots: Bots,
    launch_auth: LaunchAuth,
    /// Read by each launch until its start has ended.
    launching: Arc<RwLock<()>>,
}

pub(crate) struct Server {
    http: HttpServer,
    state: Arc<ServerState>,
}

impl Server {
    /// Drains the requests in progress, then waits for the launches whose
    /// callers have gone.
    pub(crate) async fn drain(self) {
        let deadline = Instant::now() + DRAIN_LIMIT;
        self.http.drain().await;
        let launches_ended = self.state.launching.write();
        if tokio::time::timeout_at(deadline, launches_ended)
            .await
            .is_err()
        {
            tracing::warn!("bot launch cut off by the shutdown");
        }
    }
}

pub(crate) fn run(listener: TcpListener, bots: Bots, launch_auth: LaunchAuth) -> Server {
    let state = Arc::new(ServerState {
        bots,
        launch_auth,
        launching: Arc::default(),
    });
    let handled = Arc::clone(&state);
    let http = HttpServer::run(listener, move |request, _| {
        handle(request, Arc::clone(&handled))
    });
    Server { http, state }
}

async fn handle(request: Request<Incoming>, state: Arc<ServerState>) -> JsonResponse {
    let (head, body) = request.into_parts();
    let span = tracing::info_span!(
        "bot_dispatcher.request",
        "http.request.method" = %head.method,
        "url.path" = head.uri.path(),
        "http.response.status_code" = tracing::field::Empty,
    );
    telemetry_otlp::continue_trace_from(&span, &head.headers);
    let path = head.uri.path().to_string();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    telemetry_otlp::record_response_status(span, async {
        match (&head.method, segments.as_slice()) {
            (&Method::GET, ["healthz"]) => healthz_response(),
            (&Method::GET, ["bot-types", bot_type]) => {
                bot_type_choices(&state, &head.headers, bot_type).await
            }
            (&Method::POST, ["bots", bot_type]) => {
                start(&state, &head.headers, bot_type, body).await
            }
            (&Method::GET, ["bots"]) => room(&state, &head.headers, head.uri.query()).await,
            (&Method::GET, ["bots", bot_type]) => {
                latest(&state, &head.headers, bot_type, head.uri.query()).await
            }
            (&Method::GET, ["bots", bot_type, id]) => {
                show(&state, &head.headers, bot_type, id).await
            }
            (&Method::DELETE, ["bots", bot_type, id]) => {
                stop(&state, &head.headers, bot_type, id).await
            }
            (&Method::POST, ["bots", bot_type, id, "token"]) => {
                token(&state, &head.headers, bot_type, id).await
            }
            (&Method::POST, ["bots", bot_type, id, "heartbeat"]) => {
                heartbeat(&state, &head.headers, bot_type, id, body).await
            }
            _ => error_response(StatusCode::NOT_FOUND, "not_found"),
        }
    })
    .await
}

async fn start(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    bot_type: &str,
    body: Incoming,
) -> JsonResponse {
    let Some(request) = read_json::<StartRequest, _>(body).await else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let prefix = request.namespace_prefix.as_str();
    let app_id = match state.launch_auth.authorize(headers, prefix).await {
        Ok(app_id) => app_id,
        Err(rejection) => return refused(rejection, prefix),
    };
    launch(Arc::clone(state), app_id, bot_type.to_owned(), request).await
}

/// Runs on its own task: hyper drops the handler of a caller who left, and a start
/// that stops half-way blocks its room for 5 min.
async fn launch(
    state: Arc<ServerState>,
    app_id: String,
    bot_type: String,
    request: StartRequest,
) -> JsonResponse {
    let task_app_id = app_id.clone();
    let task_bot_type = bot_type.clone();
    let under_way = Arc::clone(&state.launching).read_owned().await;
    let started = async move {
        let _under_way = under_way;
        let prefix = request.namespace_prefix.as_str();
        let result = state
            .bots
            .start(&task_app_id, &task_bot_type, &request, unix_now_ms())
            .await;
        let (status, error) = match result {
            Ok(bot) => {
                tracing::info!(
                    bot_id = %bot.id,
                    bot_type = %bot.bot_type,
                    app_id = %task_app_id,
                    track_namespace_prefix = prefix,
                    "bot launched"
                );
                return json_response(StatusCode::CREATED, &bot);
            }
            Err(StartError::UnknownType) => (StatusCode::NOT_FOUND, "not_found"),
            Err(StartError::InvalidRoom) => (StatusCode::BAD_REQUEST, "invalid_room"),
            Err(StartError::InvalidOptions) => (StatusCode::BAD_REQUEST, "invalid_options"),
            Err(StartError::Conflict) => (StatusCode::CONFLICT, "conflict"),
            Err(StartError::Full) => (StatusCode::SERVICE_UNAVAILABLE, "full"),
            Err(StartError::Internal(error)) => {
                tracing::error!(
                    error = format!("{error:#}"),
                    bot_type = %task_bot_type,
                    app_id = %task_app_id,
                    track_namespace_prefix = prefix,
                    "bot launch failed"
                );
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
            }
        };
        tracing::info!(
            error,
            bot_type = %task_bot_type,
            app_id = %task_app_id,
            track_namespace_prefix = prefix,
            "bot launch refused"
        );
        error_response(status, error)
    };
    match tokio::spawn(started.in_current_span()).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(
                %error,
                bot_type = %bot_type,
                app_id = %app_id,
                "bot launch task failed"
            );
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn bot_type_choices(
    state: &ServerState,
    headers: &HeaderMap,
    bot_type: &str,
) -> JsonResponse {
    if let Err(rejection) = state.launch_auth.authorize_types(headers).await {
        tracing::info!(error = rejection.error, bot_type, "launch token refused");
        return rejection_response(&rejection);
    }
    match state.bots.bot_type(bot_type) {
        Some(kind) => json_response(
            StatusCode::OK,
            &json!({ "choices": kind.choices(), "options": kind.options() }),
        ),
        None => error_response(StatusCode::NOT_FOUND, "not_found"),
    }
}

async fn latest(
    state: &ServerState,
    headers: &HeaderMap,
    bot_type: &str,
    query: Option<&str>,
) -> JsonResponse {
    let (_, prefix) = match authorized_prefix(state, headers, query).await {
        Ok(authorized) => authorized,
        Err(rejection) => return rejection_response(&rejection),
    };
    match state.bots.latest(bot_type, &prefix, unix_now_ms()).await {
        Ok(Some(bot)) => json_response(StatusCode::OK, &bot),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(error) => internal(&error),
    }
}

async fn room(state: &ServerState, headers: &HeaderMap, query: Option<&str>) -> JsonResponse {
    let running = match query_params(query).get("state").map(String::as_str) {
        None => false,
        Some("running") => true,
        Some(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let (app_id, prefix) = match authorized_prefix(state, headers, query).await {
        Ok(authorized) => authorized,
        Err(rejection) => return rejection_response(&rejection),
    };
    let bots = if running {
        state.bots.active(&app_id, &prefix, unix_now_ms()).await
    } else {
        state.bots.room(&prefix, unix_now_ms()).await
    };
    match bots {
        Ok(bots) => json_response(StatusCode::OK, &json!({ "bots": bots })),
        Err(error) => internal(&error),
    }
}

async fn authorized_prefix(
    state: &ServerState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<(String, String), Rejection> {
    let Some(prefix) = query_params(query).remove("namespace_prefix") else {
        return Err(Rejection {
            status: StatusCode::BAD_REQUEST,
            error: "invalid_request",
        });
    };
    let app_id = state
        .launch_auth
        .authorize(headers, &prefix)
        .await
        .inspect_err(|rejection| log_refusal(rejection, &prefix))?;
    Ok((app_id, prefix))
}

async fn show(state: &ServerState, headers: &HeaderMap, bot_type: &str, id: &str) -> JsonResponse {
    match authorized_record(state, headers, bot_type, id).await {
        Ok(record) => match state.bots.view(&record, unix_now_ms()).await {
            Ok(bot) => json_response(StatusCode::OK, &bot),
            Err(error) => internal(&error),
        },
        Err(rejection) => rejection_response(&rejection),
    }
}

async fn stop(state: &ServerState, headers: &HeaderMap, bot_type: &str, id: &str) -> JsonResponse {
    let record = match authorized_record(state, headers, bot_type, id).await {
        Ok(record) => record,
        Err(rejection) => return rejection_response(&rejection),
    };
    match state.bots.stop(&record, unix_now_ms()).await {
        Ok(()) => {
            tracing::info!(
                bot_id = id,
                bot_type = %record.bot_type,
                app_id = %record.app_id,
                track_namespace_prefix = %record.namespace_prefix,
                "bot stop requested"
            );
            empty_response(StatusCode::ACCEPTED)
        }
        Err(error) => internal(&error),
    }
}

/// Checks the launch token before the lookup and answers a bot outside the
/// token's `bots` claim like a missing one (404), so no caller can probe for
/// IDs.
async fn authorized_record(
    state: &ServerState,
    headers: &HeaderMap,
    bot_type: &str,
    id: &str,
) -> Result<BotRecord, Rejection> {
    let launcher = state
        .launch_auth
        .authenticate(headers)
        .await
        .inspect_err(|rejection| {
            tracing::info!(error = rejection.error, bot_id = id, "launch token refused");
        })?;
    match state.bots.record(bot_type, id).await {
        Ok(Some(record)) if launcher.may_manage(&record.namespace_prefix) => Ok(record),
        Ok(_) => Err(Rejection {
            status: StatusCode::NOT_FOUND,
            error: "not_found",
        }),
        Err(error) => {
            tracing::error!(
                error = format!("{error:#}"),
                "bot-dispatcher request failed"
            );
            Err(Rejection {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                error: "internal_error",
            })
        }
    }
}

async fn token(state: &ServerState, headers: &HeaderMap, bot_type: &str, id: &str) -> JsonResponse {
    match state
        .bots
        .token(
            bot_type,
            id,
            bearer_token(headers),
            binding_key(headers),
            unix_now_ms(),
        )
        .await
    {
        Ok(token) => {
            tracing::info!(bot_id = id, "bot token issued");
            json_response(StatusCode::OK, &json!({ "token": token }))
        }
        Err(error) => bot_error(error, id),
    }
}

async fn heartbeat(
    state: &ServerState,
    headers: &HeaderMap,
    bot_type: &str,
    id: &str,
    body: Incoming,
) -> JsonResponse {
    let Some(heartbeat) = read_json::<Heartbeat, _>(body).await else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let reported = heartbeat.state;
    // A bot could report it forever to look like one that has not reported yet.
    if reported == BotState::Starting {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    match state
        .bots
        .heartbeat(
            bot_type,
            id,
            bearer_token(headers),
            binding_key(headers),
            heartbeat,
            unix_now_ms(),
        )
        .await
    {
        Ok(stop) => {
            if reported.has_ended() {
                tracing::info!(bot_id = id, bot_state = ?reported, "bot ended");
            } else {
                tracing::debug!(bot_id = id, bot_state = ?reported, stop, "bot heartbeat");
            }
            json_response(StatusCode::OK, &json!({ "stop": stop }))
        }
        Err(error) => bot_error(error, id),
    }
}

fn bot_error(error: BotError, id: &str) -> JsonResponse {
    let (status, error) = match error {
        BotError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
        BotError::Ended => (StatusCode::GONE, "ended"),
        BotError::Internal(error) => return internal(&error),
    };
    tracing::info!(bot_id = id, error, "bot request refused");
    error_response(status, error)
}

fn refused(rejection: Rejection, prefix: &str) -> JsonResponse {
    log_refusal(&rejection, prefix);
    rejection_response(&rejection)
}

fn rejection_response(rejection: &Rejection) -> JsonResponse {
    error_response(rejection.status, rejection.error)
}

fn log_refusal(rejection: &Rejection, prefix: &str) {
    tracing::info!(
        error = rejection.error,
        track_namespace_prefix = prefix,
        "launch token refused"
    );
}

fn internal(error: &anyhow::Error) -> JsonResponse {
    tracing::error!(
        error = format!("{error:#}"),
        "bot-dispatcher request failed"
    );
    error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

#[cfg(test)]
mod tests {
    use http_server::testing::StubServer;
    use object_store::{
        memory::InMemory,
        throttle::{ThrottleConfig, ThrottledStore},
    };
    use serde_json::Value;

    use super::*;
    use crate::{
        store::BotStore,
        test_support::{give_bot_key, launch_token_answer, test_bots, test_bots_over},
    };

    async fn start_server() -> (String, Server, StubServer) {
        let vts = StubServer::run(StatusCode::OK, launch_token_answer()).await;
        let (base, server) = serve(test_bots().bots, &vts).await;
        (base, server, vts)
    }

    async fn serve(bots: Bots, vts: &StubServer) -> (String, Server) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = run(
            listener,
            bots,
            LaunchAuth::new(format!("{}/verify", vts.url())),
        );
        (base, server)
    }

    /// Serves a started `recorder` bot in `app/room` and returns its ID.
    async fn serve_with_a_bot(vts: &StubServer) -> (String, Server, String) {
        let test = test_bots();
        let launch = StartRequest {
            namespace_prefix: "app/room".to_string(),
            options: None,
            stay_when_empty: false,
        };
        let bot = test
            .bots
            .start("app", "recorder", &launch, unix_now_ms())
            .await
            .unwrap();
        let (base, server) = serve(test.bots, vts).await;
        (base, server, bot.id)
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_waits_for_a_start_whose_caller_left() {
        // Arrange: every write takes a second, so the start outlives its caller
        let slow_writes = ThrottleConfig {
            wait_put_per_call: Duration::from_secs(1),
            ..ThrottleConfig::default()
        };
        let store = BotStore::over(Arc::new(ThrottledStore::new(InMemory::new(), slow_writes)));
        let test = test_bots_over(store, None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = run(listener, test.bots, LaunchAuth::Insecure);
        let state = Arc::clone(&server.state);
        let request = StartRequest {
            namespace_prefix: "app/room".to_string(),
            options: None,
            stay_when_empty: false,
        };
        let mut started = Box::pin(launch(
            Arc::clone(&state),
            "app".to_string(),
            "recorder".to_string(),
            request,
        ));
        // Polled once, as hyper does before dropping the handler of a caller who left
        std::future::poll_fn(|cx| {
            assert!(started.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(started);

        // Act
        server.drain().await;

        // Assert
        let running = state
            .bots
            .active("app", "app/room", unix_now_ms())
            .await
            .unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].state, BotState::Starting);
    }

    #[tokio::test]
    async fn a_caller_without_the_bots_credentials_cannot_tell_whether_it_exists() {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, launch_token_answer()).await;
        let (base, _server, bot_id) = serve_with_a_bot(&vts).await;
        let client = reqwest::Client::new();

        for call in ["token", "heartbeat"] {
            for bearer in [None, Some("wrong-key")] {
                let send = |id: &str| {
                    let mut request = client
                        .post(format!("{base}/bots/recorder/{id}/{call}"))
                        .json(&json!({ "state": "running" }));
                    if let Some(bearer) = bearer {
                        request = request.bearer_auth(bearer);
                    }
                    async move {
                        let response = request.send().await.unwrap();
                        (response.status(), response.text().await.unwrap())
                    }
                };

                // Act
                let existing = send(&bot_id).await;
                let missing = send("missing").await;

                // Assert
                assert_eq!(existing, missing, "{call} with {bearer:?}");
                assert_eq!(
                    existing.0,
                    StatusCode::UNAUTHORIZED,
                    "{call} with {bearer:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_caller_who_may_not_manage_a_bot_cannot_tell_whether_it_exists() {
        // Arrange
        let now = auth_token::unix_now();
        let answer = |bots: &str| {
            json!({ "appId": "app", "isRelay": false,
                    "claims": { "appId": "app", "bots": bots, "iat": now, "exp": now + 60 } })
            .to_string()
        };
        let callers = [
            (
                "no token",
                StatusCode::OK,
                answer(""),
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "invalid token",
                StatusCode::UNAUTHORIZED,
                r#"{"error":"bad"}"#.to_string(),
                Some("jwt"),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "other room",
                StatusCode::OK,
                answer("other"),
                Some("jwt"),
                StatusCode::NOT_FOUND,
            ),
        ];
        let client = reqwest::Client::new();

        for (caller, vts_status, vts_answer, bearer, expected) in callers {
            let vts = StubServer::run(vts_status, vts_answer).await;
            let (base, _server, bot_id) = serve_with_a_bot(&vts).await;
            for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
                let send = |id: &str| {
                    let mut request =
                        client.request(method.clone(), format!("{base}/bots/recorder/{id}"));
                    if let Some(bearer) = bearer {
                        request = request.bearer_auth(bearer);
                    }
                    async move {
                        let response = request.send().await.unwrap();
                        (response.status(), response.text().await.unwrap())
                    }
                };

                // Act
                let existing = send(&bot_id).await;
                let missing = send("missing").await;

                // Assert
                assert_eq!(existing, missing, "{caller}: {method}");
                assert_eq!(existing.0, expected, "{caller}: {method}");
            }
        }
    }

    #[tokio::test]
    async fn an_app_server_starts_finds_and_stops_a_bot_of_a_type() {
        // Arrange
        let (base, _server, _vts) = start_server().await;
        let client = reqwest::Client::new();

        // Act
        let started: Value = client
            .post(format!("{base}/bots/recorder"))
            .bearer_auth("launch-token")
            .json(&json!({ "namespace_prefix": "app/room" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = started["id"].as_str().unwrap();
        let latest: Value = client
            .get(format!("{base}/bots/recorder?namespace_prefix=app%2Froom"))
            .bearer_auth("launch-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let shown: Value = client
            .get(format!("{base}/bots/recorder/{id}"))
            .bearer_auth("launch-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let unknown_type = client
            .post(format!("{base}/bots/chat"))
            .bearer_auth("launch-token")
            .json(&json!({ "namespace_prefix": "app/room" }))
            .send()
            .await
            .unwrap()
            .status();
        let stopped = client
            .delete(format!("{base}/bots/recorder/{id}"))
            .bearer_auth("launch-token")
            .send()
            .await
            .unwrap()
            .status();
        let unauthenticated = client
            .post(format!("{base}/bots/recorder"))
            .json(&json!({ "namespace_prefix": "app/other" }))
            .send()
            .await
            .unwrap()
            .status();
        let launch_token_as_bot = client
            .post(format!("{base}/bots/recorder/{id}/token"))
            .bearer_auth("launch-token")
            .send()
            .await
            .unwrap()
            .status();

        // Assert
        assert_eq!(started["state"], "starting");
        assert_eq!(latest["id"], id);
        assert_eq!(shown["id"], id);
        assert_eq!(unknown_type, StatusCode::NOT_FOUND);
        assert_eq!(stopped, StatusCode::ACCEPTED);
        assert_eq!(unauthenticated, StatusCode::UNAUTHORIZED);
        assert_eq!(launch_token_as_bot, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn cancelling_a_starting_bot_frees_the_room_and_ends_it() {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, launch_token_answer()).await;
        let test = test_bots();
        let store = test.store.clone();
        let _registry = test._registry;
        let (base, _server) = serve(test.bots, &vts).await;
        let client = reqwest::Client::new();
        let started = client
            .post(format!("{base}/bots/recorder"))
            .bearer_auth("launch-token")
            .json(&json!({ "namespace_prefix": "app/room" }))
            .send()
            .await
            .unwrap();
        let started_status = started.status();
        let first: Value = started.json().await.unwrap();
        let first_id = first["id"].as_str().unwrap().to_string();
        give_bot_key(&store, &first_id, "first-key").await;

        // Act
        let deleted = client
            .delete(format!("{base}/bots/recorder/{first_id}"))
            .bearer_auth("launch-token")
            .send()
            .await
            .unwrap()
            .status();
        let second = client
            .post(format!("{base}/bots/recorder"))
            .bearer_auth("launch-token")
            .json(&json!({ "namespace_prefix": "app/room" }))
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::CREATED);
        let second: Value = second.json().await.unwrap();
        let second_id = second["id"].as_str().unwrap();
        let shown: Value = client
            .get(format!("{base}/bots/recorder/{first_id}"))
            .bearer_auth("launch-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let first_token = client
            .post(format!("{base}/bots/recorder/{first_id}/token"))
            .bearer_auth("first-key")
            .send()
            .await
            .unwrap()
            .status();
        let first_heartbeat = client
            .post(format!("{base}/bots/recorder/{first_id}/heartbeat"))
            .bearer_auth("first-key")
            .json(&json!({ "state": "finished" }))
            .send()
            .await
            .unwrap()
            .status();
        give_bot_key(&store, second_id, "second-key").await;
        let second_token = client
            .post(format!("{base}/bots/recorder/{second_id}/token"))
            .bearer_auth("second-key")
            .send()
            .await
            .unwrap()
            .status();

        // Assert
        assert_eq!(started_status, StatusCode::CREATED);
        assert_eq!(deleted, StatusCode::ACCEPTED);
        assert_eq!(shown["state"], "finished");
        assert_eq!(first_token, StatusCode::GONE);
        assert_eq!(first_heartbeat, StatusCode::GONE);
        assert_eq!(second_token, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_app_server_lists_the_bots_of_a_room_it_covers() {
        // Arrange
        let (base, _server, _vts) = start_server().await;
        let client = reqwest::Client::new();
        let started: Value = client
            .post(format!("{base}/bots/recorder"))
            .bearer_auth("launch-token")
            .json(&json!({ "namespace_prefix": "app/room" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let get = |path: &str| {
            client
                .get(format!("{base}{path}"))
                .bearer_auth("launch-token")
        };

        // Act
        let listed: Value = get("/bots?namespace_prefix=app%2Froom")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let empty: Value = get("/bots?namespace_prefix=app%2Fquiet")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let without_prefix = get("/bots").send().await.unwrap().status();
        let other_app = get("/bots?namespace_prefix=other%2Froom")
            .send()
            .await
            .unwrap()
            .status();
        let unauthenticated = client
            .get(format!("{base}/bots?namespace_prefix=app%2Froom"))
            .send()
            .await
            .unwrap()
            .status();

        // Assert
        assert_eq!(listed["bots"].as_array().unwrap().len(), 1);
        assert_eq!(listed["bots"][0]["id"], started["id"]);
        assert_eq!(listed["bots"][0]["type"], "recorder");
        assert_eq!(empty, json!({ "bots": [] }));
        assert_eq!(without_prefix, StatusCode::BAD_REQUEST);
        assert_eq!(other_app, StatusCode::FORBIDDEN);
        assert_eq!(unauthenticated, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_app_server_lists_its_running_bots_under_a_prefix() {
        // Arrange
        let (base, _server, _vts) = start_server().await;
        let client = reqwest::Client::new();
        let started: Value = client
            .post(format!("{base}/bots/recorder"))
            .bearer_auth("launch-token")
            .json(&json!({ "namespace_prefix": "app/room" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let get = |path: &str| {
            client
                .get(format!("{base}{path}"))
                .bearer_auth("launch-token")
                .send()
        };

        // Act
        let running: Value = get("/bots?namespace_prefix=app&state=running")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let unknown_state = get("/bots?namespace_prefix=app&state=finished")
            .await
            .unwrap()
            .status();

        // Assert
        assert_eq!(running["bots"].as_array().unwrap().len(), 1);
        assert_eq!(running["bots"][0]["id"], started["id"]);
        assert_eq!(unknown_state, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_binding_key_is_read_from_its_header() {
        // Arrange
        let mut headers = HeaderMap::new();

        // Act / Assert
        assert_eq!(binding_key(&headers), None);
        headers.insert(BOT_BINDING_KEY_HEADER, "key".parse().unwrap());
        assert_eq!(binding_key(&headers), Some("key"));
        headers.insert(BOT_BINDING_KEY_HEADER, "".parse().unwrap());
        assert_eq!(binding_key(&headers), None);
    }

    #[tokio::test]
    async fn an_app_server_reads_the_choices_of_a_bot_type() {
        // Arrange
        let (base, _server, _vts) = start_server().await;
        let client = reqwest::Client::new();
        let get = |path: &str| {
            client
                .get(format!("{base}{path}"))
                .bearer_auth("launch-token")
                .send()
        };

        // Act
        let choices: Value = get("/bot-types/transcriber")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let without_choices: Value = get("/bot-types/recorder")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let unknown = get("/bot-types/chat").await.unwrap().status();
        let unauthenticated = client
            .get(format!("{base}/bot-types/transcriber"))
            .send()
            .await
            .unwrap()
            .status();

        // Assert
        assert_eq!(
            choices,
            json!({ "choices": [
                { "id": "haas-ja", "label": "Haas-ja (GPU)", "options": { "asr": "haas-ja" } },
                { "id": "haas-ja-intended", "label": "Haas-ja intended (GPU)",
                  "options": { "asr": "haas-ja", "style": "intended" } }
            ], "options": {} })
        );
        assert_eq!(
            without_choices,
            json!({
                "choices": [],
                "options": {
                    "layout": ["combined", "per-track"],
                    "composite": [true, false],
                    "format": ["mp4", "moq"]
                }
            })
        );
        assert_eq!(unknown, StatusCode::NOT_FOUND);
        assert_eq!(unauthenticated, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_token_without_a_bots_claim_cannot_read_the_choices_of_a_bot_type() {
        // Arrange
        let now = auth_token::unix_now();
        let vts = StubServer::run(
            StatusCode::OK,
            json!({ "appId": "app", "isRelay": false,
                    "claims": { "appId": "app", "publish": "", "iat": now, "exp": now + 60 } })
            .to_string(),
        )
        .await;
        let (base, _server) = serve(test_bots().bots, &vts).await;

        // Act
        let response = reqwest::Client::new()
            .get(format!("{base}/bot-types/transcriber"))
            .bearer_auth("launch-token")
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();

        // Assert
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, json!({ "error": "forbidden" }));
    }

    #[tokio::test]
    async fn a_launch_with_a_choice_its_type_offers_starts_a_bot() {
        // Arrange
        let (base, _server, _vts) = start_server().await;
        let client = reqwest::Client::new();
        let launch = |options: Option<Value>| {
            let mut body = json!({ "namespace_prefix": "app/room" });
            if let Some(options) = options {
                body["options"] = options;
            }
            client
                .post(format!("{base}/bots/transcriber"))
                .bearer_auth("launch-token")
                .json(&body)
                .send()
        };

        // Act
        let started = launch(Some(json!({ "asr": "haas-ja" }))).await.unwrap();
        let started_status = started.status();
        let wrong_style = launch(Some(json!({ "asr": "haas-ja", "style": "verbatim" })))
            .await
            .unwrap()
            .status();
        let omitted = launch(None).await.unwrap().status();

        // Assert
        assert_eq!(started_status, StatusCode::CREATED);
        assert_eq!(wrong_style, StatusCode::BAD_REQUEST);
        assert_eq!(omitted, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_launch_with_options_its_type_refuses_is_a_bad_request() {
        // Arrange
        let (base, _server, _vts) = start_server().await;
        let client = reqwest::Client::new();
        let launch = |options: Value| {
            client
                .post(format!("{base}/bots/recorder"))
                .bearer_auth("launch-token")
                .json(&json!({ "namespace_prefix": "app/room", "options": options }))
                .send()
        };

        // Act
        let refused = launch(json!({ "format": "webm" })).await.unwrap();
        let refused_status = refused.status();
        let refused_body: Value = refused.json().await.unwrap();
        let null_options = launch(Value::Null).await.unwrap().status();

        // Assert
        assert_eq!(refused_status, StatusCode::BAD_REQUEST);
        assert_eq!(refused_body, json!({ "error": "invalid_options" }));
        assert_eq!(null_options, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn a_launch_whose_stay_when_empty_is_not_a_boolean_is_an_invalid_request() {
        // Arrange
        let (base, _server, _vts) = start_server().await;

        // Act
        let response = reqwest::Client::new()
            .post(format!("{base}/bots/recorder"))
            .bearer_auth("launch-token")
            .json(&json!({ "namespace_prefix": "app/room", "stay_when_empty": "yes" }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();

        // Assert
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "invalid_request" }));
    }

    #[tokio::test]
    async fn a_heartbeat_cannot_report_a_bot_as_starting() {
        // Arrange
        let vts = StubServer::run(StatusCode::OK, launch_token_answer()).await;
        let (base, _server, bot_id) = serve_with_a_bot(&vts).await;

        // Act
        let response = reqwest::Client::new()
            .post(format!("{base}/bots/recorder/{bot_id}/heartbeat"))
            .bearer_auth("key")
            .json(&json!({ "state": "starting" }))
            .send()
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
