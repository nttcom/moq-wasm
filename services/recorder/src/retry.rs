use std::time::Duration;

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
    started: tokio::time::Instant,
    attempt: u32,
}

impl RetryBudget {
    pub(crate) fn new(policy: RetryPolicy) -> Self {
        Self {
            policy,
            started: tokio::time::Instant::now(),
            attempt: 1,
        }
    }

    /// Returns the failed attempt number and how long to wait, or `None` once
    /// the retry budget is spent.
    pub(crate) fn next(&mut self, retry_after: Option<u64>) -> Option<(u32, Duration)> {
        let remaining = self
            .policy
            .max_elapsed
            .saturating_sub(self.started.elapsed());
        let delay = self.policy.delay(self.attempt, retry_after, remaining)?;
        let attempt = self.attempt;
        self.attempt += 1;
        Some((attempt, delay))
    }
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
}
