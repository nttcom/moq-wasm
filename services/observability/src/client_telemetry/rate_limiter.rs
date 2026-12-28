use std::{collections::HashMap, net::IpAddr, time::Duration};

use http_server::client_network;
use tokio::time::Instant;

use crate::token_bucket::TokenBucket;

const BURST: f64 = 10.0;
const REFILL_PER_SECOND: f64 = 1.0;
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

pub(super) struct RateLimiter {
    state: std::sync::Mutex<State>,
}

struct State {
    buckets: HashMap<IpAddr, TokenBucket>,
    last_prune: Instant,
}

impl RateLimiter {
    pub(super) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(State {
                buckets: HashMap::new(),
                last_prune: Instant::now(),
            }),
        }
    }

    pub(super) fn allow(&self, address: IpAddr) -> bool {
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if now.duration_since(state.last_prune) >= PRUNE_INTERVAL {
            state.buckets.retain(|_, bucket| !bucket.is_full());
            state.last_prune = now;
        }
        state
            .buckets
            .entry(client_network(address))
            .or_insert_with(|| TokenBucket::new(BURST, REFILL_PER_SECOND))
            .try_take()
    }
}

#[cfg(test)]
mod tests {
    use std::{net::IpAddr, time::Duration};

    use tokio::time;

    use super::{BURST, RateLimiter};

    const CLIENT: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 7));
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 8));

    #[tokio::test(start_paused = true)]
    async fn an_address_past_its_burst_waits_for_the_refill() {
        // Arrange
        let limiter = RateLimiter::new();
        for _ in 0..BURST as usize {
            assert!(limiter.allow(CLIENT));
        }

        // Act / Assert
        assert!(!limiter.allow(CLIENT));
        assert!(limiter.allow(OTHER));

        // Act
        time::advance(Duration::from_secs(1)).await;

        // Assert
        assert!(limiter.allow(CLIENT));
        assert!(!limiter.allow(CLIENT));
    }

    #[tokio::test(start_paused = true)]
    async fn addresses_of_one_ipv6_network_share_a_bucket() {
        // Arrange
        let limiter = RateLimiter::new();
        for _ in 0..BURST as usize {
            assert!(limiter.allow("2001:db8:1:2::1".parse().unwrap()));
        }

        // Act / Assert
        assert!(!limiter.allow("2001:db8:1:2:ffff::2".parse().unwrap()));
    }
}
