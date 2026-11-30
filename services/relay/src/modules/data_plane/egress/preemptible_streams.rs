use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::oneshot;

/// A stream's transport priority (higher is sent first), then its
/// registration order.
type StreamRank = (i32, u64);

/// The open subgroup streams a session's subscriptions with a DELIVERY
/// TIMEOUT send, by transport priority. Such a stream may stop before its
/// timeout (draft-14 §9.2.1.2), so an open of a higher priority that waits
/// for the subscriber's stream credit resets the lowest-priority one to free
/// its credit.
#[derive(Default)]
pub(crate) struct PreemptibleStreams {
    streams: std::sync::Mutex<BTreeMap<StreamRank, oneshot::Sender<()>>>,
    next_id: AtomicU64,
}

impl PreemptibleStreams {
    /// Lists a stream opened at `transport_priority` until the returned
    /// handle is dropped.
    pub(super) fn register(self: &Arc<Self>, transport_priority: i32) -> PreemptibleStream {
        let rank = (
            transport_priority,
            self.next_id.fetch_add(1, Ordering::Relaxed),
        );
        let (preempt_sender, preempt_receiver) = oneshot::channel();
        self.lock().insert(rank, preempt_sender);
        PreemptibleStream {
            streams: self.clone(),
            rank,
            preempt_receiver,
        }
    }

    /// Asks the lowest-priority listed stream below `transport_priority` to
    /// reset, and unlists it. False when there is none.
    pub(super) fn preempt_below(&self, transport_priority: i32) -> bool {
        let mut streams = self.lock();
        let Some(lowest) = streams.first_entry() else {
            return false;
        };
        if lowest.key().0 >= transport_priority {
            return false;
        }
        // A dropped handle unlists itself, so the receiver is alive.
        let _ = lowest.remove().send(());
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<StreamRank, oneshot::Sender<()>>> {
        self.streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub(super) struct PreemptibleStream {
    streams: Arc<PreemptibleStreams>,
    rank: StreamRank,
    preempt_receiver: oneshot::Receiver<()>,
}

impl PreemptibleStream {
    /// Resolves once a higher-priority open asked this stream to reset.
    pub(super) async fn preempted(&mut self) {
        if (&mut self.preempt_receiver).await.is_err() {
            // The sender lives in the list until it fires or this handle drops.
            std::future::pending().await
        }
    }
}

impl Drop for PreemptibleStream {
    fn drop(&mut self) {
        self.streams.lock().remove(&self.rank);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        pin::pin,
        task::{Context, Waker},
    };

    use proptest::prelude::*;

    use super::*;

    fn fired(stream: &mut PreemptibleStream) -> bool {
        pin!(stream.preempted())
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    }

    #[test]
    fn a_higher_priority_open_preempts_the_lowest_priority_stream() {
        // Arrange
        let streams = Arc::new(PreemptibleStreams::default());
        let mut lowest = streams.register(-200);
        let mut middle = streams.register(-128);
        // Act
        let preempted = streams.preempt_below(-64);
        // Assert
        assert!(preempted);
        assert!(fired(&mut lowest));
        assert!(!fired(&mut middle));
    }

    #[test]
    fn an_open_does_not_preempt_a_stream_of_its_own_priority() {
        // Arrange
        let streams = Arc::new(PreemptibleStreams::default());
        let mut same = streams.register(-64);
        // Act
        let preempted = streams.preempt_below(-64);
        // Assert
        assert!(!preempted);
        assert!(!fired(&mut same));
    }

    #[derive(Debug, Clone)]
    enum Step {
        Register(i32),
        Drop(usize),
        PreemptBelow(i32),
    }

    fn priority() -> impl Strategy<Value = i32> {
        // Few priorities, so ties are common; the extremes are real priorities.
        prop_oneof![Just(i32::MIN), Just(i32::MAX), -3..=3i32]
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            priority().prop_map(Step::Register),
            any::<usize>().prop_map(Step::Drop),
            priority().prop_map(Step::PreemptBelow),
        ]
    }

    proptest! {
        /// Model: a set of (priority, registration) of listed streams;
        /// `preempt_below(p)` preempts its first element when that is below
        /// `p`, and nothing else.
        #[test]
        fn preempts_exactly_the_lowest_listed_stream_below(steps in prop::collection::vec(step(), 0..60)) {
            let streams = Arc::new(PreemptibleStreams::default());
            let mut model = BTreeSet::new();
            let mut handles: Vec<((i32, usize), PreemptibleStream)> = Vec::new();
            for (order, step) in steps.into_iter().enumerate() {
                match step {
                    Step::Register(priority) => {
                        model.insert((priority, order));
                        handles.push(((priority, order), streams.register(priority)));
                    }
                    Step::Drop(index) if !handles.is_empty() => {
                        let (key, _) = handles.remove(index % handles.len());
                        model.remove(&key);
                    }
                    Step::Drop(_) => {}
                    Step::PreemptBelow(priority) => {
                        let expected = model.first().copied().filter(|key| key.0 < priority);
                        prop_assert_eq!(streams.preempt_below(priority), expected.is_some());
                        if let Some(key) = expected {
                            model.remove(&key);
                        }
                        for (key, handle) in &mut handles {
                            prop_assert_eq!(fired(handle), Some(*key) == expected);
                        }
                        handles.retain(|(key, _)| Some(*key) != expected);
                    }
                }
            }
        }
    }
}
