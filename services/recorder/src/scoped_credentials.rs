//! The `gs://` credentials of `recorder bot`: the token `recorder serve` hands
//! out for its recording, cached and refreshed. The bot's own account is never
//! used.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::{FutureExt, future::BoxFuture};
use object_store::{CredentialProvider, gcp::GcpCredential};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

use crate::{
    recording_api::{OwnRecording, StorageToken},
    retry::RetryPolicy,
    state_sync_task::now_ms,
};

/// A token is refreshed this long before it expires, or halfway through a
/// lifetime shorter than twice this.
const REFRESH_BEFORE_EXPIRY: Duration = Duration::from_secs(5 * 60);
/// Between two tries to refresh a token.
const REFRESH_RETRY_INTERVAL: Duration = Duration::from_secs(10);
/// A token this close to its end may expire before a request arrives.
const UNUSABLE_BEFORE_EXPIRY: Duration = Duration::from_secs(30);
/// How long an upload waits for a token after the last one became unusable, so
/// that the uploads at the end of a recording get through an outage of the
/// recording API this long. All uploads share it. It fits, with the finish's 4
/// minutes, in the 15 minutes a bot's Job has after its longest recording.
const NO_TOKEN_WAIT: Duration = Duration::from_secs(10 * 60);

type Fetch = Box<dyn Fn() -> BoxFuture<'static, Result<StorageToken>> + Send + Sync>;

pub(crate) struct ScopedCredentials {
    token: watch::Receiver<CachedToken>,
    refresh_task: JoinHandle<()>,
}

struct CachedToken {
    credential: Arc<GcpCredential>,
    refresh_at: Instant,
    unusable_at: Instant,
}

impl CachedToken {
    fn new(token: StorageToken) -> Self {
        let now = Instant::now();
        let lifetime = Duration::from_millis(token.expires_at_ms.saturating_sub(now_ms()));
        Self {
            credential: Arc::new(GcpCredential {
                bearer: token.access_token,
            }),
            refresh_at: now + (lifetime - REFRESH_BEFORE_EXPIRY.min(lifetime / 2)),
            unusable_at: now + lifetime.saturating_sub(UNUSABLE_BEFORE_EXPIRY),
        }
    }
}

impl ScopedCredentials {
    /// Keeps a token of `recording` on hand until dropped, even while nothing
    /// is uploaded. `first` is one already fetched.
    pub(crate) fn run(recording: Arc<OwnRecording>, first: StorageToken) -> Self {
        let fetch = move || {
            let recording = Arc::clone(&recording);
            async move { recording.storage_token(RetryPolicy::NONE).await }.boxed()
        };
        Self::fetching(Box::new(fetch), first)
    }

    fn fetching(fetch: Fetch, first: StorageToken) -> Self {
        let (sender, token) = watch::channel(CachedToken::new(first));
        Self {
            token,
            refresh_task: tokio::spawn(refresh(fetch, sender)),
        }
    }

    /// The token on hand, or the next one while that is unusable, for up to
    /// [`NO_TOKEN_WAIT`] after its end.
    async fn token(&self) -> Result<Arc<GcpCredential>> {
        let mut tokens = self.token.clone();
        let give_up_at = tokens.borrow().unusable_at + NO_TOKEN_WAIT;
        let usable = tokens.wait_for(|token| Instant::now() < token.unusable_at);
        let token = tokio::time::timeout_at(give_up_at, usable)
            .await
            .context("the recording API has handed out no storage token in time")?
            .context("the storage token refresh stopped")?;
        Ok(Arc::clone(&token.credential))
    }
}

/// Replaces the token whenever it is due, trying again until there is one.
async fn refresh(fetch: Fetch, tokens: watch::Sender<CachedToken>) {
    let mut refresh_at = tokens.borrow().refresh_at;
    loop {
        tokio::time::sleep_until(refresh_at).await;
        match fetch().await {
            Ok(fetched) => {
                let token = CachedToken::new(fetched);
                refresh_at = token.refresh_at;
                tokens.send_replace(token);
            }
            Err(error) => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "cannot refresh the storage token"
                );
                refresh_at = Instant::now() + REFRESH_RETRY_INTERVAL;
            }
        }
    }
}

impl Drop for ScopedCredentials {
    fn drop(&mut self) {
        self.refresh_task.abort();
    }
}

/// Leaves out the token and the recording key.
impl std::fmt::Debug for ScopedCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScopedCredentials")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl CredentialProvider for ScopedCredentials {
    type Credential = GcpCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<GcpCredential>> {
        self.token()
            .await
            .map_err(|error| object_store::Error::Generic {
                store: "GCS",
                source: error.into(),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use anyhow::anyhow;

    use super::*;

    /// Hands out `token-1`, `token-2`, … each valid for `lifetime`, and fails
    /// while `failing`.
    #[derive(Clone, Default)]
    struct Api {
        failing: Arc<AtomicBool>,
        fetches: Arc<AtomicUsize>,
    }

    /// The credentials of a recording whose first token, `token-1`, is fetched.
    async fn api(lifetime: Duration) -> (Api, ScopedCredentials) {
        let api = Api::default();
        let server = api.clone();
        let fetch: Fetch = Box::new(move || {
            let server = server.clone();
            async move {
                let fetch = server.fetches.fetch_add(1, Ordering::SeqCst) + 1;
                if server.failing.load(Ordering::SeqCst) {
                    return Err(anyhow!("the recording API is restarting"));
                }
                Ok(StorageToken {
                    access_token: format!("token-{fetch}"),
                    expires_at_ms: now_ms() + lifetime.as_millis() as u64,
                })
            }
            .boxed()
        });
        let first = fetch().await.unwrap();
        (api, ScopedCredentials::fetching(fetch, first))
    }

    const fn minutes(minutes: u64) -> Duration {
        Duration::from_secs(60 * minutes)
    }

    async fn bearer(credentials: &ScopedCredentials) -> String {
        credentials.get_credential().await.unwrap().bearer.clone()
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_is_refreshed_before_it_expires_with_nothing_uploading() {
        for (lifetime, fresh_for, due_after) in [
            (minutes(60), minutes(54), minutes(56)),
            (minutes(8), minutes(3), minutes(5)),
            (minutes(2), Duration::from_secs(59), Duration::from_secs(61)),
        ] {
            // Arrange
            let (api, credentials) = api(lifetime).await;

            // Act
            tokio::time::sleep(fresh_for).await;
            let still_fresh = api.fetches.load(Ordering::SeqCst);
            tokio::time::sleep(due_after - fresh_for).await;
            let due = api.fetches.load(Ordering::SeqCst);

            // Assert
            assert_eq!([still_fresh, due], [1, 2], "{lifetime:?}");
            assert_eq!(bearer(&credentials).await, "token-2", "{lifetime:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_at_the_end_wait_out_an_api_outage_of_ten_minutes() {
        // Arrange: the API goes away as the token is due, its old one
        // expiring 5 minutes later
        let (api, credentials) = api(minutes(60)).await;
        api.failing.store(true, Ordering::SeqCst);
        tokio::time::sleep(minutes(61)).await;
        let back = Arc::clone(&api.failing);
        tokio::spawn(async move {
            tokio::time::sleep(minutes(8)).await;
            back.store(false, Ordering::SeqCst);
        });

        // Act
        let token = bearer(&credentials).await;

        // Assert
        assert_ne!(token, "token-1");
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_uploads_share_one_limit_and_a_later_token_serves_them_again() {
        // Arrange
        let (api, credentials) = api(minutes(60)).await;
        api.failing.store(true, Ordering::SeqCst);
        tokio::time::sleep(minutes(60)).await;
        let started = Instant::now();

        // Act
        let first = credentials.get_credential().await;
        let waited = started.elapsed();
        let second = credentials.get_credential().await;
        let waited_for_both = started.elapsed();
        api.failing.store(false, Ordering::SeqCst);
        tokio::time::sleep(REFRESH_RETRY_INTERVAL).await;
        let back = credentials.get_credential().await;

        // Assert
        assert!(first.is_err());
        assert!(second.is_err());
        assert!(waited > minutes(9));
        assert_eq!(waited_for_both, waited);
        assert!(back.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_credentials_stops_the_refresh() {
        // Arrange
        let (api, credentials) = api(minutes(60)).await;

        // Act
        drop(credentials);
        tokio::time::sleep(minutes(120)).await;

        // Assert
        assert_eq!(api.fetches.load(Ordering::SeqCst), 1);
    }
}
