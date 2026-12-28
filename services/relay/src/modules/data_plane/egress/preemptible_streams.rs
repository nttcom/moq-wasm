use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::oneshot;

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

    pub(super) fn preempt_below(&self, transport_priority: i32) -> bool {
        let mut streams = self.lock();
        let Some(lowest) = streams.first_entry() else {
            return false;
        };
        if lowest.key().0 >= transport_priority {
            return false;
        }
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
    pub(super) async fn preempted(&mut self) {
        if (&mut self.preempt_receiver).await.is_err() {
            std::future::pending().await
        }
    }

    /// A preemption already sent stays in effect.
    pub(super) fn set_priority(&mut self, transport_priority: i32) {
        let mut streams = self.streams.lock();
        if let Some(preempt_sender) = streams.remove(&self.rank) {
            self.rank.0 = transport_priority;
            streams.insert(self.rank, preempt_sender);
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

    #[test]
    fn a_stream_already_preempted_stays_preempted_when_its_priority_changes() {
        // Arrange
        let streams = Arc::new(PreemptibleStreams::default());
        let mut stream = streams.register(-200);
        streams.preempt_below(-64);
        // Act
        stream.set_priority(0);
        // Assert
        assert!(fired(&mut stream));
        assert!(!streams.preempt_below(i32::MAX));
    }

    #[derive(Debug, Clone)]
    enum Step {
        Register(i32),
        Drop(usize),
        SetPriority(usize, i32),
        PreemptBelow(i32),
    }

    fn priority() -> impl Strategy<Value = i32> {
        prop_oneof![Just(i32::MIN), Just(i32::MAX), -3..=3i32]
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            priority().prop_map(Step::Register),
            any::<usize>().prop_map(Step::Drop),
            (any::<usize>(), priority())
                .prop_map(|(index, priority)| Step::SetPriority(index, priority)),
            priority().prop_map(Step::PreemptBelow),
        ]
    }

    proptest! {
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
                    Step::SetPriority(index, priority) if !handles.is_empty() => {
                        let index = index % handles.len();
                        let (key, handle) = &mut handles[index];
                        model.remove(key);
                        key.0 = priority;
                        model.insert(*key);
                        handle.set_priority(priority);
                    }
                    Step::Drop(_) | Step::SetPriority(..) => {}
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
