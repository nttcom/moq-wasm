//! An expired `AUTH_RELAY_TOKEN` breaks no open session, only the next dial of
//! another relay, so the relay warns ahead of it.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::task::JoinHandle;

const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const WARN_BELOW_SECS: i64 = 30 * 24 * 60 * 60;

/// Negative once `expires_at`, in Unix seconds, has passed.
pub(crate) fn seconds_until(expires_at: u64, now: SystemTime) -> i64 {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(expires_at)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::try_from(now.as_secs()).unwrap_or(i64::MAX))
}

fn report(relay_id: &str, expires_at: u64, now: SystemTime) {
    let expires_in_secs = seconds_until(expires_at, now);
    if expires_in_secs <= 0 {
        tracing::error!(
            relay_id,
            expires_at,
            expires_in_secs,
            "AUTH_RELAY_TOKEN has expired; other relays refuse new connections from this relay"
        );
    } else if expires_in_secs < WARN_BELOW_SECS {
        tracing::warn!(
            relay_id,
            expires_at,
            expires_in_secs,
            "AUTH_RELAY_TOKEN expires soon"
        );
    }
}

/// The daily check, or the expiry when it comes first.
fn until_next_check(expires_at: u64, now: SystemTime) -> Duration {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(expires_at))
        .and_then(|expiry| expiry.duration_since(now).ok())
        .filter(|left| !left.is_zero())
        .map_or(CHECK_INTERVAL, |left| left.min(CHECK_INTERVAL))
}

/// Reports the expiry on the wall clock `now` at once, then daily and as it
/// passes.
async fn watch(relay_id: String, expires_at: u64, now: impl Fn() -> SystemTime) {
    loop {
        let checked_at = now();
        report(&relay_id, expires_at, checked_at);
        tokio::time::sleep(until_next_check(expires_at, checked_at)).await;
    }
}

pub(crate) struct RelayTokenExpiryTask {
    handle: JoinHandle<()>,
    expires_at: u64,
}

impl RelayTokenExpiryTask {
    /// Reports the expiry of `relay_token` now, then once a day and as it
    /// expires. `None`, with one warning, when the token has no readable `exp`.
    pub(crate) fn run(relay_id: String, relay_token: &str) -> Option<Self> {
        let Some(expires_at) = auth_token::decode_unverified_payload(relay_token)
            .and_then(|payload| payload.get("exp")?.as_u64())
        else {
            tracing::warn!(
                relay_id,
                "AUTH_RELAY_TOKEN has no readable expiry, so its expiry is not watched"
            );
            return None;
        };
        let handle = tokio::spawn(watch(relay_id, expires_at, SystemTime::now));
        Some(Self { handle, expires_at })
    }

    /// Unix seconds.
    pub(crate) fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

impl Drop for RelayTokenExpiryTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::modules::test_support::event_spans::EventSpans;

    const EXPIRED: &str =
        "AUTH_RELAY_TOKEN has expired; other relays refuse new connections from this relay";
    const EXPIRES_SOON: &str = "AUTH_RELAY_TOKEN expires soon";
    const DAY: u64 = 24 * 60 * 60;

    fn token_expiring_in(seconds: u64) -> String {
        let now = auth_token::unix_now();
        let claims = auth_token::Claims::issued(
            "RELAY".to_string(),
            Some(String::new()),
            Some(String::new()),
            now,
            Duration::from_secs(seconds),
        );
        auth_token::sign_token(&claims, "secret").unwrap()
    }

    fn capture() -> (EventSpans, impl Drop) {
        let events = EventSpans::default();
        let guard = telemetry_otlp::testing::set_default(
            tracing_subscriber::registry().with(events.clone()),
        );
        (events, guard)
    }

    #[test]
    fn an_expiry_under_30_days_away_warns_and_a_passed_one_is_an_error() {
        // Arrange
        let (events, _guard) = capture();
        let now = UNIX_EPOCH + Duration::from_secs(1_000 * DAY);

        // Act
        report("relay-a", 1_030 * DAY, now);
        report("relay-a", 1_030 * DAY - 1, now);
        report("relay-a", 1_000 * DAY, now);

        // Assert: 30 days left is not yet reported
        assert_eq!(events.warnings(), [EXPIRES_SOON]);
        assert_eq!(events.errors(), [EXPIRED]);
    }

    #[test]
    fn the_time_left_is_negative_after_the_expiry() {
        // Act / Assert
        assert_eq!(
            seconds_until(100, UNIX_EPOCH + Duration::from_secs(160)),
            -60
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_expiring_token_is_reported_at_startup_and_once_a_day() {
        // Arrange
        let (events, _guard) = capture();

        // Act
        let task = RelayTokenExpiryTask::run("relay-a".to_string(), &token_expiring_in(10 * DAY))
            .expect("the token has an expiry");
        tokio::time::sleep(CHECK_INTERVAL - Duration::from_secs(1)).await;
        let during_the_first_day = events.warnings().len();
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Assert
        assert_eq!(during_the_first_day, 1);
        assert_eq!(events.warnings(), [EXPIRES_SOON, EXPIRES_SOON]);
        drop(task);
    }

    #[tokio::test(start_paused = true)]
    async fn the_error_comes_as_the_token_expires_not_at_the_next_daily_check() {
        // Arrange: a wall clock that moves with tokio's paused one
        let (events, _guard) = capture();
        let (wall_start, start) = (SystemTime::now(), tokio::time::Instant::now());
        let expires_at = auth_token::unix_now() + 100;

        // Act
        let watching = tokio::spawn(watch("relay-a".to_string(), expires_at, move || {
            wall_start + start.elapsed()
        }));
        tokio::time::sleep(Duration::from_secs(99)).await;
        let before_the_expiry = events.errors().len();
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Assert
        watching.abort();
        assert_eq!(before_the_expiry, 0);
        assert_eq!(events.warnings(), [EXPIRES_SOON]);
        assert_eq!(events.errors(), [EXPIRED]);
    }

    #[test]
    fn the_next_check_is_a_day_away_unless_the_expiry_is_sooner() {
        // Arrange
        let now = UNIX_EPOCH + Duration::from_secs(1_000 * DAY);

        // Act / Assert: a passed or unrepresentable expiry waits the whole day
        for (expires_at, seconds) in [
            (1_000 * DAY + 60, 60),
            (1_001 * DAY, DAY),
            (1_100 * DAY, DAY),
            (1_000 * DAY, DAY),
            (0, DAY),
            (u64::MAX, DAY),
        ] {
            assert_eq!(
                until_next_check(expires_at, now),
                Duration::from_secs(seconds),
                "{expires_at}"
            );
        }
    }

    #[tokio::test]
    async fn a_token_without_a_readable_expiry_warns_once_and_is_not_watched() {
        // Arrange
        let (events, _guard) = capture();

        // Act
        let task = RelayTokenExpiryTask::run("relay-a".to_string(), "not-a-jwt");

        // Assert
        assert!(task.is_none());
        assert_eq!(
            events.warnings(),
            ["AUTH_RELAY_TOKEN has no readable expiry, so its expiry is not watched"]
        );
    }
}
