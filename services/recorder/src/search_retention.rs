use std::{sync::Arc, time::Duration};

use tokio::{task::JoinHandle, time::MissedTickBehavior};

use crate::{search_index::SearchIndex, state_sync_task::now_ms};

const RETENTION_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// Deletes search passages older than the retention window at startup and
/// every 24 hours.
pub(crate) struct SearchRetentionTask {
    handle: JoinHandle<()>,
}

impl SearchRetentionTask {
    pub(crate) fn run(search: Arc<SearchIndex>, retention_days: u64) -> Self {
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(RETENTION_INTERVAL);
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let deleted_before_ms =
                    now_ms().saturating_sub(retention_days.saturating_mul(DAY_MS));
                match search.forget_before(deleted_before_ms).await {
                    Ok(()) => tracing::info!(deleted_before_ms, "search retention run"),
                    Err(error) => {
                        tracing::warn!(error = format!("{error:#}"), "search retention failed")
                    }
                }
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
        test_support::{fake_server, search_index},
    };

    const RETENTION_DAYS: u64 = 30;

    #[tokio::test]
    async fn deletes_expired_passages_at_start_and_every_24_hours() {
        // Arrange
        tokio::time::pause();
        let server = fake_server(768).await;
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

        // Act: less than 24 h later it has not run again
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
        assert!(
            requests[1].body["filter"]["must"][0]["range"]["lt"]
                .as_u64()
                .is_some()
        );
    }
}
