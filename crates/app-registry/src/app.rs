use std::{collections::HashSet, ops::RangeInclusive};

use anyhow::{Context, bail};
use auth_token::TEMPORARY_APP_ID_PREFIX;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::store::Document;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct App {
    pub app_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub secret: String,
    pub is_relay: bool,
    /// IAP `sub` of the employee who owned the app before projects; the console moves such apps
    /// into a project and clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    /// The console project the app belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<Phone>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stream_keys: Vec<StreamKey>,
    /// Fields a newer version wrote, kept so that a write by this one does not drop them. The same
    /// holds for `StreamKey` and `Phone`. Never put them in a response: they may hold secrets.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A long-lived key an encoder (OBS, ffmpeg) uses to publish to the app over
/// RTMPS or SRT through the ingest gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamKey {
    /// Public `sk_` ID, unique across all apps; sent in plaintext in the SRT stream ID.
    pub key_id: String,
    /// 10–79 characters; the SRT passphrase and the part after `.` in the RTMP key `<keyId>.<secret>`.
    pub secret: String,
    /// Path under the app; the key publishes to `<appId>/<namespace>`.
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub created_at: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

pub const STREAM_KEY_ID_PREFIX: &str = "sk_";
const STREAM_KEY_SECRET_LENGTHS: RangeInclusive<usize> = 10..=79;

/// `sk_` and 32 lowercase hex digits.
pub fn is_stream_key_id(text: &str) -> bool {
    text.strip_prefix(STREAM_KEY_ID_PREFIX).is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

impl StreamKey {
    fn validate(&self, index: usize, key_index: usize) -> anyhow::Result<()> {
        let field = format!("apps[{index}].streamKeys[{key_index}]");
        if !is_stream_key_id(&self.key_id) {
            bail!("{field}.keyId must be {STREAM_KEY_ID_PREFIX:?} and 32 lowercase hex digits");
        }
        if !STREAM_KEY_SECRET_LENGTHS.contains(&self.secret.len()) {
            bail!(
                "{field}.secret must be {} to {} characters",
                STREAM_KEY_SECRET_LENGTHS.start(),
                STREAM_KEY_SECRET_LENGTHS.end()
            );
        }
        if self.namespace.split('/').any(str::is_empty) {
            bail!("{field}.namespace must be `/`-separated non-empty elements");
        }
        Ok(())
    }
}

/// The app's phone settings on the SIP gateway
/// (docs/architecture/sip-gateway/architecture.md). Every number and
/// destination prefix is `+` and 1 to 15 digits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Phone {
    /// Numbers whose inbound calls reach this app; one app per number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numbers: Vec<String>,
    /// URL of the app server the gateway asks where to bridge an inbound
    /// call; required when `numbers` is not empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_webhook: Option<String>,
    /// Prefixes of the numbers the app may call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_destinations: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Phone {
    /// Whether `number` is E.164 and starts with one of `allowed_destinations`.
    pub fn allows_destination(&self, number: &str) -> bool {
        is_e164(number)
            && self
                .allowed_destinations
                .iter()
                .any(|prefix| number.starts_with(prefix.as_str()))
    }

    fn validate(&self, index: usize) -> anyhow::Result<()> {
        for number in self.numbers.iter().chain(&self.allowed_destinations) {
            if !is_e164(number) {
                bail!("apps[{index}].phone: {number:?} is not + and 1 to 15 digits");
            }
        }
        if !self.numbers.is_empty() && self.call_webhook.as_deref().is_none_or(str::is_empty) {
            bail!("apps[{index}].phone.callWebhook is required with numbers");
        }
        Ok(())
    }
}

/// Whether `number` is `+` and 1 to 15 digits (ITU-T E.164).
pub fn is_e164(number: &str) -> bool {
    number.strip_prefix('+').is_some_and(|digits| {
        (1..=15).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningSecret<'a> {
    /// The secret that signs or verifies the app's tokens.
    pub secret: &'a str,
    /// Whether the app is a relay. Callers decide whether to accept relay apps.
    pub is_relay: bool,
}

#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum SigningSecretError {
    #[error("app {0} is not registered")]
    UnknownApp(String),
    #[error("temporary app {0} has no temporary app secret configured")]
    MissingTemporarySecret(String),
}

/// The secret of a temporary app's tokens: `None` when `app_id` is not a
/// `temp-` ID, which the registry resolves instead (`Apps::signing_secret`).
/// Lets a caller skip loading the registry for temporary apps.
pub fn temporary_signing_secret<'a>(
    app_id: &str,
    temporary_secret: Option<&'a str>,
) -> Option<Result<SigningSecret<'a>, SigningSecretError>> {
    app_id.starts_with(TEMPORARY_APP_ID_PREFIX).then(|| {
        temporary_secret
            .map(|secret| SigningSecret {
                secret,
                is_relay: false,
            })
            .ok_or_else(|| SigningSecretError::MissingTemporarySecret(app_id.to_owned()))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Apps(Vec<App>);

impl Apps {
    pub fn new(apps: Vec<App>) -> anyhow::Result<Self> {
        let mut app_ids = HashSet::new();
        let mut numbers = HashSet::new();
        let mut key_ids = HashSet::new();
        for (index, app) in apps.iter().enumerate() {
            if app.app_id.is_empty() {
                bail!("apps[{index}].appId must be a non-empty string");
            }
            if app.secret.is_empty() {
                bail!("apps[{index}].secret must be a non-empty string");
            }
            if !app_ids.insert(app.app_id.as_str()) {
                bail!("apps[{index}].appId {:?} is duplicated", app.app_id);
            }
            if let Some(phone) = &app.phone {
                phone.validate(index)?;
                for number in &phone.numbers {
                    if !numbers.insert(number.as_str()) {
                        bail!("apps[{index}].phone number {number} belongs to another app");
                    }
                }
            }
            for (key_index, key) in app.stream_keys.iter().enumerate() {
                key.validate(index, key_index)?;
                if !key_ids.insert(key.key_id.as_str()) {
                    bail!(
                        "apps[{index}].streamKeys[{key_index}].keyId {:?} is duplicated",
                        key.key_id
                    );
                }
            }
        }
        Ok(Self(apps))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let apps =
            serde_json::from_str(text).context("the registry must be a JSON array of apps")?;
        Self::new(apps)
    }

    pub fn to_json(&self) -> anyhow::Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(&self.0)?)
    }

    pub fn get(&self, app_id: &str) -> Option<&App> {
        self.0.iter().find(|app| app.app_id == app_id)
    }

    /// The secret that signs or verifies `app_id`'s tokens, and whether it is a
    /// relay. `temp-` IDs are reserved for temporary apps: they use
    /// `temporary_secret` when configured and are never looked up in the
    /// registry; without one they are rejected.
    pub fn signing_secret<'a>(
        &'a self,
        app_id: &str,
        temporary_secret: Option<&'a str>,
    ) -> Result<SigningSecret<'a>, SigningSecretError> {
        if let Some(signing) = temporary_signing_secret(app_id, temporary_secret) {
            return signing;
        }
        let app = self
            .get(app_id)
            .ok_or_else(|| SigningSecretError::UnknownApp(app_id.to_owned()))?;
        Ok(SigningSecret {
            secret: &app.secret,
            is_relay: app.is_relay,
        })
    }

    pub fn stream_key(&self, key_id: &str) -> Option<(&App, &StreamKey)> {
        self.0.iter().find_map(|app| {
            app.stream_keys
                .iter()
                .find(|key| key.key_id == key_id)
                .map(|key| (app, key))
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = &App> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Document for Apps {
    type Rows = Vec<App>;

    fn parse(text: &str) -> anyhow::Result<Self> {
        Apps::parse(text)
    }

    fn to_json(&self) -> anyhow::Result<Vec<u8>> {
        Apps::to_json(self)
    }

    fn into_rows(self) -> Vec<App> {
        self.0
    }

    fn from_rows(rows: Vec<App>) -> anyhow::Result<Self> {
        Apps::new(rows)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_rows_with_only_the_original_three_fields() {
        // Arrange
        let text = json!([
            { "appId": "a", "secret": "s1", "isRelay": false },
            { "appId": "r", "secret": "s2", "isRelay": true },
        ])
        .to_string();

        // Act
        let apps = Apps::parse(&text).unwrap();

        // Assert
        assert_eq!(
            apps.get("r"),
            Some(&App {
                app_id: "r".into(),
                name: None,
                secret: "s2".into(),
                is_relay: true,
                sub: None,
                project_id: None,
                created_at: None,
                rotated_at: None,
                phone: None,
                stream_keys: Vec::new(),
                extra: Map::new(),
            })
        );
    }

    #[test]
    fn serialisation_round_trips_every_field_and_omits_absent_ones() {
        // Arrange
        let apps = Apps::new(vec![
            App {
                app_id: "a".into(),
                name: Some("camera".into()),
                secret: "s1".into(),
                is_relay: false,
                sub: Some("accounts.google.com:1".into()),
                project_id: Some("8b0c5a52-6f0e-4d5e-9f3a-2f4d6c1b7e90".into()),
                created_at: Some(1),
                rotated_at: Some(2),
                phone: Some(Phone {
                    numbers: vec!["+815012345678".into()],
                    call_webhook: Some("https://app.example/calls".into()),
                    allowed_destinations: vec!["+81".into()],
                    extra: Map::new(),
                }),
                stream_keys: vec![StreamKey {
                    key_id: "sk_0123456789abcdef0123456789abcdef".into(),
                    secret: "abcdefghijklmnopqrstuvwxyz012345".into(),
                    namespace: "live/obs".into(),
                    name: Some("studio".into()),
                    created_at: 3,
                    extra: Map::new(),
                }],
                extra: Map::new(),
            },
            App {
                app_id: "r".into(),
                name: None,
                secret: "s2".into(),
                is_relay: true,
                sub: None,
                project_id: None,
                created_at: None,
                rotated_at: None,
                phone: None,
                stream_keys: Vec::new(),
                extra: Map::new(),
            },
        ])
        .unwrap();

        // Act
        let json: serde_json::Value = serde_json::from_slice(&apps.to_json().unwrap()).unwrap();

        // Assert
        assert_eq!(
            json,
            json!([
                { "appId": "a", "name": "camera", "secret": "s1", "isRelay": false,
                  "sub": "accounts.google.com:1",
                  "projectId": "8b0c5a52-6f0e-4d5e-9f3a-2f4d6c1b7e90", "createdAt": 1,
                  "rotatedAt": 2,
                  "phone": { "numbers": ["+815012345678"],
                             "callWebhook": "https://app.example/calls",
                             "allowedDestinations": ["+81"] },
                  "streamKeys": [{ "keyId": "sk_0123456789abcdef0123456789abcdef",
                                   "secret": "abcdefghijklmnopqrstuvwxyz012345",
                                   "namespace": "live/obs", "name": "studio",
                                   "createdAt": 3 }] },
                { "appId": "r", "secret": "s2", "isRelay": true },
            ])
        );
        assert_eq!(Apps::parse(&json.to_string()).unwrap(), apps);
    }

    #[test]
    fn rejects_a_duplicated_app_id() {
        // Arrange
        let text = json!([
            { "appId": "a", "secret": "s1", "isRelay": false },
            { "appId": "a", "secret": "s2", "isRelay": false },
        ])
        .to_string();

        // Act
        let error = Apps::parse(&text).unwrap_err();

        // Assert
        assert!(error.to_string().contains("duplicated"), "{error}");
    }

    #[test]
    fn one_sub_may_own_several_apps() {
        // Arrange
        let text = json!([
            { "appId": "a", "secret": "s1", "isRelay": false, "sub": "accounts.google.com:1" },
            { "appId": "b", "secret": "s2", "isRelay": false, "sub": "accounts.google.com:1" },
        ])
        .to_string();

        // Act / Assert
        assert_eq!(Apps::parse(&text).unwrap().len(), 2);
    }

    #[test]
    fn rejects_a_missing_secret() {
        // Arrange
        let text = json!([{ "appId": "a", "isRelay": false }]).to_string();

        // Act
        let error = Apps::parse(&text).unwrap_err();

        // Assert
        assert!(format!("{error:#}").contains("secret"), "{error:#}");
    }

    #[test]
    fn rejects_an_empty_secret() {
        // Arrange
        let text = json!([{ "appId": "a", "secret": "", "isRelay": false }]).to_string();

        // Act
        let error = Apps::parse(&text).unwrap_err();

        // Assert
        assert!(error.to_string().contains("secret"), "{error}");
    }

    #[test]
    fn rejects_a_non_boolean_is_relay() {
        // Arrange
        let text = json!([{ "appId": "a", "secret": "s", "isRelay": "yes" }]).to_string();

        // Act / Assert
        assert!(Apps::parse(&text).is_err());
    }

    #[test]
    fn rejects_a_phone_number_that_is_not_e164() {
        // Arrange
        let with_number = |number: &str| {
            json!([{ "appId": "a", "secret": "s", "isRelay": false,
                     "phone": { "allowedDestinations": [number] } }])
            .to_string()
        };

        // Act / Assert: `+` alone would allow every destination
        assert!(Apps::parse(&with_number("+81")).is_ok());
        for number in ["+", "81", "+81-3", "+1234567890123456"] {
            assert!(Apps::parse(&with_number(number)).is_err(), "{number}");
        }
    }

    #[test]
    fn rejects_numbers_without_a_webhook() {
        // Arrange
        let text = json!([{ "appId": "a", "secret": "s", "isRelay": false,
                            "phone": { "numbers": ["+815012345678"] } }])
        .to_string();

        // Act
        let error = Apps::parse(&text).unwrap_err();

        // Assert
        assert!(error.to_string().contains("callWebhook"), "{error}");
    }

    #[test]
    fn rejects_a_number_two_apps_claim() {
        // Arrange
        let phone =
            json!({ "numbers": ["+815012345678"], "callWebhook": "https://app.example/calls" });
        let text = json!([
            { "appId": "a", "secret": "s1", "isRelay": false, "phone": phone },
            { "appId": "b", "secret": "s2", "isRelay": false, "phone": phone },
        ])
        .to_string();

        // Act
        let error = Apps::parse(&text).unwrap_err();

        // Assert
        assert!(error.to_string().contains("another app"), "{error}");
    }

    #[test]
    fn allows_only_destinations_under_an_allowed_prefix() {
        // Arrange
        let phone = Phone {
            numbers: Vec::new(),
            call_webhook: None,
            allowed_destinations: vec!["+8150".into(), "+1".into()],
            extra: Map::new(),
        };

        // Act / Assert
        assert!(phone.allows_destination("+815012345678"));
        assert!(phone.allows_destination("+12025550123"));
        assert!(!phone.allows_destination("+819012345678"));
        assert!(!phone.allows_destination("+8150abc"));
    }

    fn with_stream_keys(keys: &[(&str, serde_json::Value)]) -> String {
        let rows: Vec<serde_json::Value> = keys
            .iter()
            .map(|(app_id, key)| {
                json!({ "appId": app_id, "secret": "s", "isRelay": false, "streamKeys": [key] })
            })
            .collect();
        serde_json::Value::Array(rows).to_string()
    }

    const KEY_1: &str = "sk_0123456789abcdef0123456789abcdef";
    const KEY_2: &str = "sk_fedcba9876543210fedcba9876543210";

    fn stream_key_json(key_id: &str, secret: &str, namespace: &str) -> serde_json::Value {
        json!({ "keyId": key_id, "secret": secret, "namespace": namespace, "createdAt": 1 })
    }

    #[test]
    fn finds_a_stream_key_and_the_app_it_belongs_to() {
        // Arrange
        let apps = Apps::parse(&with_stream_keys(&[
            ("a", stream_key_json(KEY_1, "0123456789", "live")),
            ("b", stream_key_json(KEY_2, "0123456789", "cam/1")),
        ]))
        .unwrap();

        // Act
        let found = apps.stream_key(KEY_2);
        let missing = apps.stream_key("sk_00000000000000000000000000000000");

        // Assert
        let (app, key) = found.unwrap();
        assert_eq!(app.app_id, "b");
        assert_eq!(key.namespace, "cam/1");
        assert!(missing.is_none());
    }

    #[test]
    fn rejects_a_stream_key_id_two_apps_share() {
        // Arrange
        let text = with_stream_keys(&[
            ("a", stream_key_json(KEY_1, "0123456789", "live")),
            ("b", stream_key_json(KEY_1, "9876543210", "live")),
        ]);

        // Act
        let error = Apps::parse(&text).unwrap_err();

        // Assert
        assert!(error.to_string().contains("duplicated"), "{error}");
    }

    #[test]
    fn a_stream_key_id_is_sk_and_32_lowercase_hex_digits() {
        // Arrange
        let with_key_id = |key_id: &str| {
            with_stream_keys(&[("a", stream_key_json(key_id, "0123456789", "live"))])
        };
        let malformed = [
            "key_0123456789abcdef0123456789abcdef",
            "sk_0123456789ABCDEF0123456789abcdef",
            "sk_0123456789abcdef0123456789abcde",
            "sk_0123456789abcdef0123456789abcdef0",
            "sk_0123456789abcdef0123456789abcdeg",
            "sk_0123456789abcdef0123456789abcdef.secret",
            "sk_",
        ];

        // Act / Assert
        assert!(Apps::parse(&with_key_id(KEY_1)).is_ok());
        for key_id in malformed {
            let error = Apps::parse(&with_key_id(key_id)).unwrap_err();
            assert!(error.to_string().contains("keyId"), "{key_id}: {error}");
        }
    }

    #[test]
    fn a_stream_key_secret_is_10_to_79_characters_as_srt_passphrases_are() {
        // Arrange
        let with_secret = |length: usize| {
            with_stream_keys(&[("a", stream_key_json(KEY_1, &"x".repeat(length), "live"))])
        };

        // Act / Assert
        assert!(Apps::parse(&with_secret(9)).is_err());
        assert!(Apps::parse(&with_secret(10)).is_ok());
        assert!(Apps::parse(&with_secret(79)).is_ok());
        assert!(Apps::parse(&with_secret(80)).is_err());
    }

    #[test]
    fn a_stream_key_namespace_has_no_empty_element() {
        // Arrange
        let with_namespace = |namespace: &str| {
            with_stream_keys(&[("a", stream_key_json(KEY_1, "0123456789", namespace))])
        };

        // Act / Assert
        assert!(Apps::parse(&with_namespace("live/obs")).is_ok());
        for namespace in ["", "/", "live/", "/live", "live//obs"] {
            let error = Apps::parse(&with_namespace(namespace)).unwrap_err();
            assert!(
                error.to_string().contains("namespace"),
                "{namespace:?}: {error}"
            );
        }
    }

    #[test]
    fn rejects_a_document_that_is_not_an_array() {
        // Act
        let error = Apps::parse("{}").unwrap_err();

        // Assert
        assert!(error.to_string().contains("array"), "{error}");
    }

    fn apps_for_signing_secret() -> Apps {
        Apps::parse(
            &json!([
                { "appId": "app", "secret": "app-secret", "isRelay": false },
                { "appId": "relay", "secret": "relay-secret", "isRelay": true },
                { "appId": "temp-1", "secret": "registered-temp-secret", "isRelay": true },
            ])
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn a_temporary_app_uses_the_temporary_secret_and_is_not_a_relay() {
        // Arrange
        let apps = apps_for_signing_secret();

        // Act
        let signing = apps
            .signing_secret("temp-1", Some("temporary-secret"))
            .unwrap();

        // Assert
        assert_eq!(
            signing,
            SigningSecret {
                secret: "temporary-secret",
                is_relay: false,
            }
        );
    }

    #[test]
    fn a_temporary_app_without_a_temporary_secret_is_rejected_even_when_registered() {
        // Arrange
        let apps = apps_for_signing_secret();

        // Act / Assert
        assert_eq!(
            apps.signing_secret("temp-1", None),
            Err(SigningSecretError::MissingTemporarySecret("temp-1".into()))
        );
    }

    #[test]
    fn a_registered_app_uses_its_registry_secret() {
        // Arrange
        let apps = apps_for_signing_secret();

        // Act
        let signing = apps.signing_secret("app", None).unwrap();

        // Assert
        assert_eq!(
            signing,
            SigningSecret {
                secret: "app-secret",
                is_relay: false,
            }
        );
    }

    #[test]
    fn a_relay_app_is_reported_as_relay() {
        // Arrange
        let apps = apps_for_signing_secret();

        // Act
        let signing = apps.signing_secret("relay", None).unwrap();

        // Assert
        assert_eq!(
            signing,
            SigningSecret {
                secret: "relay-secret",
                is_relay: true,
            }
        );
    }

    #[test]
    fn an_unknown_app_is_rejected() {
        // Arrange
        let apps = apps_for_signing_secret();

        // Act / Assert
        assert_eq!(
            apps.signing_secret("other", None),
            Err(SigningSecretError::UnknownApp("other".into()))
        );
    }

    #[test]
    fn a_registered_id_has_no_temporary_signing_secret() {
        // Act / Assert
        assert_eq!(
            temporary_signing_secret("app", Some("temporary-secret")),
            None
        );
    }

    const PHONE: &str = "+815012345678";

    fn phone_json(number: &str) -> Value {
        json!({ "numbers": [number], "callWebhook": "https://app.example/calls" })
    }

    fn app_row(app_id: &str) -> Value {
        json!({ "appId": app_id, "secret": "s", "isRelay": false })
    }

    fn unknown_fields() -> impl Strategy<Value = Vec<(String, Value)>> {
        let value = prop_oneof![
            any::<i64>().prop_map(Value::from),
            any::<bool>().prop_map(Value::from),
            "[a-z]{0,8}".prop_map(Value::from),
            Just(Value::Null),
            Just(json!({ "nested": [1, { "deeper": "x" }] })),
        ];
        prop::collection::vec(("x[A-Za-z]{0,8}", value), 0..3)
    }

    proptest! {
        #[test]
        fn fields_a_newer_version_added_survive_a_round_trip(
            app in unknown_fields(),
            phone in unknown_fields(),
            key in unknown_fields(),
        ) {
            // Arrange
            let mut row = app_row("a");
            row["phone"] = phone_json(PHONE);
            row["streamKeys"] = json!([stream_key_json(KEY_1, "0123456789", "live")]);
            for (name, value) in app {
                row[name] = value;
            }
            for (name, value) in phone {
                row["phone"][name] = value;
            }
            for (name, value) in key {
                row["streamKeys"][0][name] = value;
            }
            let rows = json!([row]);

            // Act
            let apps = Apps::parse(&rows.to_string()).unwrap();
            let written: Value = serde_json::from_slice(&apps.to_json().unwrap()).unwrap();

            // Assert
            prop_assert_eq!(written, rows);
        }
    }
}
