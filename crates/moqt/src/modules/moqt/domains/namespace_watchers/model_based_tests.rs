use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use quint_replay::{Step, by_index, replay_all};
use serde::Deserialize;

use super::*;

const WATCHERS: usize = 2;

fn namespace_of(index: u64) -> TrackNamespace {
    match index {
        0 => TrackNamespace::from(["room", "alice"]),
        1 => TrackNamespace::from(["room", "bob"]),
        2 => TrackNamespace::from(["other", "x"]),
        other => panic!("unknown namespace {other}"),
    }
}

fn index_of(namespace: &TrackNamespace) -> u64 {
    for index in 0..3 {
        if *namespace == namespace_of(index) {
            return index;
        }
    }
    panic!("namespace {namespace} is not in the model");
}

fn prefix_of(watcher: usize) -> TrackNamespace {
    match watcher {
        0 => TrackNamespace::from(["room"]),
        1 => TrackNamespace::from(["other"]),
        other => panic!("unknown watcher {other}"),
    }
}

fn key(watcher: usize, namespace: u64) -> u64 {
    watcher as u64 * 10 + namespace
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Receiver {
    Absent,
    Live,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Recv {
    Idle,
    Waiting,
    Runnable,
    Uncaptured,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Output {
    Got { ns: u64, active: bool },
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observed {
    #[serde(deserialize_with = "by_index")]
    receiver: [Receiver; WATCHERS],
    registry_closed: bool,
    #[serde(deserialize_with = "by_index")]
    registered: [bool; WATCHERS],
    #[serde(deserialize_with = "by_index")]
    closed: [bool; WATCHERS],
    #[serde(deserialize_with = "by_index")]
    order: [Vec<u64>; WATCHERS],
    active: BTreeMap<u64, bool>,
    #[serde(deserialize_with = "by_index")]
    recv: [Recv; WATCHERS],
    #[serde(deserialize_with = "by_index")]
    outputs: [Vec<Output>; WATCHERS],
}

#[derive(Default)]
struct WakeFlag(AtomicBool);

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct PendingRecv {
    future: Pin<Box<dyn Future<Output = Option<NamespaceEvent>>>>,
    waker: Waker,
    woken: Arc<WakeFlag>,
}

impl PendingRecv {
    fn new(receiver: &Arc<NamespaceEventReceiver>) -> Self {
        let receiver = receiver.clone();
        let woken = Arc::new(WakeFlag::default());
        let waker = Waker::from(woken.clone());
        Self {
            future: Box::pin(async move { receiver.recv().await }),
            waker,
            woken,
        }
    }

    fn poll(&mut self) -> Poll<Option<NamespaceEvent>> {
        self.woken.0.store(false, Ordering::SeqCst);
        let mut cx = Context::from_waker(&self.waker);
        self.future.as_mut().poll(&mut cx)
    }

    fn is_runnable(&self) -> bool {
        self.woken.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct WatcherSlot {
    receiver: Option<Arc<NamespaceEventReceiver>>,
    /// Kept after drop to observe the queue the model reports as cleared.
    watcher: Option<Arc<Watcher>>,
    dropped: bool,
    recv: Option<PendingRecv>,
    outputs: Vec<Output>,
}

struct Driver {
    watchers: NamespaceWatchers,
    slots: Vec<WatcherSlot>,
}

impl Driver {
    fn record(output: Option<NamespaceEvent>, outputs: &mut Vec<Output>) {
        outputs.push(match output {
            Some(event) => Output::Got {
                ns: index_of(&event.namespace),
                active: event.active,
            },
            None => Output::Ended,
        });
    }

    fn observed(&self) -> Observed {
        let registry = lock_ignoring_poison(&self.watchers.registry);
        let mut observed = Observed {
            receiver: [Receiver::Absent; WATCHERS],
            registry_closed: registry.closed,
            registered: [false; WATCHERS],
            closed: [false; WATCHERS],
            order: std::array::from_fn(|_| Vec::new()),
            active: BTreeMap::new(),
            recv: [Recv::Idle; WATCHERS],
            outputs: std::array::from_fn(|_| Vec::new()),
        };
        for w in 0..WATCHERS {
            let slot = &self.slots[w];
            observed.outputs[w] = slot.outputs.clone();
            if slot.dropped {
                observed.receiver[w] = Receiver::Dropped;
                let watcher = slot.watcher.as_ref().expect("a dropped watcher");
                observed.closed[w] = watcher.queue().closed;
                continue;
            }
            let Some(receiver) = &slot.receiver else {
                continue;
            };
            observed.receiver[w] = Receiver::Live;
            let watcher = &receiver.watcher;
            observed.registered[w] = registry
                .watchers
                .iter()
                .any(|registered| Arc::ptr_eq(registered, watcher));
            let queue = watcher.queue();
            observed.closed[w] = queue.closed;
            observed.order[w] = queue.order.iter().map(index_of).collect();
            for (namespace, &active) in &queue.active {
                observed.active.insert(key(w, index_of(namespace)), active);
            }
            observed.recv[w] = match &slot.recv {
                None => Recv::Idle,
                Some(pending) if pending.is_runnable() => Recv::Runnable,
                Some(_) => Recv::Waiting,
            };
        }
        observed
    }
}

impl quint_replay::Driver for Driver {
    type State = Observed;

    async fn new(_index: usize, _steps: &[Step<Observed>]) -> Self {
        Self {
            watchers: NamespaceWatchers::default(),
            slots: (0..WATCHERS).map(|_| WatcherSlot::default()).collect(),
        }
    }

    async fn step(&mut self, _: &Observed, step: &Step<Observed>) {
        match step.action.as_str() {
            "watch" => {
                let w: usize = step.pick("w");
                assert!(!self.slots[w].dropped && self.slots[w].receiver.is_none());
                let receiver = Arc::new(self.watchers.watch(prefix_of(w)));
                self.slots[w].watcher = Some(receiver.watcher.clone());
                self.slots[w].receiver = Some(receiver);
                self.slots[w].outputs.clear();
                self.slots[w].recv = None;
            }
            "notify" => {
                self.watchers
                    .notify(namespace_of(step.pick("n")), step.pick("flag"));
            }
            "sessionEnd" => self.watchers.close(),
            "closeReceiver" => {
                let w: usize = step.pick("w");
                self.slots[w]
                    .receiver
                    .as_ref()
                    .expect("closeReceiver targets a live receiver")
                    .close();
            }
            "dropReceiver" => {
                let w: usize = step.pick("w");
                let slot = &mut self.slots[w];
                assert!(slot.recv.is_none(), "a receiver waits in recv");
                let receiver = slot
                    .receiver
                    .take()
                    .expect("dropReceiver targets a live receiver");
                slot.watcher = Some(receiver.watcher.clone());
                slot.dropped = true;
                drop(receiver);
            }
            "recv" => {
                let w: usize = step.pick("w");
                let slot = &mut self.slots[w];
                assert!(slot.recv.is_none());
                let receiver = slot
                    .receiver
                    .as_ref()
                    .expect("recv targets a live receiver");
                let mut pending = PendingRecv::new(receiver);
                match pending.poll() {
                    Poll::Pending => slot.recv = Some(pending),
                    Poll::Ready(output) => Self::record(output, &mut slot.outputs),
                }
            }
            "recvResume" => {
                let w: usize = step.pick("w");
                let slot = &mut self.slots[w];
                let mut pending = slot.recv.take().expect("recvResume has a pending recv");
                match pending.poll() {
                    Poll::Pending => slot.recv = Some(pending),
                    Poll::Ready(output) => Self::record(output, &mut slot.outputs),
                }
            }
            "recvCapture" => panic!("the current model never captures separately"),
            other => panic!("unknown action {other}"),
        }
    }

    async fn check(&mut self, model: &Observed) {
        assert_eq!(self.observed(), *model);
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
