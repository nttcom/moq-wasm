use app_registry::StreamKey;
use auth_token::unix_now;
use http_server::{JsonResponse, empty_response, json_response, raw_json_response};
use hyper::{StatusCode, body::Incoming};
use serde_json::{Value, json};

use super::{
    ApiResult, Call, ConsoleState, NO_APP, READ_TOKEN_TTL_SECONDS, Refusal, app_json,
    app_read_token, app_with_secret_json, caller_projects, invalid_input, read_json,
    registry_unavailable,
};
use crate::{
    apps::{self, Creation},
    identity::Caller,
    input::{CreateStreamKeyRequest, IssueTokenRequest, NameRequest},
    usage::UsageAnswer,
};

const OBSERVABILITY_UNAVAILABLE: Refusal =
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "observability_unavailable");

pub(super) async fn issue_token(call: Call<'_>, body: Incoming, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let request: IssueTokenRequest = read_json(body).await?;
    let scope = request.scope().map_err(invalid_input)?;
    let project_ids = caller_projects(&caller, call.state).await?;
    respond(
        apps::issue_token(&call.state.store, &project_ids, app_id, scope, unix_now()).await,
        |issued| {
            tracing::info!(app_id, expires_at = issued.expires_at, "token issued");
            json_response(
                StatusCode::OK,
                &json!({ "token": issued.token, "expiresAt": issued.expires_at }),
            )
        },
    )
}

pub(super) async fn rename_app(call: Call<'_>, body: Incoming, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let request: NameRequest = read_json(body).await?;
    let name = request.name().map_err(invalid_input)?;
    let project_ids = caller_projects(&caller, call.state).await?;
    respond(
        apps::rename_app(&call.state.store, &project_ids, app_id, name).await,
        |app| {
            tracing::info!(app_id, "app renamed");
            json_response(StatusCode::OK, &json!({ "app": app_json(&app) }))
        },
    )
}

pub(super) async fn rotate_secret(call: Call<'_>, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let project_ids = caller_projects(&caller, call.state).await?;
    respond(
        apps::rotate_secret(&call.state.store, &project_ids, app_id, unix_now()).await,
        |app| {
            tracing::info!(app_id = %app.app_id, "secret rotated");
            json_response(StatusCode::OK, &app_with_secret_json(&app))
        },
    )
}

pub(super) async fn delete_app(call: Call<'_>, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let project_ids = caller_projects(&caller, call.state).await?;
    respond(
        apps::delete_app(&call.state.store, &project_ids, app_id).await,
        |()| {
            tracing::info!(app_id, "app deleted");
            empty_response(StatusCode::NO_CONTENT)
        },
    )
}

pub(super) async fn list_stream_keys(call: Call<'_>, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let project_ids = caller_projects(&caller, call.state).await?;
    let apps = call.state.load_apps().await?;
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

pub(super) async fn create_stream_key(call: Call<'_>, body: Incoming, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let request: CreateStreamKeyRequest = read_json(body).await?;
    let stream_key = request.stream_key().map_err(invalid_input)?;
    let project_ids = caller_projects(&caller, call.state).await?;
    let created = apps::create_stream_key(
        &call.state.store,
        &project_ids,
        app_id,
        stream_key,
        unix_now(),
    )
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

pub(super) async fn delete_stream_key(call: Call<'_>, app_id: &str, key_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    let project_ids = caller_projects(&caller, call.state).await?;
    let removed = apps::delete_stream_key(&call.state.store, &project_ids, app_id, key_id)
        .await
        .map_err(registry_unavailable)?
        .ok_or(NO_APP)?;
    if !removed {
        return Err(Refusal(StatusCode::NOT_FOUND, "no_stream_key"));
    }
    tracing::info!(app_id, stream_key_id = key_id, "stream key deleted");
    Ok(empty_response(StatusCode::NO_CONTENT))
}

pub(super) async fn app_usage(call: Call<'_>, app_id: &str) -> ApiResult {
    let caller = call.authenticate().await?;
    if app_id == apps::DEMO_APP_ID {
        return demo_usage(&caller, call.query, call.state).await;
    }
    let observability = call
        .state
        .observability
        .as_ref()
        .ok_or(OBSERVABILITY_UNAVAILABLE)?;
    let token = app_read_token(&caller, app_id, call.state).await?;
    usage_answer(observability.usage(&token, call.query).await, app_id)
}

async fn demo_usage(caller: &Caller, query: Option<&str>, state: &ConsoleState) -> ApiResult {
    let in_demo_project = {
        let projects = state.load_projects().await?;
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

fn usage_answer(answer: anyhow::Result<UsageAnswer>, app_id: &str) -> ApiResult {
    match answer {
        Ok(UsageAnswer::Usage(body)) => Ok(raw_json_response(StatusCode::OK, body)),
        Ok(UsageAnswer::InvalidRange) => Err(Refusal(StatusCode::BAD_REQUEST, "invalid_range")),
        Err(error) => {
            tracing::warn!(app_id, error = format!("{error:#}"), "usage not read");
            Err(OBSERVABILITY_UNAVAILABLE)
        }
    }
}

fn stream_key_json(key: &StreamKey) -> Value {
    json!({
        "keyId": key.key_id,
        "name": key.name,
        "namespace": key.namespace,
        "createdAt": key.created_at,
    })
}

fn respond<T>(
    result: anyhow::Result<Option<T>>,
    done: impl FnOnce(T) -> JsonResponse,
) -> ApiResult {
    match result.map_err(registry_unavailable)? {
        Some(value) => Ok(done(value)),
        None => Err(NO_APP),
    }
}

#[cfg(test)]
mod tests {
    use http_server::testing::StubServer;

    use super::*;
    use crate::server::test_support::*;

    #[tokio::test]
    async fn issue_token_signs_the_requested_scope_with_the_app_secret() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = console
            .post(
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
        let response = console
            .post(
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
        let response = console
            .post(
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
        let issued = console
            .post(
                "/api/apps/app-1/tokens",
                Some(json!({ "publish": "", "ttlSeconds": 60 })),
            )
            .await
            .json::<Value>()
            .await
            .unwrap();

        // Act
        let response = console.post("/api/apps/app-1/secret", None).await;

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
        let response = console.delete("/api/apps/app-1").await;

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
        let response = console.delete("/api/apps/app-2").await;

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
        let response = console
            .patch("/api/apps/app-1", Some(json!({ "name": "  studio  " })))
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
    async fn fields_a_newer_version_wrote_are_kept_but_never_answered() {
        // Arrange
        const UNKNOWN: &str = "from-a-newer-version";
        let console = start_console(development(ONE)).await;
        let mut key = stream_key_row(&key_id(1));
        key["xKey"] = json!(UNKNOWN);
        put_stream_keys(&console, "app-1", json!([key]));
        let mut registry = console.registry_file.body();
        registry[0]["xApp"] = json!(UNKNOWN);
        console.registry_file.put(&registry);
        let mut projects = console.projects_file.body();
        projects[0]["xProject"] = json!(UNKNOWN);
        projects[0]["members"][0]["xMember"] = json!(UNKNOWN);
        console.projects_file.put(&projects);
        let requests = [
            (reqwest::Method::GET, "/api/projects", None),
            (reqwest::Method::GET, "/api/projects/p-1/apps", None),
            (reqwest::Method::GET, "/api/projects/p-1/members", None),
            (reqwest::Method::GET, "/api/apps/app-1/stream-keys", None),
            (
                reqwest::Method::PATCH,
                "/api/projects/p-1",
                Some(json!({ "name": "renamed" })),
            ),
            (
                reqwest::Method::PATCH,
                "/api/apps/app-1",
                Some(json!({ "name": "renamed" })),
            ),
            (reqwest::Method::POST, "/api/apps/app-1/secret", None),
        ];

        // Act
        let mut bodies = Vec::new();
        for (method, path, body) in requests {
            let response = console.send(method, path, body).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            bodies.push(response.text().await.unwrap());
        }

        // Assert
        for body in bodies {
            assert!(!body.contains(UNKNOWN), "{body}");
        }
        let registry = console.registry_file.body();
        assert_eq!(registry[0]["xApp"], UNKNOWN);
        assert_eq!(registry[0]["streamKeys"][0]["xKey"], UNKNOWN);
        let projects = console.projects_file.body();
        assert_eq!(projects[0]["xProject"], UNKNOWN);
        assert_eq!(projects[0]["members"][0]["xMember"], UNKNOWN);
    }

    #[tokio::test]
    async fn rename_app_answers_404_for_an_app_outside_the_callers_projects() {
        // Arrange
        let console = start_console(development(ONE)).await;
        let before = console.registry_file.body();
        let rename = Some(json!({ "name": "renamed" }));

        // Act
        let other = console.patch("/api/apps/app-2", rename.clone()).await;
        let relay = console.patch("/api/apps/relay", rename.clone()).await;
        let unknown = console.patch("/api/apps/app-9", rename).await;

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
        let response = console
            .patch("/api/apps/app-1", Some(json!({ "name": "   " })))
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
        let response = console
            .post(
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
        let response = console
            .post(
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
        let response = console
            .post(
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
        let response = console.get("/api/apps/app-1/stream-keys").await;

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
        let response = console
            .delete(&format!("/api/apps/app-1/stream-keys/{}", key_id(1)))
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
        let response = console
            .delete(&format!("/api/apps/app-1/stream-keys/{}", key_id(2)))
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
        let listed = console.get("/api/apps/app-2/stream-keys").await;
        let created = console
            .post(
                "/api/apps/app-2/stream-keys",
                Some(json!({ "namespace": "live" })),
            )
            .await;
        let deleted = console
            .delete(&format!("/api/apps/app-2/stream-keys/{}", key_id(2)))
            .await;

        // Assert
        for response in [listed, created, deleted] {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        }
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn an_apps_usage_is_read_with_a_token_for_the_whole_app() {
        // Arrange
        let observability = StubServer::run(StatusCode::OK, r#"{"relays":[]}"#).await;
        let console =
            start_console_with(development(ONE), None, Some(observability.url()), None).await;

        // Act
        let response = console
            .get("/api/apps/app-1/usage?from=1&to=2&points=30&app_id=app-2")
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
        let response = console.get("/api/apps/app-2/usage?from=1&to=2").await;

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
        let response = console
            .get("/api/apps/app-1/usage?from=1&to=999999999999")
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
        let response = console.get("/api/apps/app-1/usage?from=1&to=2").await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    async fn name_p1_demo_project(console: &TestConsole) {
        let response = console
            .patch(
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
        let response = console
            .get("/api/apps/demo/usage?from=1&to=2&points=30&app_id=app-2")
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
        let from_other_project = other_project.get("/api/apps/demo/usage?from=1&to=2").await;
        let from_no_project = no_project.get("/api/apps/demo/usage?from=1&to=2").await;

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
        let response = console.get("/api/apps/demo/usage?from=1&to=2").await;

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
        let response = console
            .get("/api/apps/demo/usage?from=1&to=999999999999")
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
        let response = console.get("/api/demo-usage?from=1&to=2").await;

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
        let response = console.get("/api/apps/relay/usage?from=1&to=2").await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], "no_app");
        assert!(observability.requests().is_empty());
    }
}
