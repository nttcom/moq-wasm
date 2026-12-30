mod jwt;
#[cfg(feature = "moqt")]
mod moqt;
#[cfg(feature = "hmac")]
mod random_key;
mod signed_token;
mod temporary_app;
#[cfg(feature = "temporary-apps-client")]
mod temporary_apps_client;
#[cfg(feature = "vts-client")]
mod vts_client;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[cfg(feature = "hmac")]
pub use jwt::{SignatureError, sign_token, verify_signature};
pub use jwt::{decode_unverified_claims, decode_unverified_payload};
#[cfg(feature = "moqt")]
pub use moqt::token_claims_reader;
#[cfg(feature = "hmac")]
pub use random_key::{key_digest, key_matches, random_hex};
pub use signed_token::{Access, ClaimError, ClaimPolicy, SignedToken};
pub use temporary_app::{TemporaryAppTokenError, temporary_app_id};
#[cfg(feature = "temporary-apps-client")]
pub use temporary_apps_client::renew_temporary_app_token;
#[cfg(feature = "vts-client")]
pub use vts_client::{AuthorizeError, Rejection, VtsClient, VtsVerifyError};

/// The `appId` prefix of a temporary app: an app that exists only as the
/// tokens issued for it, all signed with one shared secret instead of a
/// registered one.
pub const TEMPORARY_APP_ID_PREFIX: &str = "temp-";

/// The `appId` shared by anonymous clients and their telemetry.
pub const ANONYMOUS_APP_ID: &str = "anon";

/// The app whose share of a per-app limit `app_id` uses up: temporary apps
/// have one share together, because one person can create many of them.
pub fn limited_app(app_id: &str) -> &str {
    if app_id.starts_with(TEMPORARY_APP_ID_PREFIX) {
        TEMPORARY_APP_ID_PREFIX
    } else {
        app_id
    }
}

/// How many of something may run at once, in total and for one app, so that
/// no app takes every place. Apps are told apart by [`limited_app`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppLimit {
    max: usize,
    per_app: usize,
}

impl AppLimit {
    /// An app's share is half of `max`, rounded up, when `per_app` is `None`.
    /// Returns `None` when `per_app` is not between 1 and `max`.
    pub fn new(max: usize, per_app: Option<usize>) -> Option<Self> {
        if per_app.is_some_and(|per_app| !(1..=max).contains(&per_app)) {
            return None;
        }
        Some(Self {
            max,
            per_app: per_app.unwrap_or(max.div_ceil(2)),
        })
    }

    /// Whether `app_id` may not start another one while those of the apps in
    /// `running` run.
    pub fn is_full<'a>(
        &self,
        app_id: &str,
        running: impl ExactSizeIterator<Item = &'a str>,
    ) -> bool {
        let app = limited_app(app_id);
        running.len() >= self.max
            || running.filter(|other| limited_app(other) == app).count() >= self.per_app
    }
}

/// The app a namespace path belongs to: its first element.
pub fn app_of(namespace_prefix: &str) -> &str {
    namespace_prefix.split('/').next().unwrap_or_default()
}

/// The current time in Unix seconds, the unit of `iat` and `exp`; 0 when the
/// system clock is before the Unix epoch.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// [`unix_now`] in milliseconds.
pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Claims {
    pub app_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<String>,
    /// Relative namespace path under which the token may start, stop and list
    /// bots on the bot service; `""` is the whole app root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bots: Option<String>,
    /// Relative namespace path under which the token may place, answer and
    /// end phone calls on the SIP gateway; `""` is the whole app root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iat: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exp: Option<u64>,
    /// The `RELAY_ID` of the relay presenting this token. The accepting relay
    /// reads it only from a relay app's token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_id: Option<String>,
}

impl Claims {
    /// `now` is Unix seconds.
    pub fn issued(
        app_id: String,
        publish: Option<String>,
        subscribe: Option<String>,
        now: u64,
        lifetime: Duration,
    ) -> Self {
        Self {
            app_id,
            publish,
            subscribe,
            bots: None,
            calls: None,
            iat: Some(now),
            exp: Some(now + lifetime.as_secs()),
            relay_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn system_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn an_app_limit_refuses_a_full_total_or_a_full_share() {
        // Arrange
        let limit = AppLimit::new(3, None).unwrap();
        let full = |app: &str, running: &[&str]| limit.is_full(app, running.iter().copied());

        // Act
        let results = [
            full("a", &["a"]),
            full("a", &["a", "a"]),
            full("b", &["a", "a"]),
            full("c", &["a", "a", "b"]),
            full("temp-3", &["temp-1", "temp-2"]),
        ];

        // Assert: the share is 2, and temporary apps have one together
        assert_eq!(results, [false, true, false, true, true]);
        assert!(AppLimit::new(3, Some(0)).is_none());
        assert!(AppLimit::new(3, Some(4)).is_none());
        assert!(AppLimit::new(3, Some(3)).is_some());
    }

    #[test]
    fn temporary_apps_share_one_limit_and_other_apps_have_their_own() {
        // Act
        let apps = ["temp-1", "temp-2", "app", ANONYMOUS_APP_ID].map(limited_app);

        // Assert
        assert_eq!(apps, ["temp-", "temp-", "app", "anon"]);
    }

    #[test]
    fn unix_now_reads_the_system_clock_in_seconds() {
        // Arrange
        let before = system_secs();

        // Act
        let now = unix_now();

        // Assert
        let after = system_secs();
        assert!(
            (before..=after).contains(&now),
            "{before} <= {now} <= {after}"
        );
    }

    #[test]
    fn issued_claims_expire_the_lifetime_after_now() {
        // Act
        let claims = Claims::issued(
            "APP".into(),
            Some("cam1".into()),
            None,
            100,
            Duration::from_secs(60),
        );

        // Assert
        assert_eq!((claims.iat, claims.exp), (Some(100), Some(160)));
    }

    #[test]
    fn deserialisation_reads_every_claim_and_ignores_unknown_ones() {
        // Arrange
        let payload = json!({
            "appId": "APP",
            "publish": "site1/cam1",
            "subscribe": "",
            "bots": "site1",
            "calls": "site1/phone",
            "iat": 1,
            "exp": 2,
            "relayId": "relay-a",
            "custom": "ignored",
        });

        // Act
        let claims: Claims = serde_json::from_value(payload).unwrap();

        // Assert
        assert_eq!(
            claims,
            Claims {
                app_id: "APP".into(),
                publish: Some("site1/cam1".into()),
                subscribe: Some(String::new()),
                bots: Some("site1".into()),
                calls: Some("site1/phone".into()),
                iat: Some(1),
                exp: Some(2),
                relay_id: Some("relay-a".into()),
            }
        );
    }

    #[test]
    fn optional_claims_default_to_none() {
        // Act
        let claims: Claims = serde_json::from_value(json!({ "appId": "APP" })).unwrap();

        // Assert
        assert_eq!(
            claims,
            Claims {
                app_id: "APP".into(),
                publish: None,
                subscribe: None,
                bots: None,
                calls: None,
                iat: None,
                exp: None,
                relay_id: None,
            }
        );
    }

    #[test]
    fn deserialisation_rejects_a_payload_without_app_id() {
        // Act / Assert
        assert!(serde_json::from_value::<Claims>(json!({ "publish": "" })).is_err());
    }

    #[test]
    fn serialisation_omits_absent_optional_claims() {
        // Arrange
        let claims = Claims {
            app_id: "APP".into(),
            publish: Some(String::new()),
            subscribe: None,
            bots: None,
            calls: None,
            iat: Some(1),
            exp: Some(2),
            relay_id: None,
        };

        // Act / Assert
        assert_eq!(
            serde_json::to_value(&claims).unwrap(),
            json!({ "appId": "APP", "publish": "", "iat": 1, "exp": 2 })
        );
    }
}
