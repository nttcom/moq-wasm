use std::{sync::Arc, time::Duration};

use tokio::task::JoinHandle;

use crate::{retry::RetryPolicy, search_index::SearchIndex, state_sync_task::now_ms};

const RETENTION_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const INITIAL_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RETENTION_RETRY: RetryPolicy = RetryPolicy {
    initial_delay: INITIAL_RETRY_INTERVAL,
    max_delay: MAX_RETRY_INTERVAL,
    max_elapsed: Duration::MAX,
};

/// Deletes search passages older than the retention window at startup and
/// every 24 hours, retrying with exponential backoff from 1 minute to 1 hour
/// when a run fails.
pub(crate) struct SearchRetentionTask {
    handle: JoinHandle<()>,
}

fn retry_delay(attempt: u32) -> Duration {
    RETENTION_RETRY
        .delay(attempt, None, Duration::MAX)
        .expect("an unbounded retry always has a delay")
}

impl SearchRetentionTask {
    pub(crate) fn run(search: Arc<SearchIndex>, retention_days: u64) -> Self {
        let handle = tokio::spawn(async move {
            let mut wait = Duration::ZERO;
            let mut attempt = 1u32;
            loop {
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                let deleted_before_ms =
                    now_ms().saturating_sub(retention_days.saturating_mul(DAY_MS));
                wait = match search.forget_before(deleted_before_ms).await {
                    Ok(()) => {
                        tracing::info!(deleted_before_ms, "search retention run");
                        attempt = 1;
                        RETENTION_INTERVAL
                    }
                    Err(error) => {
                        let delay = retry_delay(attempt);
                        attempt = attempt.saturating_add(1);
                        tracing::warn!(
                            error = format!("{error:#}"),
                            retry_delay_ms = delay.as_millis() as u64,
                            "search retention failed"
                        );
                        delay
                    }
                };
            }
        });
        Self { handle }
    }
}

impl Drop for SearchRetentionTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        search_index::COLLECTION,
        test_support::{fake_search_server, search_index},
    };

    const RETENTION_DAYS: u64 = 30;

    fn minutes(minutes: u64) -> Duration {
        Duration::from_secs(minutes * 60)
    }

    #[test]
    fn consecutive_failures_back_off_from_one_minute_to_one_hour() {
        // Arrange
        let expected = [1, 2, 4, 8, 16, 32, 60, 60].map(minutes);

        // Act
        let delays = std::array::from_fn::<_, 8, _>(|index| retry_delay(index as u32 + 1));

        // Assert
        assert_eq!(delays, expected);
    }

    #[test]
    fn the_first_retry_waits_one_minute() {
        // Act / Assert
        assert_eq!(retry_delay(1), minutes(1));
    }

    #[tokio::test]
    async fn a_successful_run_resets_the_retry_backoff() {
        // Arrange: the first run fails and its retry succeeds
        tokio::time::pause();
        let server = fake_search_server(768).await;
        server.fail_next_deletes(1);
        let search = Arc::new(search_index(&server));
        let _task = SearchRetentionTask::run(Arc::clone(&search), RETENTION_DAYS);
        server.wait_for_requests(2).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        server.fail_next_deletes(1);

        // Act: the next daily run fails and its retry must wait one minute again
        tokio::time::advance(RETENTION_INTERVAL).await;
        server.wait_for_requests(3).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let retried = tokio::time::timeout(minutes(1) + Duration::from_secs(1), async {
            server.wait_for_requests(4).await;
        })
        .await;

        // Assert
        assert!(retried.is_ok());
    }

    #[tokio::test]
    async fn a_failed_run_is_retried() {
        // Arrange
        tokio::time::pause();
        let server = fake_search_server(768).await;
        server.fail_next_deletes(1);
        let search = Arc::new(search_index(&server));

        // Act: the startup run fails and the retry succeeds
        let _task = SearchRetentionTask::run(Arc::clone(&search), RETENTION_DAYS);
        server.wait_for_requests(2).await;

        // Assert: the retry repeated the delete request
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].uri,
            format!("/collections/{COLLECTION}/points/delete?wait=true")
        );
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].uri, requests[0].uri);
        assert!(
            requests[1].body["filter"]["must"][0]["range"]["lt"]
                .as_u64()
                .is_some()
        );
    }
}
