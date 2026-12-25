//! Short-lived Cloud Storage tokens limited to the objects of one directory, so
//! that a workload without any bucket role can write there
//! (<https://docs.cloud.google.com/iam/docs/downscoping-short-lived-credentials>).

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::metadata_token::{AccessToken, METADATA_TOKEN_URL, MetadataToken};

const STS_URL: &str = "https://sts.googleapis.com/v1/token";
const STS_TIMEOUT: Duration = Duration::from_secs(10);
const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
/// The role that creates, overwrites and uploads objects in parts. No narrower
/// predefined role may overwrite; it also reads and deletes, and the boundary
/// keeps all of that inside the directory.
const ROLE: &str = "inRole:roles/storage.objectUser";
/// The metadata server hands out a new token from 5 minutes before the end of
/// the old one, and a narrowed token cannot outlive its source.
const SOURCE_REFRESH_BEFORE_EXPIRY: Duration = Duration::from_secs(5 * 60);
/// A token that would end sooner than this is not handed out.
const MIN_LIFETIME: Duration = Duration::from_secs(60);

/// Narrows the workload's own access token to one directory of a bucket with a
/// Credential Access Boundary. The workload's service account needs the access
/// it hands out, and the bucket needs uniform bucket-level access.
pub struct ObjectTokens {
    http: Client,
    bucket: String,
    source: MetadataToken,
    sts_url: String,
}

#[derive(Deserialize)]
struct ExchangeResponse {
    access_token: String,
    /// Absent when the source token is not a service account's.
    expires_in: Option<u64>,
}

impl ObjectTokens {
    pub fn new(http: Client, bucket: String) -> Self {
        let source = MetadataToken::refreshing(
            http.clone(),
            METADATA_TOKEN_URL.to_string(),
            SOURCE_REFRESH_BEFORE_EXPIRY,
        );
        Self {
            http,
            bucket,
            source,
            sts_url: STS_URL.to_string(),
        }
    }

    /// Reads the source token from `metadata_url` and exchanges it at `sts_url`.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn with_urls(mut self, metadata_url: String, sts_url: String) -> Self {
        self.source = MetadataToken::refreshing(
            self.http.clone(),
            metadata_url,
            SOURCE_REFRESH_BEFORE_EXPIRY,
        );
        self.sts_url = sts_url;
        self
    }

    /// Fails for a `directory` that [`Self::token`] cannot narrow a token to:
    /// one with `%`, `+` or a control character.
    pub fn check(&self, directory: &str) -> Result<()> {
        access_boundary(&self.bucket, directory).map(drop)
    }

    /// A token for the objects of the bucket whose names start with
    /// `<directory>/`. `directory` is the object name as stored, without a
    /// trailing `/`. Fails outside Google Cloud, or when the token would end
    /// within a minute.
    pub async fn token(&self, directory: &str) -> Result<AccessToken> {
        let boundary = access_boundary(&self.bucket, directory)?.to_string();
        let source = self
            .source
            .access_token()
            .await
            .context("cannot read the access token of this workload")?;
        let response = self
            .http
            .post(&self.sts_url)
            .timeout(STS_TIMEOUT)
            .form(&[
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:token-exchange",
                ),
                ("subject_token_type", ACCESS_TOKEN_TYPE),
                ("requested_token_type", ACCESS_TOKEN_TYPE),
                ("subject_token", &source.value),
                ("options", &boundary),
            ])
            .send()
            .await
            .context("cannot reach the token exchange")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("the token exchange answered {status}: {body}");
        }
        let exchanged: ExchangeResponse = response
            .json()
            .await
            .context("the token exchange answered invalid JSON")?;
        let expires_in = exchanged
            .expires_in
            .map(Duration::from_secs)
            .unwrap_or(source.expires_in);
        ensure!(
            expires_in > MIN_LIFETIME,
            "the narrowed token expires in {} seconds",
            expires_in.as_secs()
        );
        Ok(AccessToken {
            value: exchanged.access_token,
            expires_in,
        })
    }
}

/// Google URL-decodes `resource.name` once before the condition runs, so a
/// condition never matches when `directory` holds `%XX` or `+`. Names below the
/// directory may hold them.
fn access_boundary(bucket: &str, directory: &str) -> Result<Value> {
    ensure!(
        !directory.contains(['%', '+']),
        "no storage token can be limited to {directory:?}: Cloud Storage conditions cannot match a name with `%` or `+`"
    );
    let prefix = format!("projects/_/buckets/{bucket}/objects/{directory}/");
    let expression = format!("resource.name.startsWith({})", cel_string(&prefix)?);
    Ok(json!({
        "accessBoundary": {
            "accessBoundaryRules": [{
                "availableResource": format!("//storage.googleapis.com/projects/_/buckets/{bucket}"),
                "availablePermissions": [ROLE],
                "availabilityCondition": { "expression": expression },
            }]
        }
    }))
}

/// `value` as a CEL string literal. Only `\` and `'` can end or change a
/// single-quoted literal; control characters are refused.
fn cel_string(value: &str) -> Result<String> {
    ensure!(
        !value.chars().any(char::is_control),
        "an object name with a control character"
    );
    Ok(format!(
        "'{}'",
        value.replace('\\', r"\\").replace('\'', r"\'")
    ))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{Exchange, FakeTokenExchange};

    fn scoped(expires_in: Option<u64>) -> Value {
        let mut answer = json!({ "access_token": "scoped-token", "token_type": "Bearer" });
        if let Some(expires_in) = expires_in {
            answer["expires_in"] = json!(expires_in);
        }
        answer
    }

    #[tokio::test]
    async fn exchanges_the_source_token_with_a_boundary_around_the_directory() {
        // Arrange
        let google = FakeTokenExchange::answering(3600, 200, scoped(Some(1800))).await;

        // Act
        let token = google
            .tokens("bucket")
            .token("prefix/anon/recordings/1-a")
            .await
            .unwrap();

        // Assert
        assert_eq!(token.value, "scoped-token");
        assert_eq!(token.expires_in, Duration::from_secs(1800));
        let Exchange {
            path,
            content_type,
            fields,
        } = google.exchanges().remove(0);
        assert_eq!(path, "/v1/token");
        assert_eq!(content_type, "application/x-www-form-urlencoded");
        let (options, others): (Vec<_>, Vec<_>) =
            fields.iter().partition(|(name, _)| name == "options");
        let others: Vec<(&str, &str)> = others
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            others,
            [
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:token-exchange"
                ),
                (
                    "subject_token_type",
                    "urn:ietf:params:oauth:token-type:access_token"
                ),
                (
                    "requested_token_type",
                    "urn:ietf:params:oauth:token-type:access_token"
                ),
                ("subject_token", "source-token"),
            ]
        );
        assert_eq!(
            serde_json::from_str::<Value>(&options[0].1).unwrap(),
            json!({ "accessBoundary": { "accessBoundaryRules": [{
                "availableResource": "//storage.googleapis.com/projects/_/buckets/bucket",
                "availablePermissions": ["inRole:roles/storage.objectUser"],
                "availabilityCondition": {
                    "expression": "resource.name.startsWith('projects/_/buckets/bucket/objects/prefix/anon/recordings/1-a/')"
                },
            }] } })
        );
    }

    #[tokio::test]
    async fn a_token_without_a_lifetime_lives_as_long_as_its_source() {
        // Arrange
        let google = FakeTokenExchange::answering(1000, 200, scoped(None)).await;

        // Act
        let token = google.tokens("bucket").token("a").await.unwrap();

        // Assert
        assert_eq!(token.expires_in, Duration::from_secs(1000));
    }

    #[tokio::test]
    async fn a_token_about_to_expire_is_not_handed_out() {
        for (source, answer) in [(3600, scoped(Some(60))), (30, scoped(None))] {
            // Arrange
            let google = FakeTokenExchange::answering(source, 200, answer).await;

            // Act
            let token = google.tokens("bucket").token("a").await;

            // Assert
            assert!(token.is_err(), "source {source}");
        }
    }

    #[tokio::test]
    async fn the_source_token_is_read_again_within_five_minutes_of_its_end() {
        for (source_expires_in, expected_reads) in [(3600, 1), (299, 2)] {
            // Arrange
            let google =
                FakeTokenExchange::answering(source_expires_in, 200, scoped(Some(3600))).await;
            let tokens = google.tokens("bucket");

            // Act
            tokens.token("a").await.unwrap();
            tokens.token("b").await.unwrap();

            // Assert
            assert_eq!(google.source_reads(), expected_reads, "{source_expires_in}");
        }
    }

    #[tokio::test]
    async fn a_refused_exchange_says_why() {
        // Arrange
        let refusal = json!({ "error": "invalid_request", "error_description": "bad options" });
        let google = FakeTokenExchange::answering(3600, 400, refusal).await;

        // Act
        let token = google.tokens("bucket").token("a").await;

        // Assert
        assert_eq!(
            format!("{:#}", token.err().unwrap()),
            r#"the token exchange answered 400 Bad Request: {"error":"invalid_request","error_description":"bad options"}"#
        );
    }

    #[test]
    fn a_directory_a_condition_cannot_match_is_refused() {
        for directory in ["a%5Cb/recordings/1", "a+b/recordings/1", "a\nb"] {
            // Act
            let boundary = access_boundary("bucket", directory);

            // Assert
            assert!(boundary.is_err(), "{directory:?}");
        }
    }

    /// What a CEL single-quoted literal of `\'` and `\\` escapes denotes, or
    /// `None` when a quote ends it early.
    fn read_literal(literal: &str) -> Option<String> {
        let mut characters = literal.strip_prefix('\'')?.strip_suffix('\'')?.chars();
        let mut value = String::new();
        while let Some(character) = characters.next() {
            match character {
                '\\' => value.push(characters.next()?),
                '\'' => return None,
                other => value.push(other),
            }
        }
        Some(value)
    }

    proptest! {
        #[test]
        fn a_cel_literal_denotes_its_value(value in r#"[a'\\%"/é ]{0,16}"#) {
            // Act
            let literal = cel_string(&value).unwrap();

            // Assert
            prop_assert_eq!(read_literal(&literal), Some(value));
        }
    }
}
