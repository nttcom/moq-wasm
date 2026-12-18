use anyhow::bail;
use app_registry::{App, DocumentStore, RegistryStore};

use crate::{
    apps::random_uuid,
    identity::Caller,
    input::MAX_NAME_CHARS,
    projects::{self, Member, Project, Projects, Role},
};

/// Moves the apps `caller.sub` owned before projects into a project named after their email, with
/// them as its owner, and clears the apps' `sub`. Converges wherever an earlier run stopped: the
/// project records `legacySub`, so a rerun after the projects write finds that project instead of
/// creating another while the caller still owns it, and a rerun after the registry write finds no
/// apps to move.
pub(crate) async fn move_legacy_apps(
    registry: &RegistryStore,
    projects: &DocumentStore<Projects>,
    caller: &Caller,
    now: u64,
) -> anyhow::Result<()> {
    let apps = registry.load().await?;
    if !apps.iter().any(|app| is_legacy_of(app, &caller.sub)) {
        return Ok(());
    }
    let personal = Project {
        project_id: random_uuid()?,
        name: caller.email.as_str().chars().take(MAX_NAME_CHARS).collect(),
        created_at: now,
        members: vec![Member {
            email: caller.email.clone(),
            role: Role::Owner,
            added_at: now,
        }],
        legacy_sub: None,
    };
    let project_id = projects
        .update(|projects| {
            Ok(projects::find_or_create_legacy(
                projects,
                &caller.email,
                &caller.sub,
                &personal,
            ))
        })
        .await?;
    let destination = projects.load().await?;
    if destination.legacy_destination(&caller.email, &caller.sub) != Some(project_id.as_str()) {
        bail!("the caller stopped owning project {project_id} before their apps moved into it");
    }
    let moved = registry
        .update(|apps| {
            let mut moved = 0;
            for app in apps.iter_mut().filter(|app| is_legacy_of(app, &caller.sub)) {
                app.project_id = Some(project_id.clone());
                app.sub = None;
                moved += 1;
            }
            Ok(moved)
        })
        .await?;
    tracing::info!(
        project_id,
        app_count = moved,
        "apps from before projects moved into a project"
    );
    Ok(())
}

fn is_legacy_of(app: &App, sub: &str) -> bool {
    !app.is_relay && app.project_id.is_none() && app.sub.as_deref() == Some(sub)
}
