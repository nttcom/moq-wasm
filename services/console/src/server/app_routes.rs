use app_registry::StreamKey;
use auth_token::unix_now;
use http_server::{empty_response, json_response, raw_json_response};
use hyper::{StatusCode, body::Incoming};
use serde_json::{Value, json};

use super::{
    ApiResult, Call, ConsoleState, NO_APP, READ_TOKEN_TTL_SECONDS, Refusal, app_json,
    app_read_token, app_with_secret_json, caller_projects, invalid_input, read_json,
    registry_unavailable, respond,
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
