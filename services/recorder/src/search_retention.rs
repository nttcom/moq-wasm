use std::{sync::Arc, time::Duration};

use tokio::task::JoinHandle;

use crate::{search_index::SearchIndex, state_sync_task::now_ms};

const RETENTION_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const INITIAL_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// Deletes search passages older than the retention window at startup and
/// every 24 hours, retrying with exponential backoff from 1 minute to 1 hour
/// when a run fails.
pub(crate) struct SearchRetentionTask {
    handle: JoinHandle<()>,
}

impl SearchRetentionTask {
    pub(crate) fn run(search: Arc<SearchIndex>, retention_days: u64) -> Self {
        let handle = tokio::spawn(async move {
            let mut wait = Duration::ZERO;
            let mut retry_interval = INITIAL_RETRY_INTERVAL;
            loop {
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                let deleted_before_ms =
                    now_ms().saturating_sub(retention_days.saturating_mul(DAY_MS));
                wait = match search.forget_before(deleted_before_ms).await {
                    Ok(()) => {
                        tracing::info!(deleted_before_ms, "search retention run");
                        retry_interval = INITIAL_RETRY_INTERVAL;
                        RETENTION_INTERVAL
                    }
                    Err(error) => {
                        let retry_delay = retry_interval;
                        retry_interval = retry_interval.saturating_mul(2).min(MAX_RETRY_INTERVAL);
                        tracing::warn!(
                            error = format!("{error:#}"),
                            retry_delay_ms = retry_delay.as_millis() as u64,
                            "search retention failed"
                        );
                        retry_delay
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
        test_support::{FakeSearchServer, fake_search_server, search_index},
    };

    const RETENTION_DAYS: u64 = 30;

    // spawn_blocking inhibits paused-time auto-advance so I/O can settle without moving the clock.
    async fn settle_requests() {
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(100)))
            .await
            .unwrap();
    }

    // Waits in real time while the paused clock stays fixed.
    async fn wait_for_requests_paused(server: &FakeSearchServer, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while server.requests.lock().unwrap().len() < count {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {count} requests"
            );
            tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(5)))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn deletes_expired_passages_at_start_and_every_24_hours() {
        // Arrange
        tokio::time::pause();
        let server = fake_search_server(768).await;
        let search = Arc::new(search_index(&server));
        let before_ms = now_ms();

        // Act: the first run happens at startup
        let _task = SearchRetentionTask::run(Arc::clone(&search), RETENTION_DAYS);
        server.wait_for_requests(1).await;
        let after_ms = now_ms();

        // Assert: one delete with recorded_at < now - 30 days
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].uri,
            format!("/collections/{COLLECTION}/points/delete?wait=true")
        );
        assert_eq!(requests[0].body["filter"]["must"][0]["key"], "recorded_at");
        let cutoff = requests[0].body["filter"]["must"][0]["range"]["lt"]
            .as_u64()
            .unwrap();
        assert!(
            cutoff >= before_ms.saturating_sub(RETENTION_DAYS * DAY_MS)
                && cutoff <= after_ms.saturating_sub(RETENTION_DAYS * DAY_MS),
            "{cutoff}"
        );

        // Act / Assert: less than 24 h later it has not run again
        tokio::time::advance(RETENTION_INTERVAL - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(server.requests.lock().unwrap().len(), 1);

        // Act: the next 24 h runs again
        tokio::time::advance(Duration::from_secs(1)).await;
        server.wait_for_requests(2).await;

        // Assert
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].uri, requests[0].uri);
        let second_cutoff = requests[1].body["filter"]["must"][0]["range"]["lt"]
            .as_u64()
            .unwrap();
        assert!(second_cutoff >= cutoff, "{second_cutoff} < {cutoff}");
    }

    #[tokio::test]
    async fn consecutive_failures_back_off_from_one_minute_to_one_hour() {
        // Arrange
        tokio::time::pause();
        let server = fake_search_server(768).await;
        let failures = 8;
        server.fail_next_deletes(failures);
        let search = Arc::new(search_index(&server));
        let delays = [1, 2, 4, 8, 16, 32, 60, 60].map(|minutes| Duration::from_secs(minutes * 60));

        // Act: the startup run fails, then each consecutive failure waits longer, capped at 1 h
        let _task = SearchRetentionTask::run(Arc::clone(&search), RETENTION_DAYS);
        wait_for_requests_paused(&server, 1).await;
        settle_requests().await;
        for (index, delay) in delays.iter().enumerate() {
            tokio::time::advance(*delay - Duration::from_secs(1)).await;
            settle_requests().await;
            // Assert: it has not retried before the backoff elapses
            assert_eq!(server.requests.lock().unwrap().len(), index + 1);
            tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(2)).await;
            wait_for_requests_paused(&server, index + 2).await;
            settle_requests().await;
        }

        // Assert: every attempt repeated the delete request
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), failures + 1);
        for request in &requests[1..] {
            assert_eq!(request.method, "POST");
            assert_eq!(request.uri, requests[0].uri);
            assert!(
                request.body["filter"]["must"][0]["range"]["lt"]
                    .as_u64()
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn a_successful_run_resets_the_retry_backoff() {
        // Arrange: two failures back off 1 min then 2 min
        tokio::time::pause();
        let server = fake_search_server(768).await;
        server.fail_next_deletes(2);
        let search = Arc::new(search_index(&server));

        // Act: the startup run fails, two retries fail, then the third succeeds
        let _task = SearchRetentionTask::run(Arc::clone(&search), RETENTION_DAYS);
        wait_for_requests_paused(&server, 1).await;
        settle_requests().await;
        tokio::time::advance(Duration::from_secs(60) + Duration::from_millis(2)).await;
        wait_for_requests_paused(&server, 2).await;
        settle_requests().await;
        tokio::time::advance(Duration::from_secs(2 * 60) + Duration::from_millis(2)).await;
        wait_for_requests_paused(&server, 3).await;
        settle_requests().await;

        // Act: after a successful run, the next failure retries after 1 min again
        server.fail_next_deletes(1);
        tokio::time::advance(RETENTION_INTERVAL + Duration::from_millis(2)).await;
        wait_for_requests_paused(&server, 4).await;
        settle_requests().await;
        tokio::time::advance(Duration::from_secs(60) - Duration::from_secs(1)).await;
        settle_requests().await;
        // Assert: the reset backoff is 1 min, not the 4 min the prior failures would have reached
        assert_eq!(server.requests.lock().unwrap().len(), 4);
        tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(2)).await;
        wait_for_requests_paused(&server, 5).await;

        // Assert: the retry after the reset backoff repeats the delete request
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[4].method, "POST");
        assert_eq!(requests[4].uri, requests[0].uri);
        assert!(
            requests[4].body["filter"]["must"][0]["range"]["lt"]
                .as_u64()
                .is_some()
        );
    }
}
