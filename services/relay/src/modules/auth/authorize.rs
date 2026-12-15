use crate::modules::{auth::verified_token::VerifiedToken, domain::track_key::TrackNamespace};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Publish,
    Subscribe,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Denied {
    pub(crate) reason: &'static str,
}

pub(crate) fn authorize(
    token: &VerifiedToken,
    operation: Operation,
    namespace: &TrackNamespace,
) -> Result<(), Denied> {
    let Some((app_id, relative_path)) = namespace.fields().split_first() else {
        return Err(Denied {
            reason: "namespace is empty",
        });
    };
    if !token.is_relay && !token.unrestricted && app_id.as_ref() != token.app_id.as_bytes() {
        return Err(Denied {
            reason: "namespace does not belong to the token's appId",
        });
    }
    let granted = match operation {
        Operation::Publish => token.publish.as_deref(),
        Operation::Subscribe => token.subscribe.as_deref(),
    };
    let Some(granted) = granted else {
        return Err(Denied {
            reason: match operation {
                Operation::Publish => "token does not grant publish",
                Operation::Subscribe => "token does not grant subscribe",
            },
        });
    };
    let within_granted = granted.len() <= relative_path.len()
        && granted
            .iter()
            .zip(relative_path)
            .all(|(granted, field)| granted.as_bytes() == field.as_ref());
    if within_granted {
        Ok(())
    } else {
        Err(Denied {
            reason: "namespace is outside the granted path",
        })
    }
}

#[cfg(test)]
mod tests {
    use moqt::TrackNamespace;

    use super::{Operation, authorize};
    use crate::modules::auth::{
        test_support::{app_token, relay_token},
        verified_token::VerifiedToken,
    };

    fn namespace(elements: &[&str]) -> TrackNamespace {
        TrackNamespace::from(elements)
    }

    #[test]
    fn granted_prefix_allows_equal_and_longer_namespaces() {
        // Arrange
        let token = app_token(Some("site1"), None);

        // Act / Assert
        assert!(authorize(&token, Operation::Publish, &namespace(&["APP", "site1"])).is_ok());
        assert!(
            authorize(
                &token,
                Operation::Publish,
                &namespace(&["APP", "site1", "cam1"])
            )
            .is_ok()
        );
    }

    #[test]
    fn prefix_match_is_per_element_not_per_character() {
        // Arrange
        let token = app_token(Some("site1"), None);

        // Act
        let denied = authorize(&token, Operation::Publish, &namespace(&["APP", "site10"]));

        // Assert
        assert_eq!(
            denied.unwrap_err().reason,
            "namespace is outside the granted path"
        );
    }

    #[test]
    fn shorter_namespace_than_granted_path_is_denied() {
        // Arrange
        let token = app_token(Some("site1"), None);

        // Act
        let denied = authorize(&token, Operation::Publish, &namespace(&["APP"]));

        // Assert
        assert_eq!(
            denied.unwrap_err().reason,
            "namespace is outside the granted path"
        );
    }

    #[test]
    fn sibling_namespace_is_denied() {
        // Arrange
        let token = app_token(Some("site1"), None);

        // Act
        let denied = authorize(&token, Operation::Publish, &namespace(&["APP", "site2"]));

        // Assert
        assert!(denied.is_err());
    }

    #[test]
    fn root_claim_allows_everything_under_the_app_id() {
        // Arrange
        let token = app_token(Some(""), Some(""));

        // Act / Assert
        assert!(authorize(&token, Operation::Publish, &namespace(&["APP"])).is_ok());
        assert!(
            authorize(
                &token,
                Operation::Subscribe,
                &namespace(&["APP", "anything", "deep"])
            )
            .is_ok()
        );
    }

    #[test]
    fn root_claim_does_not_reach_other_app_ids() {
        // Arrange
        let token = app_token(Some(""), Some(""));

        // Act
        let denied = authorize(&token, Operation::Publish, &namespace(&["OTHER", "x"]));

        // Assert
        assert_eq!(
            denied.unwrap_err().reason,
            "namespace does not belong to the token's appId"
        );
    }

    #[test]
    fn operation_without_matching_claim_is_denied() {
        // Arrange
        let token = app_token(Some("site1"), None);

        // Act
        let denied = authorize(&token, Operation::Subscribe, &namespace(&["APP", "site1"]));

        // Assert
        assert_eq!(denied.unwrap_err().reason, "token does not grant subscribe");
    }

    #[test]
    fn empty_namespace_is_denied() {
        // Arrange
        let token = app_token(Some(""), None);

        // Act
        let denied = authorize(&token, Operation::Publish, &TrackNamespace::default());

        // Assert
        assert_eq!(denied.unwrap_err().reason, "namespace is empty");
    }

    #[test]
    fn relay_token_skips_the_app_id_check() {
        // Arrange
        let token = relay_token();

        // Act / Assert
        assert!(
            authorize(
                &token,
                Operation::Subscribe,
                &namespace(&["APP", "site1", "cam1"])
            )
            .is_ok()
        );
        assert!(authorize(&token, Operation::Publish, &namespace(&["OTHER"])).is_ok());
    }

    #[test]
    fn anonymous_token_reaches_only_the_anon_namespace() {
        // Arrange
        let token = VerifiedToken::anonymous();

        // Act / Assert
        assert!(authorize(&token, Operation::Publish, &namespace(&["anon", "room"])).is_ok());
        assert!(
            authorize(
                &token,
                Operation::Subscribe,
                &namespace(&["anon", "room", "cam"])
            )
            .is_ok()
        );
        assert_eq!(
            authorize(&token, Operation::Publish, &namespace(&["APP", "room"]))
                .unwrap_err()
                .reason,
            "namespace does not belong to the token's appId"
        );
    }

    #[test]
    fn unrestricted_token_reaches_every_namespace() {
        // Arrange
        let token = VerifiedToken::unrestricted();

        // Act / Assert
        assert!(
            authorize(
                &token,
                Operation::Subscribe,
                &namespace(&["nonexistent", "x"])
            )
            .is_ok()
        );
        assert!(authorize(&token, Operation::Publish, &namespace(&["APP", "room"])).is_ok());
        assert!(
            authorize(
                &token,
                Operation::Publish,
                &namespace(&["moq-test-00", "room"])
            )
            .is_ok()
        );
    }
}
