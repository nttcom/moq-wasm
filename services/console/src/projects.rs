mod changes;

use std::collections::HashSet;

use anyhow::{Context, bail};
use app_registry::Document;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(crate) use changes::{
    Denied, add_member, change_role, create, delete, find_or_create_legacy, remove_member, rename,
};

const MAX_EMAIL_CHARS: usize = 254;

/// An employee's email, trimmed and lowercased: one `@` between non-empty parts, no whitespace or
/// control characters, at most 254 characters. Members are matched by it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Email(String);

impl Email {
    pub fn parse(text: &str) -> Option<Self> {
        let email = text.trim().to_lowercase();
        let (local, domain) = email.split_once('@')?;
        let well_formed = !local.is_empty()
            && !domain.is_empty()
            && !domain.contains('@')
            && email.chars().count() <= MAX_EMAIL_CHARS
            && !email
                .chars()
                .any(|character| character.is_whitespace() || character.is_control());
        well_formed.then_some(Self(email))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Email {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text).ok_or("an email is one @ between non-empty parts without spaces")
    }
}

impl From<Email> for String {
    fn from(email: Email) -> Self {
        email.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Renames and deletes the project and manages its members, besides what a member does.
    Owner,
    /// Uses every app in the project: creates and deletes apps, issues tokens, rotates secrets,
    /// manages stream keys, and reads usage and recordings.
    Member,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    pub email: Email,
    pub role: Role,
    pub added_at: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub project_id: String,
    pub name: String,
    pub created_at: u64,
    pub members: Vec<Member>,
    /// IAP `sub` whose apps from before projects moved into this project. Lets the move find this
    /// project again when it stopped between its projects write and its registry write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_sub: Option<String>,
    /// Fields a newer version wrote, kept so that a write by this one does not drop them, as in
    /// `Member`. Never put them in a response.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Project {
    /// A project whose only member is `owner`, as its owner.
    pub fn owned_by(project_id: &str, name: &str, owner: &Email, now: u64) -> Self {
        Self {
            project_id: project_id.to_owned(),
            name: name.to_owned(),
            created_at: now,
            members: vec![Member {
                email: owner.clone(),
                role: Role::Owner,
                added_at: now,
                extra: Map::new(),
            }],
            legacy_sub: None,
            extra: Map::new(),
        }
    }

    /// The role of `email` in the project, or `None` when it is not a member. Every route
    /// authorizes through this.
    pub fn role_of(&self, email: &Email) -> Option<Role> {
        self.members
            .iter()
            .find(|member| &member.email == email)
            .map(|member| member.role)
    }
}

/// The console's projects, kept as one JSON array next to the app registry. Every project has a
/// non-empty unique `projectId` and name, at least one owner, and no email twice; no two projects
/// share a `legacySub`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Projects(Vec<Project>);

impl Projects {
    pub fn new(projects: Vec<Project>) -> anyhow::Result<Self> {
        let mut project_ids = HashSet::new();
        let mut legacy_subs = HashSet::new();
        for (index, project) in projects.iter().enumerate() {
            if project.project_id.is_empty() {
                bail!("projects[{index}].projectId must be a non-empty string");
            }
            if !project_ids.insert(project.project_id.as_str()) {
                bail!(
                    "projects[{index}].projectId {:?} is duplicated",
                    project.project_id
                );
            }
            if project.name.trim().is_empty() {
                bail!("projects[{index}].name must not be blank");
            }
            if !project
                .members
                .iter()
                .any(|member| member.role == Role::Owner)
            {
                bail!("projects[{index}] must have an owner");
            }
            let mut emails = HashSet::new();
            for member in &project.members {
                if !emails.insert(&member.email) {
                    bail!("projects[{index}] lists {} twice", member.email.as_str());
                }
            }
            if let Some(legacy_sub) = &project.legacy_sub
                && (legacy_sub.is_empty() || !legacy_subs.insert(legacy_sub.as_str()))
            {
                bail!("projects[{index}].legacySub must be non-empty and unique");
            }
        }
        Ok(Self(projects))
    }

    /// The project `project_id` and the role of `email` in it, or `None` when the project does not
    /// exist or `email` is not a member.
    pub fn for_member(&self, project_id: &str, email: &Email) -> Option<(&Project, Role)> {
        let project = self
            .0
            .iter()
            .find(|project| project.project_id == project_id)?;
        Some((project, project.role_of(email)?))
    }

    /// The ID of the project the apps `sub` owned before projects move into, while `caller` still
    /// owns it.
    pub fn legacy_destination(&self, caller: &Email, sub: &str) -> Option<&str> {
        changes::legacy_destination(&self.0, caller, sub).map(|project| project.project_id.as_str())
    }

    /// The projects `email` belongs to, with its role in each.
    pub fn of_member<'a>(
        &'a self,
        email: &'a Email,
    ) -> impl Iterator<Item = (&'a Project, Role)> + 'a {
        self.0
            .iter()
            .filter_map(move |project| Some((project, project.role_of(email)?)))
    }
}

impl Document for Projects {
    type Rows = Vec<Project>;

    fn parse(text: &str) -> anyhow::Result<Self> {
        let projects =
            serde_json::from_str(text).context("projects must be a JSON array of projects")?;
        Self::new(projects)
    }

    fn to_json(&self) -> anyhow::Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(&self.0)?)
    }

    fn into_rows(self) -> Vec<Project> {
        self.0
    }

    fn from_rows(rows: Vec<Project>) -> anyhow::Result<Self> {
        Self::new(rows)
    }

    fn when_missing() -> Option<Self> {
        Some(Self(Vec::new()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn project_json(project_id: &str, members: serde_json::Value) -> serde_json::Value {
        json!({ "projectId": project_id, "name": "team", "createdAt": 1, "members": members })
    }

    fn owner_json(email: &str) -> serde_json::Value {
        json!({ "email": email, "role": "owner", "addedAt": 1 })
    }

    #[test]
    fn an_email_is_trimmed_and_lowercased() {
        // Act / Assert
        assert_eq!(
            Email::parse("  Someone@Example.COM ").unwrap().as_str(),
            "someone@example.com"
        );
    }

    #[test]
    fn an_email_is_one_at_sign_between_non_empty_parts_without_spaces() {
        // Arrange
        let malformed = [
            "",
            "someone",
            "@example.com",
            "someone@",
            "a@b@example.com",
            "some one@example.com",
            "someone@exa\nmple.com",
        ];
        let too_long = format!("{}@example.com", "a".repeat(243));

        // Act / Assert
        assert!(Email::parse("a+tag@localhost").is_some());
        assert!(Email::parse(&format!("{}@example.com", "a".repeat(242))).is_some());
        assert!(Email::parse(&too_long).is_none());
        for text in malformed {
            assert!(Email::parse(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn serialisation_round_trips_a_project_and_omits_an_absent_legacy_sub() {
        // Arrange
        let text = json!([
            { "projectId": "p-1", "name": "team", "createdAt": 1,
              "members": [{ "email": "a@example.com", "role": "owner", "addedAt": 1 },
                          { "email": "b@example.com", "role": "member", "addedAt": 2 }],
              "legacySub": "accounts.google.com:1" },
            project_json("p-2", json!([owner_json("b@example.com")])),
        ]);

        // Act
        let projects = Projects::parse(&text.to_string()).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&projects.to_json().unwrap()).unwrap();

        // Assert
        assert_eq!(written, text);
        assert_eq!(
            projects
                .for_member("p-1", &Email::parse("b@example.com").unwrap())
                .map(|(_, role)| role),
            Some(Role::Member)
        );
    }

    #[test]
    fn a_stored_email_is_read_normalized() {
        // Arrange
        let text = json!([project_json("p-1", json!([owner_json(" A@Example.com")]))]);

        // Act
        let projects = Projects::parse(&text.to_string()).unwrap();

        // Assert
        assert_eq!(
            projects
                .for_member("p-1", &Email::parse("a@example.com").unwrap())
                .map(|(_, role)| role),
            Some(Role::Owner)
        );
    }

    #[test]
    fn rejects_a_project_without_an_owner() {
        // Arrange
        let text = json!([project_json(
            "p-1",
            json!([{ "email": "a@example.com", "role": "member", "addedAt": 1 }])
        )]);

        // Act
        let error = Projects::parse(&text.to_string()).unwrap_err();

        // Assert
        assert!(error.to_string().contains("owner"), "{error}");
    }

    #[test]
    fn rejects_an_email_listed_twice_in_one_project() {
        // Arrange
        let text = json!([project_json(
            "p-1",
            json!([
                owner_json("a@example.com"),
                { "email": "A@example.com", "role": "member", "addedAt": 1 }
            ])
        )]);

        // Act
        let error = Projects::parse(&text.to_string()).unwrap_err();

        // Assert
        assert!(error.to_string().contains("twice"), "{error}");
    }

    #[test]
    fn rejects_a_duplicated_project_id() {
        // Arrange
        let text = json!([
            project_json("p-1", json!([owner_json("a@example.com")])),
            project_json("p-1", json!([owner_json("b@example.com")])),
        ]);

        // Act
        let error = Projects::parse(&text.to_string()).unwrap_err();

        // Assert
        assert!(error.to_string().contains("duplicated"), "{error}");
    }

    #[test]
    fn rejects_two_projects_from_the_same_legacy_sub() {
        // Arrange
        let mut first = project_json("p-1", json!([owner_json("a@example.com")]));
        first["legacySub"] = json!("accounts.google.com:1");
        let mut second = project_json("p-2", json!([owner_json("a@example.com")]));
        second["legacySub"] = json!("accounts.google.com:1");

        // Act
        let error = Projects::parse(&json!([first, second]).to_string()).unwrap_err();

        // Assert
        assert!(error.to_string().contains("legacySub"), "{error}");
    }

    #[test]
    fn rejects_a_role_other_than_owner_or_member() {
        // Arrange
        let text = json!([project_json(
            "p-1",
            json!([{ "email": "a@example.com", "role": "admin", "addedAt": 1 }])
        )]);

        // Act / Assert
        assert!(Projects::parse(&text.to_string()).is_err());
    }

    #[test]
    fn lists_only_the_projects_an_email_belongs_to() {
        // Arrange
        let text = json!([
            project_json("p-1", json!([owner_json("a@example.com")])),
            project_json(
                "p-2",
                json!([owner_json("b@example.com"),
                       { "email": "a@example.com", "role": "member", "addedAt": 1 }])
            ),
            project_json("p-3", json!([owner_json("b@example.com")])),
        ]);
        let projects = Projects::parse(&text.to_string()).unwrap();
        let email = Email::parse("a@example.com").unwrap();

        // Act
        let listed: Vec<(&str, Role)> = projects
            .of_member(&email)
            .map(|(project, role)| (project.project_id.as_str(), role))
            .collect();

        // Assert
        assert_eq!(listed, [("p-1", Role::Owner), ("p-2", Role::Member)]);
    }
}
