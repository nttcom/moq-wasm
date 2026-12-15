use std::sync::Arc;

use tokio::{task::JoinHandle, time::MissedTickBehavior};

use crate::{config::CacheConfig, modules::data_plane::cache::store::TrackCacheStore};

pub(crate) struct EvictionJob {
    join_handle: JoinHandle<()>,
}

impl EvictionJob {
    pub(crate) fn run(cache_store: Arc<TrackCacheStore>, config: CacheConfig) -> Self {
        let join_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(config.evict_interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                cache_store.evict(config.ttl);
            }
        });
        Self { join_handle }
    }
}

impl Drop for EvictionJob {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use crate::{
        config::CacheConfig,
        modules::{
            data_plane::cache::store::TrackCacheStore,
            domain::track_key::TrackKey,
            test_support::{ns, relay_harness::fixtures::cached_object::insert_closed_group},
        },
    };

    use super::EvictionJob;

    #[tokio::test(start_paused = true)]
    async fn dropping_the_job_stops_eviction() {
        // Arrange
        let store = Arc::new(TrackCacheStore::new());
        let config = CacheConfig {
            ttl: Duration::from_secs(1),
            evict_interval: Duration::from_secs(1),
            ..CacheConfig::default()
        };
        let job = EvictionJob::run(store.clone(), config);
        let live_key = TrackKey::new(ns("ns"), "live");
        insert_closed_group(&store.get_or_create(&live_key), 0, &[0]);

        // Act / Assert: the running job evicts the track
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        assert!(store.get(&live_key).is_none());

        // Arrange: a fresh track after the job is dropped
        drop(job);
        let kept_key = TrackKey::new(ns("ns"), "kept");
        insert_closed_group(&store.get_or_create(&kept_key), 0, &[0]);

        // Act / Assert: no eviction runs without the job
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(store.get(&kept_key).is_some());
    }
}
