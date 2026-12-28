use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::{oneshot, watch};

type StreamRank = (i32, u64);

struct ListedStream {
    current_priority: Box<dyn Fn() -> i32 + Send>,
    preempt_sender: oneshot::Sender<()>,
}

/// The open subgroup streams a session's subscriptions with a DELIVERY
/// TIMEOUT send, by transport priority. Such a stream may stop before its
/// timeout (draft-14 §9.2.1.2), so an open of a higher priority that waits
/// for the subscriber's stream credit resets the lowest-priority one to free
/// its credit.
#[derive(Default)]
pub(crate) struct PreemptibleStreams {
    streams: std::sync::Mutex<BTreeMap<StreamRank, ListedStream>>,
    next_id: AtomicU64,
    ranks_changed: watch::Sender<()>,
}

impl PreemptibleStreams {
    pub(super) fn register(
        self: &Arc<Self>,
        current_priority: impl Fn() -> i32 + Send + 'static,
    ) -> PreemptibleStream {
        let rank = (
            current_priority(),
            self.next_id.fetch_add(1, Ordering::Relaxed),
        );
        let (preempt_sender, preempt_receiver) = oneshot::channel();
        let listed = ListedStream {
            current_priority: Box::new(current_priority),
            preempt_sender,
        };
        self.lock().insert(rank, listed);
        self.ranks_changed.send_replace(());
        PreemptibleStream {
            streams: self.clone(),
            rank,
            preempt_receiver,
        }
    }

    pub(super) fn ranks_changed(&self) -> watch::Receiver<()> {
        self.ranks_changed.subscribe()
    }

    /// Streams are listed by the priority their tasks last followed, so the
    /// pick reads the current ones. It reads them all only once some stream is
    /// below, so a waiting open does so once, not on every change.
    pub(super) fn preempt_below(&self, transport_priority: i32) -> bool {
        let mut streams = self.lock();
        let any_below = streams
            .iter()
            .take_while(|(rank, _)| rank.0 < transport_priority)
            .any(|(_, listed)| (listed.current_priority)() < transport_priority);
        if !any_below {
            return false;
        }
        let lowest = streams
            .iter()
            .map(|(rank, listed)| ((listed.current_priority)(), *rank))
            .min()
            .filter(|(current, _)| *current < transport_priority);
        let Some(listed) = lowest.and_then(|(_, rank)| streams.remove(&rank)) else {
            return false;
        };
        let _ = listed.preempt_sender.send(());
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<StreamRank, ListedStream>> {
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
        let Some(listed) = streams.remove(&self.rank) else {
            return;
        };
        self.rank.0 = transport_priority;
        streams.insert(self.rank, listed);
        drop(streams);
        self.streams.ranks_changed.send_replace(());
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
        sync::atomic::AtomicI32,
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
        let mut lowest = streams.register(|| -200);
        let mut middle = streams.register(|| -128);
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
        let mut same = streams.register(|| -64);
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
        let mut stream = streams.register(|| -200);
        streams.preempt_below(-64);
        // Act
        stream.set_priority(0);
        // Assert
        assert!(fired(&mut stream));
        assert!(!streams.preempt_below(i32::MAX));
    }

    #[test]
    fn a_stream_that_rose_before_its_task_followed_is_passed_over() {
        // Arrange
        let streams = Arc::new(PreemptibleStreams::default());
        let priority = Arc::new(AtomicI32::new(-200));
        let current = priority.clone();
        let mut risen = streams.register(move || current.load(Ordering::Relaxed));
        let mut low = streams.register(|| -128);
        priority.store(0, Ordering::Relaxed);
        // Act
        let preempted = streams.preempt_below(-64);
        // Assert
        assert!(preempted);
        assert!(!fired(&mut risen));
        assert!(fired(&mut low));
    }

    #[test]
    fn a_stream_that_fell_lowest_before_its_task_followed_is_the_one_preempted() {
        // Arrange
        let streams = Arc::new(PreemptibleStreams::default());
        let priority = Arc::new(AtomicI32::new(0));
        let current = priority.clone();
        let mut fallen = streams.register(move || current.load(Ordering::Relaxed));
        let mut low = streams.register(|| -128);
        priority.store(-200, Ordering::Relaxed);
        // Act
        let preempted = streams.preempt_below(-64);
        // Assert
        assert!(preempted);
        assert!(fired(&mut fallen));
        assert!(!fired(&mut low));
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
            let mut handles = Vec::new();
            for (order, step) in steps.into_iter().enumerate() {
                match step {
                    Step::Register(priority) => {
                        model.insert((priority, order));
                        let current = Arc::new(AtomicI32::new(priority));
                        let listed = current.clone();
                        let handle = streams.register(move || listed.load(Ordering::Relaxed));
                        handles.push(((priority, order), handle, current));
                    }
                    Step::Drop(index) if !handles.is_empty() => {
                        let (key, ..) = handles.remove(index % handles.len());
                        model.remove(&key);
                    }
                    Step::SetPriority(index, priority) if !handles.is_empty() => {
                        let index = index % handles.len();
                        let (key, handle, current) = &mut handles[index];
                        model.remove(key);
                        key.0 = priority;
                        model.insert(*key);
                        current.store(priority, Ordering::Relaxed);
                        handle.set_priority(priority);
                    }
                    Step::Drop(_) | Step::SetPriority(..) => {}
                    Step::PreemptBelow(priority) => {
                        let expected = model.first().copied().filter(|key| key.0 < priority);
                        prop_assert_eq!(streams.preempt_below(priority), expected.is_some());
                        if let Some(key) = expected {
                            model.remove(&key);
                        }
                        for (key, handle, _) in &mut handles {
                            prop_assert_eq!(fired(handle), Some(*key) == expected);
                        }
                        handles.retain(|(key, ..)| Some(*key) != expected);
                    }
                }
            }
        }
    }
}
