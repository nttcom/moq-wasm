use serde::Deserialize;

use crate::{
    apps::{MAX_TOKEN_TTL_SECONDS, StreamKeyRequest, TokenScope},
    projects::{Email, Role},
};

pub(crate) const MAX_NAME_CHARS: usize = 64;
const MAX_PATH_CHARS: usize = 255;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InvalidInput(pub(crate) &'static str);

/// Names an app or a project.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NameRequest {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddMemberRequest {
    email: String,
    pub(crate) role: Role,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChangeRoleRequest {
    pub(crate) role: Role,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct IssueTokenRequest {
    publish: Option<String>,
    subscribe: Option<String>,
    ttl_seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateStreamKeyRequest {
    namespace: String,
    name: Option<String>,
}

impl NameRequest {
    pub(crate) fn name(&self) -> Result<String, InvalidInput> {
        display_name(&self.name)
    }
}

impl AddMemberRequest {
    pub(crate) fn email(&self) -> Result<Email, InvalidInput> {
        member_email(&self.email)
    }
}

pub(crate) fn member_email(text: &str) -> Result<Email, InvalidInput> {
    Email::parse(text).ok_or(InvalidInput("invalid_email"))
}

impl CreateStreamKeyRequest {
    pub(crate) fn stream_key(&self) -> Result<StreamKeyRequest, InvalidInput> {
        if self.namespace.is_empty() {
            return Err(InvalidInput("invalid_path"));
        }
        Ok(StreamKeyRequest {
            namespace: namespace_path(&self.namespace)?,
            name: self.name.as_deref().map(display_name).transpose()?,
        })
    }
}

impl IssueTokenRequest {
    pub(crate) fn scope(&self) -> Result<TokenScope, InvalidInput> {
        if self.publish.is_none() && self.subscribe.is_none() {
            return Err(InvalidInput("no_scope"));
        }
        if self.ttl_seconds == 0 || self.ttl_seconds > MAX_TOKEN_TTL_SECONDS {
            return Err(InvalidInput("invalid_ttl"));
        }
        Ok(TokenScope {
            publish: self.publish.as_deref().map(namespace_path).transpose()?,
            subscribe: self.subscribe.as_deref().map(namespace_path).transpose()?,
            ttl_seconds: self.ttl_seconds,
        })
    }
}

fn display_name(name: &str) -> Result<String, InvalidInput> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || has_control(name) {
        return Err(InvalidInput("invalid_name"));
    }
    Ok(name.to_owned())
}

fn namespace_path(path: &str) -> Result<String, InvalidInput> {
    let well_formed = path.is_empty() || path.split('/').all(|element| !element.is_empty());
    if !well_formed || path.chars().count() > MAX_PATH_CHARS || has_control(path) {
        return Err(InvalidInput("invalid_path"));
    }
    Ok(path.to_owned())
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_request(
        publish: Option<&str>,
        subscribe: Option<&str>,
        ttl: u64,
    ) -> IssueTokenRequest {
        IssueTokenRequest {
            publish: publish.map(Into::into),
            subscribe: subscribe.map(Into::into),
            ttl_seconds: ttl,
        }
    }

    fn app_request(name: &str) -> NameRequest {
        NameRequest { name: name.into() }
    }

    fn stream_key_request(namespace: &str, name: Option<&str>) -> CreateStreamKeyRequest {
        CreateStreamKeyRequest {
            namespace: namespace.into(),
            name: name.map(Into::into),
        }
    }

    #[test]
    fn a_stream_key_needs_a_namespace_under_the_app() {
        // Act
        let empty = stream_key_request("", None).stream_key().err();
        let malformed = stream_key_request("live/", None).stream_key().err();
        let nested = stream_key_request("live/obs", None).stream_key();

        // Assert
        assert_eq!(empty, Some(InvalidInput("invalid_path")));
        assert_eq!(malformed, Some(InvalidInput("invalid_path")));
        assert_eq!(nested.unwrap().namespace, "live/obs");
    }

    #[test]
    fn a_stream_key_name_is_optional_and_follows_the_app_name_rules() {
        // Act
        let unnamed = stream_key_request("live", None).stream_key().unwrap();
        let named = stream_key_request("live", Some("  studio  "))
            .stream_key()
            .unwrap();
        let blank = stream_key_request("live", Some("  ")).stream_key().err();

        // Assert
        assert_eq!(unnamed.name, None);
        assert_eq!(named.name.as_deref(), Some("studio"));
        assert_eq!(blank, Some(InvalidInput("invalid_name")));
    }

    #[test]
    fn a_name_is_trimmed() {
        // Act / Assert
        assert_eq!(app_request("  camera  ").name(), Ok("camera".to_owned()));
    }

    #[test]
    fn a_name_must_be_one_to_64_characters_without_control_characters() {
        // Act
        let blank = app_request("   ").name();
        let too_long = app_request(&"あ".repeat(65)).name();
        let with_newline = app_request("line\nbreak").name();
        let longest = app_request(&"あ".repeat(64)).name();

        // Assert
        assert_eq!(blank, Err(InvalidInput("invalid_name")));
        assert_eq!(too_long, Err(InvalidInput("invalid_name")));
        assert_eq!(with_newline, Err(InvalidInput("invalid_name")));
        assert!(longest.is_ok());
    }

    #[test]
    fn an_empty_path_grants_the_whole_app() {
        // Act
        let scope = token_request(Some(""), None, 3600).scope().unwrap();

        // Assert
        assert_eq!(scope.publish.as_deref(), Some(""));
        assert_eq!(scope.subscribe, None);
    }

    #[test]
    fn a_path_with_an_empty_element_is_rejected() {
        // Act / Assert
        for path in ["/site1", "site1/", "site1//cam1"] {
            assert_eq!(
                token_request(Some(path), None, 3600).scope().err(),
                Some(InvalidInput("invalid_path")),
                "{path}"
            );
        }
    }

    #[test]
    fn a_token_needs_publish_or_subscribe() {
        // Act / Assert
        assert_eq!(
            token_request(None, None, 3600).scope().err(),
            Some(InvalidInput("no_scope"))
        );
    }

    #[test]
    fn the_lifetime_is_one_second_to_24_hours() {
        // Act
        let zero = token_request(Some(""), None, 0).scope().err();
        let too_long = token_request(Some(""), None, MAX_TOKEN_TTL_SECONDS + 1)
            .scope()
            .err();
        let longest = token_request(Some(""), None, MAX_TOKEN_TTL_SECONDS).scope();

        // Assert
        assert_eq!(zero, Some(InvalidInput("invalid_ttl")));
        assert_eq!(too_long, Some(InvalidInput("invalid_ttl")));
        assert!(longest.is_ok());
    }
}
