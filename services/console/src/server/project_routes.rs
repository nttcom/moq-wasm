use auth_token::unix_now;
use http_server::{JsonResponse, empty_response, json_response, query_params};
use hyper::{HeaderMap, Method, StatusCode, body::Incoming};
use serde_json::{Value, json};

use super::{
    ConsoleState, NOT_FOUND, Refusal, app_json, app_with_secret_json, authenticate, invalid_input,
    read_json, registry_unavailable,
};
use crate::{
    apps::{self, Creation},
    identity::Caller,
    input::{AddMemberRequest, ChangeRoleRequest, NameRequest, member_email},
    migration,
    projects::{self, Denied, Member, Project, Role},
};

const NO_PROJECT: Refusal = Refusal(StatusCode::NOT_FOUND, "no_project");

pub(super) async fn route(
    method: Method,
    project_id: &str,
    action: &[&str],
    query: Option<&str>,
    headers: &HeaderMap,
    body: Incoming,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    match (method, action) {
        (Method::PATCH, []) => rename(headers, body, project_id, state).await,
        (Method::DELETE, []) => delete(headers, project_id, state).await,
        (Method::GET, ["apps"]) => list_apps(headers, project_id, state).await,
        (Method::POST, ["apps"]) => create_app(headers, body, project_id, state).await,
        (Method::GET, ["members"]) => list_members(headers, project_id, state).await,
        (Method::POST, ["members"]) => add_member(headers, body, project_id, state).await,
        (Method::PATCH, ["members"]) => change_role(headers, query, body, project_id, state).await,
        (Method::DELETE, ["members"]) => remove_member(headers, query, project_id, state).await,
        _ => Err(NOT_FOUND),
    }
}

/// Lists the caller's projects, after moving the apps they owned before projects into one.
pub(super) async fn list(
    headers: &HeaderMap,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    migration::move_legacy_apps(&state.store, &state.projects, &caller, unix_now())
        .await
        .map_err(registry_unavailable)?;
    let projects = state.projects.load().await.map_err(registry_unavailable)?;
    let listed: Vec<Value> = projects
        .of_member(&caller.email)
        .map(|(project, role)| project_json(project, role))
        .collect();
    Ok(json_response(
        StatusCode::OK,
        &json!({ "projects": listed }),
    ))
}

pub(super) async fn create(
    headers: &HeaderMap,
    body: Incoming,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: NameRequest = read_json(body).await?;
    let name = request.name().map_err(invalid_input)?;
    let project_id = apps::random_uuid().map_err(registry_unavailable)?;
    let now = unix_now();
    let project = change(state, |projects| {
        projects::create(projects, &caller.email, &project_id, &name, now)
    })
    .await?;
    tracing::info!(project_id, "project created");
    Ok(json_response(
        StatusCode::CREATED,
        &json!({ "project": project_json(&project, Role::Owner) }),
    ))
}

async fn rename(
    headers: &HeaderMap,
    body: Incoming,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: NameRequest = read_json(body).await?;
    let name = request.name().map_err(invalid_input)?;
    let project = change(state, |projects| {
        projects::rename(projects, &caller.email, project_id, &name)
    })
    .await?;
    tracing::info!(project_id, "project renamed");
    Ok(json_response(
        StatusCode::OK,
        &json!({ "project": project_json(&project, Role::Owner) }),
    ))
}

/// Refuses a project that still has apps. An app another member creates between the registry read
/// here and the projects write is left in no project.
async fn delete(
    headers: &HeaderMap,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let apps = state.store.load().await.map_err(registry_unavailable)?;
    let has_apps = apps.iter().any(|app| apps::in_project(app, project_id));
    change(state, |projects| {
        projects::delete(projects, &caller.email, project_id, has_apps)
    })
    .await?;
    tracing::info!(project_id, "project deleted");
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn list_apps(
    headers: &HeaderMap,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let shows_demo = {
        let projects = state.projects.load().await.map_err(registry_unavailable)?;
        let project = projects.get(project_id).ok_or(NO_PROJECT)?;
        project.role_of(&caller.email).ok_or(NO_PROJECT)?;
        project.name == apps::DEMO_PROJECT_NAME
    };
    let mut apps: Vec<Value> = state
        .store
        .load()
        .await
        .map_err(registry_unavailable)?
        .iter()
        .filter(|app| apps::in_project(app, project_id))
        .map(app_json)
        .collect();
    if shows_demo {
        apps.push(json!({
            "appId": apps::DEMO_APP_ID,
            "name": apps::DEMO_APP_NAME,
            "createdAt": null,
            "rotatedAt": null,
            "demo": true,
        }));
    }
    Ok(json_response(StatusCode::OK, &json!({ "apps": apps })))
}

async fn create_app(
    headers: &HeaderMap,
    body: Incoming,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: NameRequest = read_json(body).await?;
    let name = request.name().map_err(invalid_input)?;
    role_in(&caller, project_id, state).await?;
    match apps::create_app(&state.store, project_id, name, unix_now())
        .await
        .map_err(registry_unavailable)?
    {
        Creation::Created(app) => {
            tracing::info!(app_id = %app.app_id, project_id, "app created");
            Ok(json_response(
                StatusCode::CREATED,
                &app_with_secret_json(&app),
            ))
        }
        Creation::LimitReached => Err(Refusal(StatusCode::BAD_REQUEST, "too_many_apps")),
    }
}

async fn list_members(
    headers: &HeaderMap,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let projects = state.projects.load().await.map_err(registry_unavailable)?;
    let project = projects.get(project_id).ok_or(NO_PROJECT)?;
    let role = project.role_of(&caller.email).ok_or(NO_PROJECT)?;
    let members: Vec<Value> = project.members.iter().map(member_json).collect();
    Ok(json_response(
        StatusCode::OK,
        &json!({ "members": members, "role": role }),
    ))
}

async fn add_member(
    headers: &HeaderMap,
    body: Incoming,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let request: AddMemberRequest = read_json(body).await?;
    let email = request.email().map_err(invalid_input)?;
    let now = unix_now();
    let member = change(state, |projects| {
        projects::add_member(
            projects,
            &caller.email,
            project_id,
            &email,
            request.role,
            now,
        )
    })
    .await?;
    tracing::info!(project_id, member_role = ?member.role, "member added");
    Ok(json_response(
        StatusCode::CREATED,
        &json!({ "member": member_json(&member) }),
    ))
}

async fn change_role(
    headers: &HeaderMap,
    query: Option<&str>,
    body: Incoming,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let email = queried_email(query)?;
    let request: ChangeRoleRequest = read_json(body).await?;
    let member = change(state, |projects| {
        projects::change_role(projects, &caller.email, project_id, &email, request.role)
    })
    .await?;
    tracing::info!(project_id, member_role = ?member.role, "member role changed");
    Ok(json_response(
        StatusCode::OK,
        &json!({ "member": member_json(&member) }),
    ))
}

async fn remove_member(
    headers: &HeaderMap,
    query: Option<&str>,
    project_id: &str,
    state: &ConsoleState,
) -> Result<JsonResponse, Refusal> {
    let caller = authenticate(headers, state).await?;
    let email = queried_email(query)?;
    change(state, |projects| {
        projects::remove_member(projects, &caller.email, project_id, &email)
    })
    .await?;
    tracing::info!(project_id, "member removed");
    Ok(empty_response(StatusCode::NO_CONTENT))
}

/// The caller's role in `project_id`; `404 no_project` when they are not a member.
async fn role_in(caller: &Caller, project_id: &str, state: &ConsoleState) -> Result<Role, Refusal> {
    state
        .projects
        .load()
        .await
        .map_err(registry_unavailable)?
        .role_of(project_id, &caller.email)
        .ok_or(NO_PROJECT)
}

async fn change<T>(
    state: &ConsoleState,
    mut change: impl FnMut(&mut Vec<Project>) -> Result<T, Denied>,
) -> Result<T, Refusal> {
    state
        .projects
        .update(|projects| Ok(change(projects)))
        .await
        .map_err(registry_unavailable)?
        .map_err(denied)
}

fn queried_email(query: Option<&str>) -> Result<projects::Email, Refusal> {
    let email = query_params(query).remove("email").unwrap_or_default();
    member_email(&email).map_err(invalid_input)
}

fn denied(denied: Denied) -> Refusal {
    match denied {
        Denied::NoProject => NO_PROJECT,
        Denied::NotOwner => Refusal(StatusCode::FORBIDDEN, "not_owner"),
        Denied::LastOwner => Refusal(StatusCode::CONFLICT, "last_owner"),
        Denied::NoMember => Refusal(StatusCode::NOT_FOUND, "no_member"),
        Denied::AlreadyMember => Refusal(StatusCode::CONFLICT, "already_member"),
        Denied::TooManyMembers => Refusal(StatusCode::BAD_REQUEST, "too_many_members"),
        Denied::TooManyProjects => Refusal(StatusCode::BAD_REQUEST, "too_many_projects"),
        Denied::HasApps => Refusal(StatusCode::CONFLICT, "project_has_apps"),
    }
}

fn project_json(project: &Project, role: Role) -> Value {
    json!({
        "projectId": project.project_id,
        "name": project.name,
        "createdAt": project.created_at,
        "role": role,
    })
}

fn member_json(member: &Member) -> Value {
    json!({ "email": member.email, "role": member.role, "addedAt": member.added_at })
}

#[cfg(test)]
mod tests {
    use reqwest::Method as Verb;
    use serde_json::json;

    use super::*;
    use crate::{apps::MAX_APPS_PER_PROJECT, server::test_support::*};

    fn add_to_project(console: &TestConsole, project_id: &str, email: &str, role: &str) {
        let mut projects = console.projects_file.body();
        let project = projects
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|project| project["projectId"] == project_id)
            .unwrap();
        project["members"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "email": email, "role": role, "addedAt": 1760900000 }));
        console.projects_file.put(&projects);
    }

    fn project<'a>(projects: &'a Value, project_id: &str) -> Option<&'a Value> {
        projects
            .as_array()
            .unwrap()
            .iter()
            .find(|project| project["projectId"] == project_id)
    }

    async fn error_of(response: reqwest::Response) -> (StatusCode, Value) {
        (
            response.status(),
            response.json::<Value>().await.unwrap()["error"].clone(),
        )
    }

    #[tokio::test]
    async fn list_returns_only_the_callers_projects_with_their_role() {
        // Arrange
        let console = start_console(development(TWO)).await;
        add_to_project(&console, "p-1", TWO, "member");

        // Act
        let response = get(&console, "/api/projects").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "projects": [
                { "projectId": "p-1", "name": "camera team", "createdAt": 1760900000,
                  "role": "member" },
                { "projectId": "p-2", "name": "other team", "createdAt": 1760900000,
                  "role": "owner" },
            ] })
        );
    }

    #[tokio::test]
    async fn list_moves_the_callers_apps_from_before_projects_into_a_project_they_own() {
        // Arrange
        let console = start_console(development(THREE)).await;
        let mut registry = console.registry_file.body();
        registry.as_array_mut().unwrap().push(json!(
            { "appId": "legacy", "name": "old", "secret": "l", "isRelay": false,
              "sub": sub_of(THREE), "createdAt": 1760000000 }
        ));
        console.registry_file.put(&registry);

        // Act
        let listed = get(&console, "/api/projects")
            .await
            .json::<Value>()
            .await
            .unwrap();

        // Assert
        let personal = &listed["projects"][0];
        assert_eq!(listed["projects"].as_array().unwrap().len(), 1);
        assert_eq!(personal["name"], THREE);
        assert_eq!(personal["role"], "owner");
        let project_id = personal["projectId"].as_str().unwrap();
        let stored = console.projects_file.body();
        let stored = project(&stored, project_id).unwrap();
        assert_eq!(stored["legacySub"], sub_of(THREE));
        assert_eq!(stored["members"][0]["email"], THREE);
        let registry = console.registry_file.body();
        let moved = row(&registry, "legacy").unwrap();
        assert_eq!(moved["projectId"], project_id);
        assert!(moved.get("sub").is_none());
        assert_eq!(row(&registry, "app-1").unwrap()["projectId"], "p-1");
    }

    #[tokio::test]
    async fn a_move_that_stopped_after_creating_the_project_finishes_into_that_project() {
        // Arrange: the projects write happened, the registry write did not
        let console = start_console(development(THREE)).await;
        let mut projects = console.projects_file.body();
        projects.as_array_mut().unwrap().push(json!(
            { "projectId": "p-3", "name": THREE, "createdAt": 1760900000,
              "members": [{ "email": THREE, "role": "owner", "addedAt": 1760900000 }],
              "legacySub": sub_of(THREE) }
        ));
        console.projects_file.put(&projects);
        let mut registry = console.registry_file.body();
        registry.as_array_mut().unwrap().push(json!(
            { "appId": "legacy", "secret": "l", "isRelay": false, "sub": sub_of(THREE) }
        ));
        console.registry_file.put(&registry);

        // Act
        let listed = get(&console, "/api/projects")
            .await
            .json::<Value>()
            .await
            .unwrap();
        let again = get(&console, "/api/projects")
            .await
            .json::<Value>()
            .await
            .unwrap();

        // Assert
        assert_eq!(listed["projects"].as_array().unwrap().len(), 1);
        assert_eq!(listed["projects"][0]["projectId"], "p-3");
        assert_eq!(again, listed);
        assert_eq!(console.projects_file.body().as_array().unwrap().len(), 3);
        assert_eq!(
            row(&console.registry_file.body(), "legacy").unwrap()["projectId"],
            "p-3"
        );
    }

    #[tokio::test]
    async fn a_move_after_the_caller_was_removed_from_the_earlier_project_creates_a_new_one() {
        // Arrange: the projects write happened, then ONE removed the caller before the registry write
        let console = start_console(development(THREE)).await;
        let mut projects = console.projects_file.body();
        projects.as_array_mut().unwrap().push(json!(
            { "projectId": "p-3", "name": THREE, "createdAt": 1760900000,
              "members": [{ "email": ONE, "role": "owner", "addedAt": 1760900000 }],
              "legacySub": sub_of(THREE) }
        ));
        console.projects_file.put(&projects);
        let mut registry = console.registry_file.body();
        registry.as_array_mut().unwrap().push(json!(
            { "appId": "legacy", "secret": "l", "isRelay": false, "sub": sub_of(THREE) }
        ));
        console.registry_file.put(&registry);

        // Act
        let listed = get(&console, "/api/projects")
            .await
            .json::<Value>()
            .await
            .unwrap();

        // Assert
        let personal = &listed["projects"][0];
        assert_eq!(listed["projects"].as_array().unwrap().len(), 1);
        assert_eq!(personal["role"], "owner");
        let project_id = personal["projectId"].as_str().unwrap();
        assert_ne!(project_id, "p-3");
        let stored = console.projects_file.body();
        assert!(project(&stored, "p-3").unwrap().get("legacySub").is_none());
        assert_eq!(
            project(&stored, project_id).unwrap()["legacySub"],
            sub_of(THREE)
        );
        assert_eq!(
            row(&console.registry_file.body(), "legacy").unwrap()["projectId"],
            project_id
        );
    }

    #[tokio::test]
    async fn list_answers_503_when_the_registry_cannot_be_read() {
        // Arrange
        let console = start_console(development(ONE)).await;
        console.registry_file.write("not a registry");

        // Act
        let response = get(&console, "/api/projects").await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn create_makes_the_caller_the_owner_of_a_new_project() {
        // Arrange
        let console = start_console(development(THREE)).await;

        // Act
        let response = send(
            &console,
            Verb::POST,
            "/api/projects",
            Some(json!({ "name": " lab " })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = response.json::<Value>().await.unwrap()["project"].clone();
        assert_eq!(created["name"], "lab");
        assert_eq!(created["role"], "owner");
        let stored = console.projects_file.body();
        let stored = project(&stored, created["projectId"].as_str().unwrap()).unwrap();
        assert_eq!(
            stored["members"],
            json!([{ "email": THREE, "role": "owner",
                                               "addedAt": created["createdAt"] }])
        );
    }

    #[tokio::test]
    async fn a_member_may_neither_rename_nor_delete_the_project_and_a_stranger_does_not_see_it() {
        // Arrange
        let member = start_console(development(TWO)).await;
        add_to_project(&member, "p-1", TWO, "member");
        let stranger = start_console(development(THREE)).await;
        let rename = Some(json!({ "name": "mine" }));

        // Act
        let renamed = send(&member, Verb::PATCH, "/api/projects/p-1", rename.clone()).await;
        let deleted = send(&member, Verb::DELETE, "/api/projects/p-1", None).await;
        let renamed_by_stranger = send(&stranger, Verb::PATCH, "/api/projects/p-1", rename).await;

        // Assert
        assert_eq!(
            error_of(renamed).await,
            (StatusCode::FORBIDDEN, json!("not_owner"))
        );
        assert_eq!(
            error_of(deleted).await,
            (StatusCode::FORBIDDEN, json!("not_owner"))
        );
        assert_eq!(
            error_of(renamed_by_stranger).await,
            (StatusCode::NOT_FOUND, json!("no_project"))
        );
        assert_eq!(
            project(&member.projects_file.body(), "p-1").unwrap()["name"],
            "camera team"
        );
    }

    #[tokio::test]
    async fn an_owner_renames_the_project() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            Verb::PATCH,
            "/api/projects/p-1",
            Some(json!({ "name": "cams" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap()["project"]["name"],
            "cams"
        );
        assert_eq!(
            project(&console.projects_file.body(), "p-1").unwrap()["name"],
            "cams"
        );
    }

    #[tokio::test]
    async fn delete_refuses_a_project_with_apps_and_removes_an_empty_one() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let with_apps = send(&console, Verb::DELETE, "/api/projects/p-1", None).await;
        send(&console, Verb::DELETE, "/api/apps/app-1", None).await;
        let emptied = send(&console, Verb::DELETE, "/api/projects/p-1", None).await;

        // Assert
        assert_eq!(
            error_of(with_apps).await,
            (StatusCode::CONFLICT, json!("project_has_apps"))
        );
        assert_eq!(emptied.status(), StatusCode::NO_CONTENT);
        assert!(project(&console.projects_file.body(), "p-1").is_none());
    }

    #[tokio::test]
    async fn list_apps_returns_the_projects_apps_without_their_secrets() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = get(&console, "/api/projects/p-1/apps").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "apps": [{ "appId": "app-1", "name": "camera", "createdAt": 1760900000,
                               "rotatedAt": null }] })
        );
    }

    #[tokio::test]
    async fn list_apps_shows_the_demo_app_only_in_the_developer_project() {
        // Arrange
        let developer = start_console(development(ONE)).await;
        let renamed = send(
            &developer,
            Verb::PATCH,
            "/api/projects/p-1",
            Some(json!({ "name": apps::DEMO_PROJECT_NAME })),
        )
        .await;
        assert_eq!(renamed.status(), StatusCode::OK);
        let other = start_console(development(TWO)).await;

        // Act
        let listed = get(&developer, "/api/projects/p-1/apps").await;
        let listed_elsewhere = get(&other, "/api/projects/p-2/apps").await;

        // Assert
        assert_eq!(
            listed.json::<Value>().await.unwrap(),
            json!({ "apps": [
                { "appId": "app-1", "name": "camera", "createdAt": 1760900000, "rotatedAt": null },
                { "appId": "demo", "name": "Demo App", "createdAt": null, "rotatedAt": null,
                  "demo": true },
            ] })
        );
        assert_eq!(
            listed_elsewhere.json::<Value>().await.unwrap(),
            json!({ "apps": [{ "appId": "app-2", "name": "other", "createdAt": 1760900000,
                               "rotatedAt": null }] })
        );
    }

    #[tokio::test]
    async fn a_developer_project_with_only_the_demo_app_can_be_deleted() {
        // Arrange
        let console = start_console(development(ONE)).await;
        send(
            &console,
            Verb::PATCH,
            "/api/projects/p-1",
            Some(json!({ "name": apps::DEMO_PROJECT_NAME })),
        )
        .await;
        send(&console, Verb::DELETE, "/api/apps/app-1", None).await;
        let listed = get(&console, "/api/projects/p-1/apps")
            .await
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(listed["apps"][0]["appId"], "demo");

        // Act
        let deleted = send(&console, Verb::DELETE, "/api/projects/p-1", None).await;

        // Assert
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        assert!(project(&console.projects_file.body(), "p-1").is_none());
    }

    #[tokio::test]
    async fn a_stranger_has_no_apps_to_list_or_create() {
        // Arrange
        let console = start_console(development(THREE)).await;
        let before = console.registry_file.body();

        // Act
        let listed = get(&console, "/api/projects/p-1/apps").await;
        let created = send(
            &console,
            Verb::POST,
            "/api/projects/p-1/apps",
            Some(json!({ "name": "x" })),
        )
        .await;

        // Assert
        assert_eq!(
            error_of(listed).await,
            (StatusCode::NOT_FOUND, json!("no_project"))
        );
        assert_eq!(
            error_of(created).await,
            (StatusCode::NOT_FOUND, json!("no_project"))
        );
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn create_app_registers_an_app_in_the_project_and_returns_its_secret_once() {
        // Arrange
        let console = start_console(development(TWO)).await;
        add_to_project(&console, "p-1", TWO, "member");

        // Act
        let response = send(
            &console,
            Verb::POST,
            "/api/projects/p-1/apps",
            Some(json!({ "name": "  site 2  " })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = response.json::<Value>().await.unwrap();
        let app_id = created["app"]["appId"].as_str().unwrap().to_owned();
        let registry = console.registry_file.body();
        let stored = row(&registry, &app_id).unwrap();
        assert_eq!(stored["projectId"], "p-1");
        assert!(stored.get("sub").is_none());
        assert_eq!(stored["name"], "site 2");
        assert_eq!(stored["isRelay"], false);
        assert_eq!(created["secret"], stored["secret"]);
        assert!(created["app"].get("secret").is_none());
    }

    #[tokio::test]
    async fn create_app_refuses_an_app_beyond_the_limit_per_project() {
        // Arrange
        let console = start_console(development(ONE)).await;
        let mut apps: Vec<Value> = (0..MAX_APPS_PER_PROJECT)
            .map(|index| json!({ "appId": format!("app-{index}"), "secret": "s", "isRelay": false, "projectId": "p-1" }))
            .collect();
        apps.push(
            json!({ "appId": "elsewhere", "secret": "s", "isRelay": false, "projectId": "p-2" }),
        );
        console.registry_file.put(&Value::Array(apps));
        let before = console.registry_file.body();

        // Act
        let full = send(
            &console,
            Verb::POST,
            "/api/projects/p-1/apps",
            Some(json!({ "name": "one more" })),
        )
        .await;

        // Assert
        assert_eq!(
            error_of(full).await,
            (StatusCode::BAD_REQUEST, json!("too_many_apps"))
        );
        assert_eq!(console.registry_file.body(), before);
    }

    #[tokio::test]
    async fn create_app_rejects_an_invalid_name() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            Verb::POST,
            "/api/projects/p-1/apps",
            Some(json!({ "name": "" })),
        )
        .await;

        // Assert
        assert_eq!(
            error_of(response).await,
            (StatusCode::BAD_REQUEST, json!("invalid_name"))
        );
    }

    #[tokio::test]
    async fn an_owner_adds_a_member_by_email() {
        // Arrange
        let console = start_console(development(ONE)).await;

        // Act
        let response = send(
            &console,
            Verb::POST,
            "/api/projects/p-1/members",
            Some(json!({ "email": " Two@Example.com ", "role": "member" })),
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::CREATED);
        let member = response.json::<Value>().await.unwrap()["member"].clone();
        assert_eq!(member["email"], TWO);
        assert_eq!(member["role"], "member");
        let stored = console.projects_file.body();
        assert_eq!(project(&stored, "p-1").unwrap()["members"][1], member);
    }

    #[tokio::test]
    async fn adding_a_member_needs_an_owner_a_valid_email_and_a_new_member() {
        // Arrange
        let owner = start_console(development(ONE)).await;
        let member = start_console(development(TWO)).await;
        add_to_project(&member, "p-1", TWO, "member");
        let add = |email: &str| Some(json!({ "email": email, "role": "member" }));

        // Act
        let malformed = send(
            &owner,
            Verb::POST,
            "/api/projects/p-1/members",
            add("someone"),
        )
        .await;
        let twice = send(&owner, Verb::POST, "/api/projects/p-1/members", add(ONE)).await;
        let by_member = send(&member, Verb::POST, "/api/projects/p-1/members", add(THREE)).await;
        let unknown_role = send(
            &owner,
            Verb::POST,
            "/api/projects/p-1/members",
            Some(json!({ "email": THREE, "role": "admin" })),
        )
        .await;

        // Assert
        assert_eq!(
            error_of(malformed).await,
            (StatusCode::BAD_REQUEST, json!("invalid_email"))
        );
        assert_eq!(
            error_of(twice).await,
            (StatusCode::CONFLICT, json!("already_member"))
        );
        assert_eq!(
            error_of(by_member).await,
            (StatusCode::FORBIDDEN, json!("not_owner"))
        );
        assert_eq!(
            error_of(unknown_role).await,
            (StatusCode::BAD_REQUEST, json!("invalid_request"))
        );
    }

    #[tokio::test]
    async fn list_members_shows_every_member_and_the_callers_role() {
        // Arrange
        let console = start_console(development(TWO)).await;
        add_to_project(&console, "p-1", TWO, "member");

        // Act
        let response = get(&console, "/api/projects/p-1/members").await;

        // Assert
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({ "members": [
                { "email": ONE, "role": "owner", "addedAt": 1760900000 },
                { "email": TWO, "role": "member", "addedAt": 1760900000 },
            ], "role": "member" })
        );
    }

    #[tokio::test]
    async fn change_role_promotes_a_member_and_keeps_the_last_owner() {
        // Arrange
        let console = start_console(development(ONE)).await;
        add_to_project(&console, "p-1", TWO, "member");
        let to = |role: &str| Some(json!({ "role": role }));

        // Act
        let demoted = send(
            &console,
            Verb::PATCH,
            "/api/projects/p-1/members?email=one%40example.com",
            to("member"),
        )
        .await;
        let promoted = send(
            &console,
            Verb::PATCH,
            "/api/projects/p-1/members?email=two%40example.com",
            to("owner"),
        )
        .await;
        let unknown = send(
            &console,
            Verb::PATCH,
            "/api/projects/p-1/members?email=three%40example.com",
            to("owner"),
        )
        .await;

        // Assert
        assert_eq!(
            error_of(demoted).await,
            (StatusCode::CONFLICT, json!("last_owner"))
        );
        assert_eq!(promoted.status(), StatusCode::OK);
        assert_eq!(
            promoted.json::<Value>().await.unwrap()["member"]["role"],
            "owner"
        );
        assert_eq!(
            error_of(unknown).await,
            (StatusCode::NOT_FOUND, json!("no_member"))
        );
    }

    #[tokio::test]
    async fn remove_member_takes_a_member_out_and_keeps_the_last_owner() {
        // Arrange
        let console = start_console(development(ONE)).await;
        add_to_project(&console, "p-1", TWO, "member");

        // Act
        let removed = send(
            &console,
            Verb::DELETE,
            "/api/projects/p-1/members?email=two%40example.com",
            None,
        )
        .await;
        let last_owner = send(
            &console,
            Verb::DELETE,
            "/api/projects/p-1/members?email=one%40example.com",
            None,
        )
        .await;

        // Assert
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            error_of(last_owner).await,
            (StatusCode::CONFLICT, json!("last_owner"))
        );
        let stored = console.projects_file.body();
        assert_eq!(
            project(&stored, "p-1").unwrap()["members"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_member_uses_the_projects_apps_but_cannot_remove_the_owner() {
        // Arrange
        let console = start_console(development(TWO)).await;
        add_to_project(&console, "p-1", TWO, "member");

        // Act
        let token = send(
            &console,
            Verb::POST,
            "/api/apps/app-1/tokens",
            Some(json!({ "publish": "", "ttlSeconds": 60 })),
        )
        .await;
        let removed = send(
            &console,
            Verb::DELETE,
            "/api/projects/p-1/members?email=one%40example.com",
            None,
        )
        .await;

        // Assert
        assert_eq!(token.status(), StatusCode::OK);
        assert_eq!(
            error_of(removed).await,
            (StatusCode::FORBIDDEN, json!("not_owner"))
        );
    }
}
