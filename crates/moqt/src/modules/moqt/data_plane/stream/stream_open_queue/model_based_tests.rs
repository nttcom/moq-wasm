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

use quint_replay::{Step, by_index, replay_all};
use serde::{Deserialize, Deserializer};

use super::*;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Phase {
    Unborn,
    Runnable,
    Sleeping,
    Opened,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum WakerKind {
    Noop,
    Real,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelState {
    #[serde(deserialize_with = "by_index")]
    phases: [Phase; WAITERS],
    #[serde(deserialize_with = "by_index")]
    wakers: [WakerKind; WAITERS],
    #[serde(deserialize_with = "by_index")]
    ranks: [i32; WAITERS],
    #[serde(deserialize_with = "by_index")]
    arrivals: [i64; WAITERS],
    waiting: BTreeSet<usize>,
    next_arrival: u64,
    credit: i64,
    flight: i64,
    #[serde(deserialize_with = "by_index")]
    results: [i64; WAITERS],
    next_stream: u64,
    #[serde(deserialize_with = "opened_streams")]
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

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, _steps: &[Step<ModelState>]) -> Self {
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

    async fn step(&mut self, before: &ModelState, step: &Step<ModelState>) {
        let wakes_before: [usize; WAITERS] =
            std::array::from_fn(|id| self.wakes[id].load(Ordering::Relaxed));
        match step.action.as_str() {
            "enqueue" => {
                let id: usize = step.pick("id");
                let rank = step.pick("rank");
                assert!(!self.created[id], "enqueue of waiter {id} twice");
                self.waiters[id] = Some(self.open(rank));
                self.created[id] = true;
            }
            "pollWaiter" => {
                let id: usize = step.pick("id");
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
                let id: usize = step.pick("id");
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
        for id in 0..WAITERS {
            if before.phases[id] == Phase::Sleeping && step.state.phases[id] == Phase::Runnable {
                assert!(
                    self.wakes[id].load(Ordering::Relaxed) > wakes_before[id],
                    "waiter {id} was woken"
                );
            }
        }
    }

    async fn check(&mut self, model: &ModelState) {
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

impl Driver {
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
}

fn opened_streams<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(usize, u64)>, D::Error> {
    #[derive(Deserialize)]
    struct Opened {
        waiter: usize,
        stream: u64,
    }
    let opened = Vec::<Opened>::deserialize(deserializer)?;
    Ok(opened
        .into_iter()
        .map(|opened| (opened.waiter, opened.stream))
        .collect())
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
