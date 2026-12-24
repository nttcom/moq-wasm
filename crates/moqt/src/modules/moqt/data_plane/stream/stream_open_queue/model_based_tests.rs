use std::{
    cmp::Reverse,
    collections::BTreeSet,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use serde_json::Value;

use super::*;
use crate::modules::test_support::quint_replay::{
    Trace, action, int, map, nondet, set, tag, traces, uint, var,
};

const WAITERS: usize = 3;

type Open = RankedOpen<u32, Box<dyn FnMut() -> BoxFuture<u32> + Unpin + Send>>;

#[derive(Default)]
struct Credits {
    available: u32,
    next_stream: u32,
    started: u64,
    cancelled: u64,
}

struct FutureShared {
    credits: Mutex<Credits>,
    last_waker: Mutex<Option<Waker>>,
}

impl FutureShared {
    fn new() -> Self {
        Self {
            credits: Mutex::new(Credits {
                next_stream: 1,
                ..Credits::default()
            }),
            last_waker: Mutex::new(None),
        }
    }
}

struct OpeningFuture {
    shared: Arc<FutureShared>,
    completed: bool,
}

impl Future for OpeningFuture {
    type Output = u32;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
        *self.shared.last_waker.lock().unwrap() = Some(cx.waker().clone());
        let stream = {
            let mut credits = self.shared.credits.lock().unwrap();
            if credits.available == 0 {
                return Poll::Pending;
            }
            credits.available -= 1;
            let stream = credits.next_stream;
            credits.next_stream += 1;
            stream
        };
        self.completed = true;
        Poll::Ready(stream)
    }
}

impl Drop for OpeningFuture {
    fn drop(&mut self) {
        if !self.completed {
            self.shared.credits.lock().unwrap().cancelled += 1;
        }
        *self.shared.last_waker.lock().unwrap() = None;
    }
}

struct TestWaker {
    id: usize,
    wakes: Arc<[AtomicUsize; WAITERS]>,
}

impl Wake for TestWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wakes[self.id].fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Unborn,
    Runnable,
    Sleeping,
    Opened,
    Cancelled,
}

impl Phase {
    fn of(value: &Value) -> Self {
        match tag(value) {
            "Unborn" => Self::Unborn,
            "Runnable" => Self::Runnable,
            "Sleeping" => Self::Sleeping,
            "Opened" => Self::Opened,
            "Cancelled" => Self::Cancelled,
            other => panic!("unknown Phase {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakerKind {
    Noop,
    Real,
}

impl WakerKind {
    fn of(value: &Value) -> Self {
        match tag(value) {
            "Noop" => Self::Noop,
            "Real" => Self::Real,
            other => panic!("unknown Waker {other}"),
        }
    }
}

struct ModelState {
    action: String,
    id: Option<usize>,
    rank: Option<i32>,
    phases: [Phase; WAITERS],
    wakers: [WakerKind; WAITERS],
    ranks: [i32; WAITERS],
    arrivals: [i64; WAITERS],
    waiting: BTreeSet<usize>,
    next_arrival: u64,
    credit: i64,
    flight: i64,
    results: [i64; WAITERS],
    next_stream: u64,
    opened: Vec<(usize, u64)>,
    granted_total: u64,
    open_starts: u64,
    cancelled_opens: u64,
}

struct Driver {
    queue: StreamOpenQueue<u32>,
    shared: Arc<FutureShared>,
    wakers: [Waker; WAITERS],
    wakes: Arc<[AtomicUsize; WAITERS]>,
    waiters: [Option<Open>; WAITERS],
    created: [bool; WAITERS],
    dropped: [bool; WAITERS],
    results: [Option<u32>; WAITERS],
    opened: Vec<(usize, u32)>,
    granted_total: u64,
}

impl Driver {
    fn new() -> Self {
        let wakes: Arc<[AtomicUsize; WAITERS]> =
            Arc::new(std::array::from_fn(|_| AtomicUsize::new(0)));
        let wakers = std::array::from_fn(|id| {
            Waker::from(Arc::new(TestWaker {
                id,
                wakes: wakes.clone(),
            }))
        });
        Self {
            queue: StreamOpenQueue::default(),
            shared: Arc::new(FutureShared::new()),
            wakers,
            wakes,
            waiters: std::array::from_fn(|_| None),
            created: [false; WAITERS],
            dropped: [false; WAITERS],
            results: [None; WAITERS],
            opened: Vec::new(),
            granted_total: 0,
        }
    }

    fn open(&self, rank: i32) -> Open {
        let shared = self.shared.clone();
        let open = move || -> BoxFuture<u32> {
            shared.credits.lock().unwrap().started += 1;
            *shared.last_waker.lock().unwrap() = None;
            Box::pin(OpeningFuture {
                shared: shared.clone(),
                completed: false,
            })
        };
        self.queue.open(rank, Box::new(open) as Box<_>)
    }

    fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "enqueue" => {
                let id = after.id.expect("enqueue picks a waiter");
                let rank = after.rank.expect("enqueue picks a rank");
                assert!(!self.created[id], "enqueue of waiter {id} twice");
                self.waiters[id] = Some(self.open(rank));
                self.created[id] = true;
            }
            "pollWaiter" => {
                let id = after.id.expect("pollWaiter picks a waiter");
                let mut open = self.waiters[id].take().expect("poll of an open waiter");
                match Pin::new(&mut open).poll(&mut Context::from_waker(&self.wakers[id])) {
                    Poll::Pending => self.waiters[id] = Some(open),
                    Poll::Ready(stream) => {
                        self.results[id] = Some(stream);
                        self.opened.push((id, stream));
                    }
                }
            }
            "dropWaiter" => {
                let id = after.id.expect("dropWaiter picks a waiter");
                let open = self.waiters[id].take().expect("drop of an open waiter");
                drop(open);
                self.dropped[id] = true;
            }
            "grantCredit" => {
                self.shared.credits.lock().unwrap().available += 1;
                self.granted_total += 1;
                let waker = self.shared.last_waker.lock().unwrap().clone();
                if let Some(waker) = waker {
                    waker.wake_by_ref();
                }
            }
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
    }

    fn check(&self, model: &ModelState) {
        let state = self.queue.state.lock().expect("stream open queue poisoned");
        let expected_keys: BTreeSet<(i32, u64)> = model
            .waiting
            .iter()
            .map(|&id| {
                (
                    model.ranks[id],
                    u64::try_from(model.arrivals[id]).expect("a waiting arrival is non-negative"),
                )
            })
            .collect();
        let actual_keys: BTreeSet<(i32, u64)> = state
            .waiting
            .keys()
            .map(|&(Reverse(rank), arrival)| (rank, arrival))
            .collect();
        assert_eq!(actual_keys, expected_keys, "the waiting keys");
        assert_eq!(state.next_arrival, model.next_arrival, "the next arrival");
        for &id in &model.waiting {
            let key = (
                Reverse(model.ranks[id]),
                u64::try_from(model.arrivals[id]).unwrap(),
            );
            let actual = state.waiting.get(&key).expect("a waiting waker");
            match model.wakers[id] {
                WakerKind::Noop => {
                    let wakes_before: [usize; WAITERS] =
                        std::array::from_fn(|other| self.wakes[other].load(Ordering::Relaxed));
                    actual.clone().wake_by_ref();
                    let wakes_after: [usize; WAITERS] =
                        std::array::from_fn(|other| self.wakes[other].load(Ordering::Relaxed));
                    assert_eq!(
                        wakes_after, wakes_before,
                        "waiter {id} still holds the noop waker"
                    );
                }
                WakerKind::Real => assert!(
                    actual.will_wake(&self.wakers[id]),
                    "waiter {id} holds its task waker"
                ),
            }
        }
        if model.flight == -1 {
            assert!(state.in_flight.is_none(), "no in-flight open");
            assert!(
                self.shared.last_waker.lock().unwrap().is_none(),
                "no in-flight waker"
            );
        } else {
            let id = usize::try_from(model.flight).expect("a flight waiter id");
            assert!(state.in_flight.is_some(), "an in-flight open");
            let last = self
                .shared
                .last_waker
                .lock()
                .unwrap()
                .clone()
                .expect("the in-flight open has been polled");
            assert!(
                last.will_wake(&self.wakers[id]),
                "the in-flight open holds waiter {id}'s waker"
            );
        }
        drop(state);

        for id in 0..WAITERS {
            let actual_result = self.results[id].map_or(-1, i64::from);
            assert_eq!(actual_result, model.results[id], "waiter {id}'s result");
            match model.phases[id] {
                Phase::Unborn => assert!(
                    !self.created[id] && self.waiters[id].is_none(),
                    "waiter {id} is unborn"
                ),
                Phase::Runnable | Phase::Sleeping => assert!(
                    self.created[id] && self.waiters[id].is_some() && model.waiting.contains(&id),
                    "waiter {id} is waiting"
                ),
                Phase::Opened => assert!(
                    self.waiters[id].is_none()
                        && !model.waiting.contains(&id)
                        && self.results[id].is_some(),
                    "waiter {id} is opened"
                ),
                Phase::Cancelled => assert!(
                    self.waiters[id].is_none()
                        && !model.waiting.contains(&id)
                        && self.dropped[id]
                        && self.results[id].is_none(),
                    "waiter {id} is cancelled"
                ),
            }
        }
        let actual_opened: Vec<(usize, u64)> = self
            .opened
            .iter()
            .map(|&(id, stream)| (id, u64::from(stream)))
            .collect();
        assert_eq!(actual_opened, model.opened, "the opened streams");

        let credits = self.shared.credits.lock().unwrap();
        assert_eq!(credits.available as i64, model.credit, "the unused credit");
        assert_eq!(
            u64::from(credits.next_stream),
            model.next_stream,
            "the next stream"
        );
        assert_eq!(credits.started, model.open_starts, "the started opens");
        assert_eq!(
            credits.cancelled, model.cancelled_opens,
            "the cancelled opens"
        );
        assert_eq!(
            self.granted_total, model.granted_total,
            "the granted credit"
        );
    }
}

fn entries<T: Copy>(value: &Value, parse: impl Fn(&Value) -> T) -> [T; WAITERS] {
    let mut values: [Option<T>; WAITERS] = [None; WAITERS];
    for (key, value) in map(value) {
        let id = usize::try_from(uint(key)).expect("waiter id");
        assert!(id < WAITERS, "waiter id {id} in bounds");
        values[id] = Some(parse(value));
    }
    std::array::from_fn(|id| values[id].expect("the model has every waiter"))
}

fn opened_entries(value: &Value) -> Vec<(usize, u64)> {
    value
        .as_array()
        .expect("the opened list")
        .iter()
        .map(|entry| {
            (
                usize::try_from(uint(&entry["waiter"])).expect("waiter id"),
                uint(&entry["stream"]),
            )
        })
        .collect()
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    ModelState {
        action: action(state).to_owned(),
        id: nondet(state, "id").map(|value| usize::try_from(uint(value)).expect("waiter id")),
        rank: nondet(state, "rank").map(|value| i32::try_from(int(value)).expect("rank")),
        phases: entries(&s["phases"], Phase::of),
        wakers: entries(&s["wakers"], WakerKind::of),
        ranks: entries(&s["ranks"], |value| {
            i32::try_from(int(value)).expect("rank")
        }),
        arrivals: entries(&s["arrivals"], int),
        waiting: set(&s["waiting"])
            .iter()
            .map(|value| usize::try_from(uint(value)).expect("waiter id"))
            .collect(),
        next_arrival: uint(&s["nextArrival"]),
        credit: int(&s["credit"]),
        flight: int(&s["flight"]),
        results: entries(&s["results"], int),
        next_stream: uint(&s["nextStream"]),
        opened: opened_entries(&s["opened"]),
        granted_total: uint(&s["grantedTotal"]),
        open_starts: uint(&s["openStarts"]),
        cancelled_opens: uint(&s["cancelledOpens"]),
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new();
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        eprintln!(
            "{} step {}: {} {:?}",
            trace.path.display(),
            index + 1,
            pair[1].action,
            pair[1].id
        );
        let wakes_before: [usize; WAITERS] =
            std::array::from_fn(|id| driver.wakes[id].load(Ordering::Relaxed));
        driver.step(&pair[1]);
        for id in 0..WAITERS {
            if pair[0].phases[id] == Phase::Sleeping && pair[1].phases[id] == Phase::Runnable {
                assert!(
                    driver.wakes[id].load(Ordering::Relaxed) > wakes_before[id],
                    "waiter {id} was woken"
                );
            }
        }
        driver.check(&pair[1]);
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
