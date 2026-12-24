use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use reqwest::StatusCode;

const RETRY_INITIAL_DELAY: Duration = Duration::from_secs(2);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
const RETRY_MAX_ELAPSED: Duration = Duration::from_secs(5 * 60);

/// Backoff settings for requests to a cold-starting or overloaded service.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryPolicy {
    pub(crate) initial_delay: Duration,
    pub(crate) max_delay: Duration,
    pub(crate) max_elapsed: Duration,
}

impl RetryPolicy {
    pub(crate) const STANDARD: Self = Self {
        initial_delay: RETRY_INITIAL_DELAY,
        max_delay: RETRY_MAX_DELAY,
        max_elapsed: RETRY_MAX_ELAPSED,
    };

    pub(crate) const NONE: Self = Self {
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        max_elapsed: Duration::ZERO,
    };

    pub(crate) fn delay(
        &self,
        attempt: u32,
        retry_after: Option<u64>,
        remaining: Duration,
    ) -> Option<Duration> {
        if remaining.is_zero() {
            return None;
        }
        let exponential = self
            .initial_delay
            .saturating_mul(1u32 << attempt.saturating_sub(1).min(u32::BITS - 1));
        let delay = retry_after
            .map(|seconds| Duration::from_secs(seconds.max(1)))
            .unwrap_or(exponential)
            .min(self.max_delay)
            .min(remaining);
        Some(delay)
    }
}

/// Tracks attempts and elapsed time for one retried request.
pub(crate) struct RetryBudget {
    policy: RetryPolicy,
    started: Option<tokio::time::Instant>,
    attempt: u32,
}

impl RetryBudget {
    pub(crate) fn new(policy: RetryPolicy) -> Self {
        Self {
            policy,
            started: None,
            attempt: 1,
        }
    }

    /// Returns the failed attempt number and how long to wait, or `None` once
    /// the retry budget is spent. The budget starts at the first failure.
    pub(crate) fn next(&mut self, retry_after: Option<u64>) -> Option<(u32, Duration)> {
        let started = *self.started.get_or_insert_with(tokio::time::Instant::now);
        let remaining = self.policy.max_elapsed.saturating_sub(started.elapsed());
        let delay = self.policy.delay(self.attempt, retry_after, remaining)?;
        let attempt = self.attempt;
        self.attempt += 1;
        Some((attempt, delay))
    }
}

/// Whether a failed request can be retried: a timeout, refused connection,
/// reset, or another error before an answer arrived.
fn retryable(error: &reqwest::Error) -> bool {
    error.is_request()
}

/// Fetches a Google ID token for `audience`, retrying failures under `policy`.
pub(crate) async fn fetch_identity_token(
    http: &reqwest::Client,
    audience: &str,
    policy: RetryPolicy,
) -> Result<String> {
    let mut retry = RetryBudget::new(policy);
    loop {
        match google_cloud::identity_token(http, audience).await {
            Ok(token) => return Ok(token),
            Err(error) => {
                let Some((attempt, delay)) = retry.next(None) else {
                    return Err(error);
                };
                tracing::warn!(
                    error = %format!("{error:#}"),
                    retry_delay_ms = delay_ms(delay),
                    attempt,
                    "retrying the ID token fetch"
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// The statuses of a service too busy to answer now: 429 and 503.
pub(crate) fn busy(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    )
}

/// Sends a request built by `build` and returns its successful body. Retries
/// retryable connection failures, body read failures, and responses whose
/// status `retried` accepts under `policy`.
pub(crate) async fn send_with_retry<F, Fut>(
    policy: RetryPolicy,
    retried: fn(StatusCode) -> bool,
    service: &str,
    url: &str,
    mut build: F,
) -> Result<Bytes>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::RequestBuilder>>,
{
    let mut retry = RetryBudget::new(policy);
    loop {
        let request = build().await?;
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                if retryable(&error) && wait_to_retry(&mut retry, service, &error).await {
                    continue;
                }
                return Err(error)
                    .with_context(|| format!("cannot reach the {service} service at {url}"));
            }
        };
        let status = response.status();
        if status.is_success() {
            return match response.bytes().await {
                Ok(bytes) => Ok(bytes),
                Err(error) => {
                    if wait_to_retry(&mut retry, service, &error).await {
                        continue;
                    }
                    Err(error)
                        .with_context(|| format!("cannot read the {service} response from {url}"))
                }
            };
        }
        let retry_after = retry_after_seconds(&response);
        let body = response.text().await.unwrap_or_default();
        if !retried(status) || !wait_after_status(&mut retry, service, status, retry_after).await {
            bail!("{service} service answered {status} at {url}: {body}");
        }
    }
}

/// Waits before the next attempt after `error`, or returns `false` once the
/// retry budget is spent.
pub(crate) async fn wait_to_retry(
    retry: &mut RetryBudget,
    service: &str,
    error: &reqwest::Error,
) -> bool {
    let Some((attempt, delay)) = retry.next(None) else {
        return false;
    };
    tracing::warn!(
        service,
        error = %format!("{error:#}"),
        retry_delay_ms = delay_ms(delay),
        attempt,
        "retrying request"
    );
    tokio::time::sleep(delay).await;
    true
}

async fn wait_after_status(
    retry: &mut RetryBudget,
    service: &str,
    status: StatusCode,
    retry_after: Option<u64>,
) -> bool {
    let Some((attempt, delay)) = retry.next(retry_after) else {
        return false;
    };
    tracing::warn!(
        service,
        http_status = status.as_u16(),
        retry_delay_ms = delay_ms(delay),
        attempt,
        "retrying request"
    );
    tokio::time::sleep(delay).await;
    true
}

pub(crate) fn retry_after_seconds(response: &reqwest::Response) -> Option<u64> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

pub(crate) fn delay_ms(delay: Duration) -> u64 {
    u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delays_double_up_to_the_cap() {
        // Act
        let delays: Vec<Duration> = (1..=7)
            .map(|attempt| {
                RetryPolicy::STANDARD
                    .delay(attempt, None, Duration::from_secs(300))
                    .unwrap()
            })
            .collect();

        // Assert
        assert_eq!(delays, [2, 4, 8, 16, 32, 60, 60].map(Duration::from_secs));
        assert_eq!(
            RetryPolicy::STANDARD.delay(1, Some(7), Duration::from_secs(300)),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            RetryPolicy::STANDARD.delay(1, Some(120), Duration::from_secs(300)),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            RetryPolicy::STANDARD.delay(5, None, Duration::from_secs(5)),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            RetryPolicy::STANDARD.delay(1, Some(0), Duration::from_secs(300)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(RetryPolicy::STANDARD.delay(1, None, Duration::ZERO), None);
    }

    #[tokio::test(start_paused = true)]
    async fn budget_starts_at_the_first_failure() {
        // Arrange
        let mut budget = RetryBudget::new(RetryPolicy::STANDARD);
        let mut disabled = RetryBudget::new(RetryPolicy::NONE);
        tokio::time::advance(Duration::from_secs(6 * 60)).await;

        // Act
        let first = budget.next(None);
        let none = disabled.next(None);

        // Assert: six minutes before the first failure do not spend the budget
        assert_eq!(first, Some((1, Duration::from_secs(2))));
        assert_eq!(none, None);
    }
}
