use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::time::Instant;

/// A refused caller retrying costs one relay session per hold instead of one
/// per libsrt retry (every few tens of milliseconds). A fix that keeps the
/// stream ID, such as a namespace granted in the registry, waits at most as
/// long as a stream key change waits for the registry cache.
const REFUSAL_HOLD: Duration = Duration::from_secs(5);
/// Bounds the memory when many distinct stream IDs (512 bytes at most) are
/// refused at once; a refusal past it is not held.
const MAX_HELD: usize = 1_024;

/// The stream IDs of callers the relay refused in the last `REFUSAL_HOLD`.
/// Clones share them.
#[derive(Clone, Default)]
pub(super) struct RelayRefusals(Arc<Mutex<HashMap<String, Instant>>>);

impl RelayRefusals {
    /// A refusal during a hold, from a caller that started before it, keeps
    /// the hold's end.
    pub(super) fn hold(&self, stream_id: &str) {
        let now = Instant::now();
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.retain(|_, until| *until > now);
        if held.len() < MAX_HELD {
            held.entry(stream_id.to_owned())
                .or_insert(now + REFUSAL_HOLD);
        }
    }

    pub(super) fn holds(&self, stream_id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(stream_id)
            .is_some_and(|until| *until > Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM_ID: &str = "#!::r=anon/x,m=publish,s=jwt";

    #[tokio::test(start_paused = true)]
    async fn a_refused_stream_id_is_held_until_the_hold_ends() {
        // Arrange
        let refusals = RelayRefusals::default();

        // Act
        refusals.hold(STREAM_ID);
        let held = refusals.holds(STREAM_ID);
        let other_held = refusals.holds("#!::r=anon/y,m=publish");
        tokio::time::advance(REFUSAL_HOLD).await;
        let held_after = refusals.holds(STREAM_ID);

        // Assert
        assert!(held);
        assert!(!other_held);
        assert!(!held_after);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_during_a_hold_does_not_extend_it() {
        // Arrange
        let refusals = RelayRefusals::default();
        refusals.hold(STREAM_ID);
        tokio::time::advance(REFUSAL_HOLD - Duration::from_secs(1)).await;

        // Act
        refusals.hold(STREAM_ID);
        tokio::time::advance(Duration::from_secs(1)).await;
        let held_at_the_first_end = refusals.holds(STREAM_ID);
        refusals.hold(STREAM_ID);
        let held_again = refusals.holds(STREAM_ID);

        // Assert
        assert!(!held_at_the_first_end);
        assert!(held_again);
    }

    #[tokio::test(start_paused = true)]
    async fn held_stream_ids_are_bounded_and_expired_ones_make_room() {
        // Arrange
        let refusals = RelayRefusals::default();
        for index in 0..MAX_HELD {
            refusals.hold(&index.to_string());
        }

        // Act
        refusals.hold("past the bound");
        let past_the_bound = refusals.holds("past the bound");
        tokio::time::advance(REFUSAL_HOLD).await;
        refusals.hold("after the hold");
        let after_the_hold = refusals.holds("after the hold");

        // Assert
        assert!(!past_the_bound);
        assert!(after_the_hold);
    }
}
