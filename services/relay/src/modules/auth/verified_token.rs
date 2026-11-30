use std::time::SystemTime;

pub(crate) type NamespacePath = Vec<String>;

pub(crate) const ANONYMOUS_APP_ID: &str = "anon";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedToken {
    pub(crate) app_id: String,
    pub(crate) publish: Option<NamespacePath>,
    pub(crate) subscribe: Option<NamespacePath>,
    pub(crate) is_relay: bool,
    pub(crate) expires_at: Option<SystemTime>,
    /// The peer relay of a relay session: the `relayId` claim of the token it
    /// presented, or the relay this relay dialed. `None` for a client.
    pub(crate) relay_id: Option<String>,
    /// Reaches every namespace without being a relay token. Set on every
    /// client session when `RELAY_AUTH_DISABLED` is set.
    pub(crate) unrestricted: bool,
}

impl VerifiedToken {
    pub(crate) fn full_access() -> Self {
        Self {
            app_id: String::new(),
            publish: Some(vec![]),
            subscribe: Some(vec![]),
            is_relay: true,
            expires_at: None,
            relay_id: None,
            unrestricted: false,
        }
    }

    pub(crate) fn anonymous() -> Self {
        Self {
            app_id: ANONYMOUS_APP_ID.to_string(),
            publish: Some(vec![]),
            subscribe: Some(vec![]),
            is_relay: false,
            expires_at: None,
            relay_id: None,
            unrestricted: false,
        }
    }

    pub(crate) fn unrestricted() -> Self {
        Self {
            app_id: String::new(),
            publish: Some(vec![]),
            subscribe: Some(vec![]),
            is_relay: false,
            expires_at: None,
            relay_id: None,
            unrestricted: true,
        }
    }

    pub(crate) fn is_anonymous(&self) -> bool {
        *self == Self::anonymous()
    }
}

pub(crate) fn parse_namespace_path(claim: &str) -> NamespacePath {
    if claim.is_empty() {
        return vec![];
    }
    claim.split('/').map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::parse_namespace_path;

    #[test]
    fn empty_claim_is_the_app_root() {
        // Act / Assert
        assert!(parse_namespace_path("").is_empty());
    }

    #[test]
    fn claim_is_split_on_slash() {
        // Act / Assert
        assert_eq!(parse_namespace_path("site1/cam1"), vec!["site1", "cam1"]);
    }
}
