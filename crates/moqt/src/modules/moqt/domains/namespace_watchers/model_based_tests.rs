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

use serde_json::Value;

use super::*;
use crate::modules::test_support::model_traces::{
    Trace, action, boolean, map, nondet, tag, traces, uint, var,
};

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

fn matches(watcher: usize, namespace: u64) -> bool {
    (watcher == 0 && (namespace == 0 || namespace == 1)) || (watcher == 1 && namespace == 2)
}

fn key(watcher: usize, namespace: u64) -> u64 {
    watcher as u64 * 10 + namespace
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Receiver {
    Absent,
    Live,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recv {
    Idle,
    Waiting,
    Runnable,
    Uncaptured,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Output {
    Got { ns: u64, active: bool },
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    receiver: [Receiver; WATCHERS],
    registry_closed: bool,
    registered: [bool; WATCHERS],
    closed: [bool; WATCHERS],
    order: [Vec<u64>; WATCHERS],
    active: BTreeMap<u64, bool>,
    recv: [Recv; WATCHERS],
    outputs: [Vec<Output>; WATCHERS],
}

struct ModelState {
    action: String,
    w: Option<usize>,
    n: Option<u64>,
    observed: Observed,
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
    fn new() -> Self {
        Self {
            watchers: NamespaceWatchers::default(),
            slots: (0..WATCHERS).map(|_| WatcherSlot::default()).collect(),
        }
    }

    fn record(output: Option<NamespaceEvent>, outputs: &mut Vec<Output>) {
        outputs.push(match output {
            Some(event) => Output::Got {
                ns: index_of(&event.namespace),
                active: event.active,
            },
            None => Output::Ended,
        });
    }

    fn step(&mut self, before: &ModelState, after: &ModelState) {
        match after.action.as_str() {
            "watch" => {
                let w = after.w.expect("watch picks w");
                assert!(!self.slots[w].dropped && self.slots[w].receiver.is_none());
                let receiver = Arc::new(self.watchers.watch(prefix_of(w)));
                self.slots[w].watcher = Some(receiver.watcher.clone());
                self.slots[w].receiver = Some(receiver);
                self.slots[w].outputs.clear();
                self.slots[w].recv = None;
            }
            "notify" => {
                let n = after.n.expect("notify picks n");
                let flag = (0..WATCHERS)
                    .filter(|&w| matches(w, n))
                    .find_map(|w| after.observed.active.get(&key(w, n)).copied())
                    .unwrap_or(false);
                let _ = before;
                self.watchers.notify(namespace_of(n), flag);
            }
            "sessionEnd" => self.watchers.close(),
            "closeReceiver" => {
                let w = after.w.expect("closeReceiver picks w");
                self.slots[w]
                    .receiver
                    .as_ref()
                    .expect("closeReceiver targets a live receiver")
                    .close();
            }
            "dropReceiver" => {
                let w = after.w.expect("dropReceiver picks w");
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
                let w = after.w.expect("recv picks w");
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
                let w = after.w.expect("recvResume picks w");
                let slot = &mut self.slots[w];
                let mut pending = slot.recv.take().expect("recvResume has a pending recv");
                match pending.poll() {
                    Poll::Pending => slot.recv = Some(pending),
                    Poll::Ready(output) => Self::record(output, &mut slot.outputs),
                }
            }
            "recvCapture" => panic!("the current model never captures separately"),
            "init" => {}
            other => panic!("unknown action {other}"),
        }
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

fn parse_receiver(value: &Value) -> Receiver {
    match tag(value) {
        "Absent" => Receiver::Absent,
        "Live" => Receiver::Live,
        "Dropped" => Receiver::Dropped,
        other => panic!("unknown Receiver {other}"),
    }
}

fn parse_recv(value: &Value) -> Recv {
    match tag(value) {
        "Idle" => Recv::Idle,
        "Waiting" => Recv::Waiting,
        "Runnable" => Recv::Runnable,
        "Uncaptured" => Recv::Uncaptured,
        other => panic!("unknown Recv {other}"),
    }
}

fn parse_output(value: &Value) -> Output {
    match tag(value) {
        "Got" => Output::Got {
            ns: uint(&value["value"]["ns"]),
            active: boolean(&value["value"]["active"]),
        },
        "Ended" => Output::Ended,
        other => panic!("unknown Output {other}"),
    }
}

fn per_watcher<T>(value: &Value, parse: impl Fn(&Value) -> T) -> [T; WATCHERS] {
    let mut values: [Option<T>; WATCHERS] = std::array::from_fn(|_| None);
    for (key, value) in map(value) {
        let w = usize::try_from(uint(key)).expect("watcher id");
        assert!(w < WATCHERS, "watcher id {w} in bounds");
        values[w] = Some(parse(value));
    }
    std::array::from_fn(|w| values[w].take().expect("the model has every watcher"))
}

fn parse_list(value: &Value) -> Vec<u64> {
    value.as_array().expect("a list").iter().map(uint).collect()
}

fn parse_outputs(value: &Value) -> Vec<Output> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(parse_output)
        .collect()
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    let active = map(&s["active"])
        .map(|(key, value)| (uint(key), boolean(value)))
        .collect();
    ModelState {
        action: action(state).to_owned(),
        w: nondet(state, "w").map(|value| usize::try_from(uint(value)).expect("watcher id")),
        n: nondet(state, "n").map(uint),
        observed: Observed {
            receiver: per_watcher(&s["receiver"], parse_receiver),
            registry_closed: boolean(&s["registryClosed"]),
            registered: per_watcher(&s["registered"], boolean),
            closed: per_watcher(&s["closed"], boolean),
            order: per_watcher(&s["order"], parse_list),
            active,
            recv: per_watcher(&s["recv"], parse_recv),
            outputs: per_watcher(&s["outputs"], parse_outputs),
        },
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new();
    assert_eq!(driver.observed(), states[0].observed, "the initial state");
    for (index, pair) in states.windows(2).enumerate() {
        let after = &pair[1];
        eprintln!(
            "{} step {}: {} {:?} {:?}",
            trace.path.display(),
            index + 1,
            after.action,
            after.w,
            after.n
        );
        driver.step(&pair[0], after);
        assert_eq!(
            driver.observed(),
            after.observed,
            "step {} ({})",
            index + 1,
            after.action
        );
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace);
    }
}
