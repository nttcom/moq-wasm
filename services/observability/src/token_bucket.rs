use tokio::time::Instant;

pub(crate) struct TokenBucket {
    burst: f64,
    refill_per_second: f64,
    tokens: f64,
    refilled_at: Instant,
}

impl TokenBucket {
    pub(crate) fn new(burst: f64, refill_per_second: f64) -> Self {
        Self {
            burst,
            refill_per_second,
            tokens: burst,
            refilled_at: Instant::now(),
        }
    }

    pub(crate) fn try_take(&mut self) -> bool {
        self.refill();
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }

    pub(crate) fn is_full(&mut self) -> bool {
        self.refill();
        self.tokens >= self.burst
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.refilled_at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_second).min(self.burst);
        self.refilled_at = now;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;
    use tokio::time;

    use super::TokenBucket;

    #[tokio::test(start_paused = true)]
    async fn an_empty_bucket_refills_up_to_its_burst() {
        // Arrange
        let mut bucket = TokenBucket::new(2.0, 10.0);
        assert!(bucket.try_take());
        assert!(bucket.try_take());

        // Act / Assert
        assert!(!bucket.try_take());

        // Act
        time::advance(Duration::from_secs(60)).await;

        // Assert: the wait refills the burst and no more
        assert!(bucket.try_take());
        assert!(bucket.try_take());
        assert!(!bucket.try_take());
    }

    #[derive(Debug, Clone)]
    enum Step {
        // Eighths of a second and whole rates keep the bucket's f64 arithmetic exact.
        Wait(u64),
        Take,
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0..=24_u64).prop_map(Step::Wait),
            Just(Step::Wait(8 * 86_400)),
            Just(Step::Take),
            Just(Step::Take),
            Just(Step::Take),
        ]
    }

    proptest! {
        #[test]
        fn grants_match_a_counter_of_eighth_tokens(
            burst in 1..=20_u64,
            rate in 0..=10_u64,
            steps in prop::collection::vec(step(), 0..100),
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(async {
                // Arrange
                let mut bucket = TokenBucket::new(burst as f64, rate as f64);
                let mut eighths = burst * 8;

                // Act / Assert
                for step in steps {
                    match step {
                        Step::Wait(wait) => {
                            time::advance(Duration::from_millis(wait * 125)).await;
                            eighths = (eighths + wait * rate).min(burst * 8);
                        }
                        Step::Take => {
                            let expected = eighths >= 8;
                            prop_assert_eq!(bucket.try_take(), expected);
                            if expected {
                                eighths -= 8;
                            }
                        }
                    }
                    prop_assert_eq!(bucket.is_full(), eighths == burst * 8);
                }
                Ok(())
            })?;
        }
    }
}
