use std::time::{Duration, Instant};

use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Mutex;

pub(crate) const METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
const METADATA_IDENTITY_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/identity";
const REFRESH_BEFORE_EXPIRY: Duration = Duration::from_secs(60);
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);

/// The OAuth access token of the service account a Google Cloud workload runs
/// as (Cloud Run, Compute Engine), read from the metadata server and kept until
/// a minute before it expires. Fails outside Google Cloud, where there is no
/// metadata server.
pub struct MetadataToken {
    http: Client,
    url: String,
    refresh_before_expiry: Duration,
    cached: Mutex<Option<CachedToken>>,
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

/// An OAuth access token and how long it is still valid. It has no `Debug`, so
/// that it cannot be logged by accident.
pub struct AccessToken {
    pub value: String,
    pub expires_in: Duration,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

impl MetadataToken {
    pub fn new(http: Client) -> Self {
        Self::refreshing(http, METADATA_TOKEN_URL.to_string(), REFRESH_BEFORE_EXPIRY)
    }

    /// Reads `url` and keeps a token until `refresh_before_expiry` of its end.
    pub(crate) fn refreshing(http: Client, url: String, refresh_before_expiry: Duration) -> Self {
        Self {
            http,
            url,
            refresh_before_expiry,
            cached: Mutex::new(None),
        }
    }

    pub async fn bearer_token(&self) -> anyhow::Result<String> {
        Ok(self.access_token().await?.value)
    }

    pub(crate) async fn access_token(&self) -> anyhow::Result<AccessToken> {
        let mut cached = self.cached.lock().await;
        if let Some(token) = cached.as_ref() {
            let expires_in = token.expires_at.saturating_duration_since(Instant::now());
            if expires_in > self.refresh_before_expiry {
                return Ok(AccessToken {
                    value: token.value.clone(),
                    expires_in,
                });
            }
        }
        let response: TokenResponse = self
            .http
            .get(&self.url)
            .timeout(METADATA_TIMEOUT)
            .header("Metadata-Flavor", "Google")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let expires_in = Duration::from_secs(response.expires_in);
        *cached = Some(CachedToken {
            value: response.access_token.clone(),
            expires_at: Instant::now() + expires_in,
        });
        Ok(AccessToken {
            value: response.access_token,
            expires_in,
        })
    }
}

/// A Google ID token of the workload's service account for `audience`, with
/// its email (`format=full`), which a service verifies to know the caller.
/// Read anew on every call. Fails outside Google Cloud.
pub async fn identity_token(http: &Client, audience: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse_with_params(
        METADATA_IDENTITY_URL,
        [("audience", audience), ("format", "full")],
    )?;
    Ok(http
        .get(url)
        .timeout(METADATA_TIMEOUT)
        .header("Metadata-Flavor", "Google")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?)
}
