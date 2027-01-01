use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::Claims;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimPolicy {
    /// A relay token is exempt.
    pub max_token_ttl: Duration,
    pub clock_leeway: Duration,
}

impl ClaimPolicy {
    /// For a token that asks a service to act, such as to start a bot or
    /// place a call: it lives at most 5 minutes.
    pub const SHORT_LIVED: Self = Self {
        max_token_ttl: Duration::from_secs(5 * 60),
        clock_leeway: Duration::from_secs(60),
    };
}

impl Default for ClaimPolicy {
    fn default() -> Self {
        Self {
            max_token_ttl: Duration::from_secs(24 * 60 * 60),
            clock_leeway: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ClaimError {
    #[error("token has no iat or exp")]
    MissingLifetime,
    #[error("expired")]
    Expired,
    #[error("not_yet_valid")]
    NotYetValid,
    #[error("ttl_too_long")]
    TtlTooLong,
    #[error("namespace path contains an empty element")]
    EmptyElement,
    /// `exp` plus the clock leeway, or `iat`, is later than `SystemTime` can
    /// hold.
    #[error("lifetime_out_of_range")]
    LifetimeOutOfRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Publish,
    Subscribe,
    Bots,
    Calls,
}

/// A token the VTS `POST /verify` found signed by its app's secret. The VTS
/// checks only the signature: `check` is the caller's.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedToken {
    pub app_id: String,
    pub is_relay: bool,
    pub claims: Claims,
}

impl SignedToken {
    /// Checks the lifetime and that each namespace claim is `""` or
    /// `/`-separated non-empty elements. Once it passes, `iat` and `exp`
    /// convert to a `SystemTime` without overflowing.
    pub fn check(&self, policy: ClaimPolicy, now: SystemTime) -> Result<(), ClaimError> {
        let (Some(iat), Some(exp)) = (self.claims.iat, self.claims.exp) else {
            return Err(ClaimError::MissingLifetime);
        };
        let time = |secs: u64, leeway: Duration| {
            SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(secs))
                .and_then(|time| time.checked_add(leeway))
                .ok_or(ClaimError::LifetimeOutOfRange)
        };
        if time(exp, policy.clock_leeway)? <= now {
            return Err(ClaimError::Expired);
        }
        if time(iat, Duration::ZERO)? > now + policy.clock_leeway {
            return Err(ClaimError::NotYetValid);
        }
        if !self.is_relay && exp.saturating_sub(iat) > policy.max_token_ttl.as_secs() {
            return Err(ClaimError::TtlTooLong);
        }
        for claim in [
            &self.claims.publish,
            &self.claims.subscribe,
            &self.claims.bots,
            &self.claims.calls,
        ]
        .into_iter()
        .flatten()
        {
            if !claim.is_empty() && claim.split('/').any(str::is_empty) {
                return Err(ClaimError::EmptyElement);
            }
        }
        Ok(())
    }

    fn claimed_prefix(&self, access: Access) -> Option<String> {
        let claim = match access {
            Access::Publish => self.claims.publish.as_deref(),
            Access::Subscribe => self.claims.subscribe.as_deref(),
            Access::Bots => self.claims.bots.as_deref(),
            Access::Calls => self.claims.calls.as_deref(),
        }?;
        Some(if claim.is_empty() {
            self.app_id.clone()
        } else {
            format!("{}/{claim}", self.app_id)
        })
    }

    /// The namespace prefix a client token's claim for `access` covers:
    /// `app_id` for an empty claim, `app_id/claim` otherwise, and `None`
    /// without the claim or for a relay token.
    pub fn permitted_prefix(&self, access: Access) -> Option<String> {
        if self.is_relay {
            return None;
        }
        self.claimed_prefix(access)
    }

    /// Whether the claim for `access` covers `namespace`, a full namespace
    /// starting with the app id, element by element: `""` covers the whole
    /// app, `room` covers `<appId>/room` and below but not `<appId>/room2`.
    pub fn covers(&self, access: Access, namespace: &str) -> bool {
        self.claimed_prefix(access)
            .is_some_and(|prefix| is_within(&prefix, namespace))
    }

    /// Whether a client token's claim covers `access` on `namespace`. Always
    /// false for a relay token.
    pub fn permits(&self, access: Access, namespace: &str) -> bool {
        self.permitted_prefix(access)
            .is_some_and(|prefix| is_within(&prefix, namespace))
    }
}

/// Whether `namespace` is `prefix` or below it, element by element: `app`
/// holds `app/room` but not `application`.
pub fn is_within(prefix: &str, namespace: &str) -> bool {
    namespace
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use proptest::prelude::*;

    use super::*;

    const NOW_SECS: u64 = 1_759_600_000;

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(NOW_SECS)
    }

    fn signed(is_relay: bool, iat: u64, exp: u64, publish: Option<&str>) -> SignedToken {
        SignedToken {
            app_id: "APP".to_string(),
            is_relay,
            claims: Claims {
                app_id: "APP".to_string(),
                publish: publish.map(str::to_string),
                subscribe: Some("site1".to_string()),
                bots: None,
                calls: None,
                iat: Some(iat),
                exp: Some(exp),
                relay_id: None,
            },
        }
    }

    fn check(token: &SignedToken) -> Result<(), ClaimError> {
        token.check(ClaimPolicy::default(), now())
    }

    #[test]
    fn a_namespace_is_within_a_prefix_on_element_boundaries() {
        // Act / Assert
        assert!(is_within("app", "app"));
        assert!(is_within("app", "app/room/alice"));
        assert!(!is_within("app", "application/room"));
        assert!(!is_within("app", "other/app"));
    }

    #[test]
    fn a_lifetime_past_what_system_time_holds_is_rejected_without_panicking() {
        for (iat, exp) in [(NOW_SECS, u64::MAX), (u64::MAX, NOW_SECS + 60)] {
            // Arrange
            let token = signed(true, iat, exp, None);

            // Act
            let result = check(&token);

            // Assert
            assert_eq!(
                result,
                Err(ClaimError::LifetimeOutOfRange),
                "iat {iat}, exp {exp}"
            );
        }
    }

    #[test]
    fn a_vts_answer_deserializes() {
        // Act
        let token: SignedToken = serde_json::from_str(
            r#"{"appId":"APP","isRelay":true,"claims":{"appId":"APP","publish":"","iat":1,"exp":2}}"#,
        )
        .unwrap();

        // Assert
        assert_eq!(token.app_id, "APP");
        assert!(token.is_relay);
        assert_eq!(token.claims.publish.as_deref(), Some(""));
    }

    #[test]
    fn a_valid_client_token_passes() {
        // Act / Assert
        assert_eq!(
            check(&signed(
                false,
                NOW_SECS - 10,
                NOW_SECS + 3600,
                Some("site1/cam1")
            )),
            Ok(())
        );
    }

    #[test]
    fn missing_exp_is_rejected() {
        // Arrange
        let mut token = signed(false, NOW_SECS, NOW_SECS + 60, None);
        token.claims.exp = None;

        // Act / Assert
        assert_eq!(check(&token), Err(ClaimError::MissingLifetime));
    }

    #[test]
    fn expiry_is_judged_with_the_leeway() {
        // Act / Assert
        assert_eq!(
            check(&signed(false, NOW_SECS - 200, NOW_SECS - 61, None)),
            Err(ClaimError::Expired)
        );
        assert_eq!(
            check(&signed(false, NOW_SECS - 200, NOW_SECS - 30, None)),
            Ok(())
        );
    }

    #[test]
    fn issue_time_is_judged_with_the_leeway() {
        // Act / Assert
        assert_eq!(
            check(&signed(false, NOW_SECS + 61, NOW_SECS + 3600, None)),
            Err(ClaimError::NotYetValid)
        );
        assert_eq!(
            check(&signed(false, NOW_SECS + 60, NOW_SECS + 3600, None)),
            Ok(())
        );
    }

    #[test]
    fn only_a_relay_token_may_outlive_the_maximum_ttl() {
        // Act / Assert
        assert_eq!(
            check(&signed(false, NOW_SECS, NOW_SECS + 24 * 3600 + 1, None)),
            Err(ClaimError::TtlTooLong)
        );
        assert_eq!(
            check(&signed(false, NOW_SECS, NOW_SECS + 24 * 3600, None)),
            Ok(())
        );
        assert_eq!(
            check(&signed(
                true,
                NOW_SECS,
                NOW_SECS + 365 * 24 * 3600,
                Some("")
            )),
            Ok(())
        );
    }

    #[test]
    fn a_path_with_an_empty_element_is_rejected() {
        // Act / Assert
        assert_eq!(
            check(&signed(false, NOW_SECS, NOW_SECS + 60, Some("site1//cam1"))),
            Err(ClaimError::EmptyElement)
        );
    }

    #[test]
    fn claims_cover_namespaces_on_element_boundaries() {
        // Arrange
        let token = signed(false, NOW_SECS, NOW_SECS + 60, None);

        // Act / Assert
        assert!(token.covers(Access::Subscribe, "APP/site1"));
        assert!(token.covers(Access::Subscribe, "APP/site1/recordings/id"));
        assert!(!token.covers(Access::Subscribe, "APP/site10"));
        assert!(!token.covers(Access::Subscribe, "APP"));
        assert!(!token.covers(Access::Subscribe, "OTHER/site1"));
        assert!(!token.covers(Access::Publish, "APP/site1"));
    }

    #[test]
    fn only_a_non_relay_token_whose_claim_covers_the_namespace_permits_it() {
        // Arrange
        let client = signed(false, NOW_SECS, NOW_SECS + 60, None);
        let relay = signed(true, NOW_SECS, NOW_SECS + 60, None);

        // Act / Assert
        assert!(client.permits(Access::Subscribe, "APP/site1"));
        assert!(!client.permits(Access::Subscribe, "APP/site2"));
        assert!(!client.permits(Access::Publish, "APP/site1"));
        assert!(relay.covers(Access::Subscribe, "APP/site1"));
        assert!(!relay.permits(Access::Subscribe, "APP/site1"));
    }

    #[test]
    fn only_the_bots_claim_covers_bot_launches() {
        // Arrange
        let mut token = signed(false, NOW_SECS, NOW_SECS + 60, Some(""));
        token.claims.bots = Some("site1".to_string());

        // Act / Assert
        assert!(token.covers(Access::Bots, "APP/site1"));
        assert!(!token.covers(Access::Bots, "APP/site2"));
        assert!(
            !signed(false, NOW_SECS, NOW_SECS + 60, Some("")).covers(Access::Bots, "APP/site1")
        );
    }

    #[test]
    fn only_the_calls_claim_covers_phone_calls() {
        // Arrange
        let mut token = signed(false, NOW_SECS, NOW_SECS + 60, Some(""));
        token.claims.calls = Some("site1".to_string());

        // Act / Assert
        assert!(token.covers(Access::Calls, "APP/site1/phone/c1"));
        assert!(!token.covers(Access::Calls, "APP/site2/phone/c1"));
        assert!(!token.covers(Access::Bots, "APP/site1"));
        assert!(
            !signed(false, NOW_SECS, NOW_SECS + 60, Some("")).covers(Access::Calls, "APP/site1")
        );
    }

    #[test]
    fn a_calls_path_with_an_empty_element_is_rejected() {
        // Arrange
        let mut token = signed(false, NOW_SECS, NOW_SECS + 60, None);
        token.claims.calls = Some("/site1".to_string());

        // Act / Assert
        assert_eq!(check(&token), Err(ClaimError::EmptyElement));
    }

    #[test]
    fn a_bots_path_with_an_empty_element_is_rejected() {
        // Arrange
        let mut token = signed(false, NOW_SECS, NOW_SECS + 60, None);
        token.claims.bots = Some("site1/".to_string());

        // Act / Assert
        assert_eq!(check(&token), Err(ClaimError::EmptyElement));
    }

    #[test]
    fn an_empty_claim_covers_the_whole_app() {
        // Arrange
        let token = signed(false, NOW_SECS, NOW_SECS + 60, Some(""));

        // Act / Assert
        assert!(token.covers(Access::Publish, "APP"));
        assert!(token.covers(Access::Publish, "APP/any/room"));
        assert!(!token.covers(Access::Publish, "APPX"));
    }

    #[test]
    fn permitted_prefix_is_the_app_for_an_empty_claim_and_none_without_a_claim_or_for_a_relay() {
        // Arrange
        let empty_claim = signed(false, NOW_SECS, NOW_SECS + 60, Some(""));
        let scoped = signed(false, NOW_SECS, NOW_SECS + 60, Some("site1/cam1"));
        let no_claim = signed(false, NOW_SECS, NOW_SECS + 60, None);
        let relay = signed(true, NOW_SECS, NOW_SECS + 60, Some("site1"));

        // Act / Assert
        assert_eq!(
            empty_claim.permitted_prefix(Access::Publish),
            Some("APP".to_string())
        );
        assert_eq!(
            scoped.permitted_prefix(Access::Publish),
            Some("APP/site1/cam1".to_string())
        );
        assert_eq!(no_claim.permitted_prefix(Access::Publish), None);
        assert_eq!(
            no_claim.permitted_prefix(Access::Subscribe),
            Some("APP/site1".to_string())
        );
        assert_eq!(relay.permitted_prefix(Access::Publish), None);
        assert_eq!(relay.permitted_prefix(Access::Subscribe), None);
    }

    fn path_element() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => Just(String::new()),
            2 => Just("room".to_string()),
            2 => Just("room2".to_string()),
            1 => Just("site".to_string()),
            1 => Just("site2".to_string()),
        ]
    }

    fn path(max_elements: usize) -> impl Strategy<Value = String> {
        prop::collection::vec(path_element(), 1..=max_elements)
            .prop_map(|elements| elements.join("/"))
    }

    fn claim() -> impl Strategy<Value = Option<String>> {
        prop::option::of(prop_oneof![
            1 => Just(String::new()),
            4 => path(3),
        ])
    }

    fn namespace_path(app_id: String) -> impl Strategy<Value = String> {
        prop_oneof![
            4 => prop::collection::vec(path_element(), 0..=3).prop_map(move |tail| {
                let mut elements = vec![app_id.clone()];
                elements.extend(tail);
                elements.join("/")
            }),
            1 => path(4),
        ]
    }

    proptest! {
        #[test]
        fn permits_and_covers_follow_the_claimed_prefix_element_by_element(
            (app_id, namespace) in "[a-z]{1,4}".prop_flat_map(|app_id| {
                let ns = namespace_path(app_id.clone());
                (Just(app_id), ns)
            }),
            claim in claim(),
            is_relay in any::<bool>(),
        ) {
            // Arrange
            let token = SignedToken {
                app_id: app_id.clone(),
                is_relay,
                claims: Claims {
                    app_id: app_id.clone(),
                    publish: None,
                    subscribe: claim.clone(),
                    bots: None,
                    calls: None,
                    iat: None,
                    exp: None,
                    relay_id: None,
                },
            };

            // Act
            let permits = token.permits(Access::Subscribe, &namespace);
            let covers = token.covers(Access::Subscribe, &namespace);

            // Assert
            let expected = claim.as_deref().is_some_and(|claim| {
                let mut prefix = vec![app_id.as_str()];
                if !claim.is_empty() {
                    prefix.extend(claim.split('/'));
                }
                namespace.split('/').collect::<Vec<_>>().starts_with(&prefix)
            });
            prop_assert_eq!(permits, !is_relay && expected);
            prop_assert_eq!(covers, expected);
        }
    }
}
