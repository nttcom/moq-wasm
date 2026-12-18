use super::{Email, Member, Project, Role};

pub(crate) const MAX_PROJECTS_PER_EMAIL: usize = 10;
pub(crate) const MAX_MEMBERS_PER_PROJECT: usize = 50;

/// Why a change to the projects was refused. A refused change leaves the projects as they were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Denied {
    /// The project does not exist or the caller is not a member of it.
    NoProject,
    /// Only an owner may make the change.
    NotOwner,
    /// The change would leave the project without an owner.
    LastOwner,
    NoMember,
    AlreadyMember,
    TooManyMembers,
    /// The email already belongs to `MAX_PROJECTS_PER_EMAIL` projects.
    TooManyProjects,
    /// The project still has apps.
    HasApps,
}

/// Adds a project whose only member is `caller`, as its owner.
pub(crate) fn create(
    projects: &mut Vec<Project>,
    caller: &Email,
    project_id: &str,
    name: &str,
    now: u64,
) -> Result<Project, Denied> {
    if membership_count(projects, caller) >= MAX_PROJECTS_PER_EMAIL {
        return Err(Denied::TooManyProjects);
    }
    let project = Project {
        project_id: project_id.to_owned(),
        name: name.to_owned(),
        created_at: now,
        members: vec![Member {
            email: caller.clone(),
            role: Role::Owner,
            added_at: now,
        }],
        legacy_sub: None,
    };
    projects.push(project.clone());
    Ok(project)
}

pub(crate) fn rename(
    projects: &mut [Project],
    caller: &Email,
    project_id: &str,
    name: &str,
) -> Result<Project, Denied> {
    let project = authorize(projects, caller, project_id, Role::Owner)?;
    project.name = name.to_owned();
    Ok(project.clone())
}

/// `has_apps` is whether the registry holds an app of the project.
pub(crate) fn delete(
    projects: &mut Vec<Project>,
    caller: &Email,
    project_id: &str,
    has_apps: bool,
) -> Result<(), Denied> {
    authorize(projects, caller, project_id, Role::Owner)?;
    if has_apps {
        return Err(Denied::HasApps);
    }
    projects.retain(|project| project.project_id != project_id);
    Ok(())
}

pub(crate) fn add_member(
    projects: &mut [Project],
    caller: &Email,
    project_id: &str,
    email: &Email,
    role: Role,
    now: u64,
) -> Result<Member, Denied> {
    let memberships = membership_count(projects, email);
    let project = authorize(projects, caller, project_id, Role::Owner)?;
    if project.role_of(email).is_some() {
        return Err(Denied::AlreadyMember);
    }
    if project.members.len() >= MAX_MEMBERS_PER_PROJECT {
        return Err(Denied::TooManyMembers);
    }
    if memberships >= MAX_PROJECTS_PER_EMAIL {
        return Err(Denied::TooManyProjects);
    }
    let member = Member {
        email: email.clone(),
        role,
        added_at: now,
    };
    project.members.push(member.clone());
    Ok(member)
}

pub(crate) fn change_role(
    projects: &mut [Project],
    caller: &Email,
    project_id: &str,
    email: &Email,
    role: Role,
) -> Result<Member, Denied> {
    let project = authorize(projects, caller, project_id, Role::Owner)?;
    let index = member_index(project, email)?;
    if role != Role::Owner && is_last_owner(project, index) {
        return Err(Denied::LastOwner);
    }
    project.members[index].role = role;
    Ok(project.members[index].clone())
}

pub(crate) fn remove_member(
    projects: &mut [Project],
    caller: &Email,
    project_id: &str,
    email: &Email,
) -> Result<(), Denied> {
    let project = authorize(projects, caller, project_id, Role::Owner)?;
    let index = member_index(project, email)?;
    if is_last_owner(project, index) {
        return Err(Denied::LastOwner);
    }
    project.members.remove(index);
    Ok(())
}

/// The ID of the project the apps of `sub` move into: the project an earlier move created for that
/// `sub` while `caller` still owns it, or else `personal`, added now with `sub` as its `legacySub`
/// (taken from any earlier project). Ignores `MAX_PROJECTS_PER_EMAIL` so that no app is left behind.
pub(crate) fn find_or_create_legacy(
    projects: &mut Vec<Project>,
    caller: &Email,
    sub: &str,
    personal: &Project,
) -> String {
    if let Some(existing) = legacy_destination(projects, caller, sub) {
        return existing.project_id.clone();
    }
    for project in projects.iter_mut() {
        if project.legacy_sub.as_deref() == Some(sub) {
            project.legacy_sub = None;
        }
    }
    projects.push(Project {
        legacy_sub: Some(sub.to_owned()),
        ..personal.clone()
    });
    personal.project_id.clone()
}

/// The project recording `sub` as its `legacySub`, while `caller` is an owner of it.
pub(crate) fn legacy_destination<'a>(
    projects: &'a [Project],
    caller: &Email,
    sub: &str,
) -> Option<&'a Project> {
    projects.iter().find(|project| {
        project.legacy_sub.as_deref() == Some(sub) && project.role_of(caller) == Some(Role::Owner)
    })
}

fn authorize<'a>(
    projects: &'a mut [Project],
    caller: &Email,
    project_id: &str,
    needed: Role,
) -> Result<&'a mut Project, Denied> {
    let project = projects
        .iter_mut()
        .find(|project| project.project_id == project_id)
        .ok_or(Denied::NoProject)?;
    match (project.role_of(caller), needed) {
        (None, _) => Err(Denied::NoProject),
        (Some(Role::Member), Role::Owner) => Err(Denied::NotOwner),
        (Some(_), _) => Ok(project),
    }
}

fn membership_count(projects: &[Project], email: &Email) -> usize {
    projects
        .iter()
        .filter(|project| project.role_of(email).is_some())
        .count()
}

fn member_index(project: &Project, email: &Email) -> Result<usize, Denied> {
    project
        .members
        .iter()
        .position(|member| &member.email == email)
        .ok_or(Denied::NoMember)
}

fn is_last_owner(project: &Project, index: usize) -> bool {
    project.members[index].role == Role::Owner
        && project
            .members
            .iter()
            .filter(|member| member.role == Role::Owner)
            .count()
            == 1
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::projects::Projects;

    fn email(name: &str) -> Email {
        Email::parse(&format!("{name}@example.com")).unwrap()
    }

    fn project(project_id: &str, members: &[(&str, Role)]) -> Project {
        Project {
            project_id: project_id.into(),
            name: "team".into(),
            created_at: 1,
            members: members
                .iter()
                .map(|(name, role)| Member {
                    email: email(name),
                    role: *role,
                    added_at: 1,
                })
                .collect(),
            legacy_sub: None,
        }
    }

    fn team() -> Vec<Project> {
        vec![project(
            "p",
            &[("owner", Role::Owner), ("member", Role::Member)],
        )]
    }

    #[test]
    fn the_last_owner_can_be_neither_demoted_nor_removed() {
        // Arrange
        let mut projects = team();

        // Act
        let demoted = change_role(
            &mut projects,
            &email("owner"),
            "p",
            &email("owner"),
            Role::Member,
        );
        let removed = remove_member(&mut projects, &email("owner"), "p", &email("owner"));

        // Assert
        assert_eq!(demoted, Err(Denied::LastOwner));
        assert_eq!(removed, Err(Denied::LastOwner));
        assert_eq!(projects, team());
    }

    #[test]
    fn an_owner_may_step_down_once_another_owner_exists() {
        // Arrange
        let mut projects = team();
        change_role(
            &mut projects,
            &email("owner"),
            "p",
            &email("member"),
            Role::Owner,
        )
        .unwrap();

        // Act
        let removed = remove_member(&mut projects, &email("owner"), "p", &email("owner"));

        // Assert
        assert_eq!(removed, Ok(()));
        assert_eq!(projects[0].role_of(&email("member")), Some(Role::Owner));
        assert_eq!(projects[0].role_of(&email("owner")), None);
    }

    #[test]
    fn a_member_may_not_manage_the_project_and_a_stranger_does_not_see_it() {
        // Arrange
        let mut projects = team();
        let stranger = email("stranger");

        // Act
        let by_member = [
            rename(&mut projects, &email("member"), "p", "x").err(),
            add_member(
                &mut projects,
                &email("member"),
                "p",
                &stranger,
                Role::Member,
                2,
            )
            .err(),
            remove_member(&mut projects, &email("member"), "p", &email("owner")).err(),
            delete(&mut projects, &email("member"), "p", false).err(),
        ];
        let by_stranger = [
            rename(&mut projects, &stranger, "p", "x").err(),
            remove_member(&mut projects, &stranger, "p", &email("member")).err(),
        ];

        // Assert
        assert_eq!(by_member, [Some(Denied::NotOwner); 4]);
        assert_eq!(by_stranger, [Some(Denied::NoProject); 2]);
        assert_eq!(projects, team());
    }

    #[test]
    fn adding_a_member_twice_is_refused() {
        // Arrange
        let mut projects = team();

        // Act
        let added = add_member(
            &mut projects,
            &email("owner"),
            "p",
            &email("member"),
            Role::Owner,
            2,
        );

        // Assert
        assert_eq!(added, Err(Denied::AlreadyMember));
    }

    #[test]
    fn a_project_holds_at_most_50_members() {
        // Arrange
        let mut projects = team();
        for index in 2..MAX_MEMBERS_PER_PROJECT {
            let added = email(&format!("m{index}"));
            add_member(&mut projects, &email("owner"), "p", &added, Role::Member, 2).unwrap();
        }

        // Act
        let added = add_member(
            &mut projects,
            &email("owner"),
            "p",
            &email("one-more"),
            Role::Member,
            2,
        );

        // Assert
        assert_eq!(added, Err(Denied::TooManyMembers));
    }

    #[test]
    fn an_email_belongs_to_at_most_10_projects() {
        // Arrange
        let mut projects = team();
        for index in 1..MAX_PROJECTS_PER_EMAIL {
            create(
                &mut projects,
                &email("member"),
                &format!("p{index}"),
                "team",
                2,
            )
            .unwrap();
        }

        // Act
        let created = create(&mut projects, &email("member"), "p-new", "team", 2);
        let added = add_member(
            &mut projects,
            &email("owner"),
            "p",
            &email("member"),
            Role::Member,
            2,
        );
        let joined_elsewhere = {
            create(&mut projects, &email("owner"), "q", "team", 2).unwrap();
            add_member(
                &mut projects,
                &email("owner"),
                "q",
                &email("member"),
                Role::Member,
                2,
            )
        };

        // Assert
        assert_eq!(created, Err(Denied::TooManyProjects));
        assert_eq!(added, Err(Denied::AlreadyMember));
        assert_eq!(joined_elsewhere, Err(Denied::TooManyProjects));
    }

    #[test]
    fn a_project_with_apps_is_not_deleted() {
        // Arrange
        let mut projects = team();

        // Act
        let with_apps = delete(&mut projects, &email("owner"), "p", true);
        let empty = delete(&mut projects, &email("owner"), "p", false);

        // Assert
        assert_eq!(with_apps, Err(Denied::HasApps));
        assert_eq!(empty, Ok(()));
        assert!(projects.is_empty());
    }

    const SUB: &str = "accounts.google.com:1";

    fn personal(project_id: &str) -> Project {
        project(project_id, &[("owner", Role::Owner)])
    }

    #[test]
    fn a_rerun_move_reuses_the_project_created_for_the_same_legacy_sub() {
        // Arrange
        let mut projects = team();
        let first = find_or_create_legacy(&mut projects, &email("owner"), SUB, &personal("first"));

        // Act
        let second =
            find_or_create_legacy(&mut projects, &email("owner"), SUB, &personal("second"));

        // Assert
        assert_eq!(first, "first");
        assert_eq!(second, "first");
        assert_eq!(projects.len(), 2);
    }

    #[test]
    fn a_move_after_the_caller_left_the_earlier_project_creates_a_new_one() {
        // Arrange: an earlier move created "first", then another owner removed the caller
        let mut projects = team();
        find_or_create_legacy(&mut projects, &email("owner"), SUB, &personal("first"));
        projects[1].members = vec![Member {
            email: email("other"),
            role: Role::Owner,
            added_at: 1,
        }];

        // Act
        let destination =
            find_or_create_legacy(&mut projects, &email("owner"), SUB, &personal("second"));

        // Assert: the new project takes over the sub, so the projects stay valid
        assert_eq!(destination, "second");
        assert_eq!(projects[1].legacy_sub, None);
        assert_eq!(projects[2].legacy_sub.as_deref(), Some(SUB));
        assert_eq!(projects[2].role_of(&email("owner")), Some(Role::Owner));
        assert!(Projects::new(projects).is_ok());
    }

    #[derive(Debug, Clone)]
    enum Change {
        Create {
            caller: usize,
        },
        Rename {
            caller: usize,
            project: usize,
        },
        Delete {
            caller: usize,
            project: usize,
            has_apps: bool,
        },
        Add {
            caller: usize,
            project: usize,
            email: usize,
            owner: bool,
        },
        SetRole {
            caller: usize,
            project: usize,
            email: usize,
            owner: bool,
        },
        Remove {
            caller: usize,
            project: usize,
            email: usize,
        },
    }

    const EMAILS: usize = 4;
    const PROJECTS: usize = 3;

    fn change() -> impl Strategy<Value = Change> {
        let caller = 0..EMAILS;
        let project = 0..PROJECTS;
        prop_oneof![
            caller.clone().prop_map(|caller| Change::Create { caller }),
            (caller.clone(), project.clone())
                .prop_map(|(caller, project)| Change::Rename { caller, project }),
            (caller.clone(), project.clone(), any::<bool>()).prop_map(
                |(caller, project, has_apps)| Change::Delete {
                    caller,
                    project,
                    has_apps
                }
            ),
            (caller.clone(), project.clone(), 0..EMAILS, any::<bool>()).prop_map(
                |(caller, project, email, owner)| Change::Add {
                    caller,
                    project,
                    email,
                    owner
                }
            ),
            (caller.clone(), project.clone(), 0..EMAILS, any::<bool>()).prop_map(
                |(caller, project, email, owner)| Change::SetRole {
                    caller,
                    project,
                    email,
                    owner
                }
            ),
            (caller, project, 0..EMAILS).prop_map(|(caller, project, email)| Change::Remove {
                caller,
                project,
                email
            }),
        ]
    }

    fn role(owner: bool) -> Role {
        if owner { Role::Owner } else { Role::Member }
    }

    /// Applies `change`; also returns the caller and project when only an owner may make it.
    fn apply(
        projects: &mut Vec<Project>,
        change: &Change,
    ) -> (Result<(), Denied>, Option<(Email, String)>) {
        let name = |index: usize| email(&format!("e{index}"));
        let id = |index: usize| format!("p{index}");
        match change.clone() {
            Change::Create { caller } => {
                let unused = (0..)
                    .map(id)
                    .find(|candidate| {
                        !projects
                            .iter()
                            .any(|project| &project.project_id == candidate)
                    })
                    .unwrap();
                (
                    create(projects, &name(caller), &unused, "team", 1).map(drop),
                    None,
                )
            }
            Change::Rename { caller, project } => (
                rename(projects, &name(caller), &id(project), "renamed").map(drop),
                Some((name(caller), id(project))),
            ),
            Change::Delete {
                caller,
                project,
                has_apps,
            } => (
                delete(projects, &name(caller), &id(project), has_apps),
                Some((name(caller), id(project))),
            ),
            Change::Add {
                caller,
                project,
                email,
                owner,
            } => (
                add_member(
                    projects,
                    &name(caller),
                    &id(project),
                    &name(email),
                    role(owner),
                    1,
                )
                .map(drop),
                Some((name(caller), id(project))),
            ),
            Change::SetRole {
                caller,
                project,
                email,
                owner,
            } => (
                change_role(
                    projects,
                    &name(caller),
                    &id(project),
                    &name(email),
                    role(owner),
                )
                .map(drop),
                Some((name(caller), id(project))),
            ),
            Change::Remove {
                caller,
                project,
                email,
            } => (
                remove_member(projects, &name(caller), &id(project), &name(email)),
                Some((name(caller), id(project))),
            ),
        }
    }

    proptest! {
        #[test]
        fn every_change_keeps_the_projects_valid_and_only_owners_manage_a_project(
            changes in proptest::collection::vec(change(), 1..40),
        ) {
            let mut projects = Vec::new();
            for change in &changes {
                let before = projects.clone();
                let (outcome, owner_only) = apply(&mut projects, change);
                prop_assert!(Projects::new(projects.clone()).is_ok(), "{change:?} left {projects:?}");
                match outcome {
                    Err(_) => prop_assert_eq!(&projects, &before),
                    Ok(()) => {
                        if let Some((caller, project_id)) = owner_only {
                            let role = before
                                .iter()
                                .find(|project| project.project_id == project_id)
                                .and_then(|project| project.role_of(&caller));
                            prop_assert_eq!(role, Some(Role::Owner), "{:?}", change);
                        }
                    }
                }
            }
        }
    }
}
