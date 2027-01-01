use std::{
    collections::{BTreeMap, BTreeSet},
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use quint_replay::{Step, by_index, replay_all};
use serde::{Deserialize, Deserializer};
use tokio::{sync::broadcast, time::Instant};

use super::{GroupRunsToken, NextObject, OpenSubgroupGuard, SubgroupRun, TrackCache, location};
use crate::modules::{
    data_plane::cache::cached_object::CachedObject,
    domain::object_cursor::ObjectCursor,
    test_support::relay_harness::fixtures::cached_object::{stream_key, stream_object},
};

const GROUP_ID: u64 = 0;
/// Each `expire` of a trace advances the clock by this much, to the deadline
/// of the object it names.
const EXPIRY_STEP: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Phase {
    Open,
    Fin,
    Reset,
}

/// The model's `Result` of a reader's last poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Outcome {
    Waiting,
    Object,
    Evicted,
    Finished,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
struct Reader {
    #[serde(deserialize_with = "cursor")]
    cursor: ObjectCursor,
    #[serde(rename = "result")]
    outcome: Outcome,
}

impl Reader {
    fn waiting_at(cursor: ObjectCursor) -> Self {
        Self {
            cursor,
            outcome: Outcome::Waiting,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    phase: Phase,
    #[serde(rename = "gen")]
    generation: usize,
    #[serde(deserialize_with = "cursor")]
    boundary: ObjectCursor,
    cached: BTreeSet<u64>,
    expired: BTreeSet<u64>,
    /// (run generation, Object ID) pairs.
    evicted: BTreeSet<(usize, u64)>,
    /// Indexed by the generation of the run each reads.
    #[serde(deserialize_with = "by_index")]
    readers: [Reader; 2],
    /// The model's own counter: the cache has none.
    next_id: u64,
}

fn cursor<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ObjectCursor, D::Error> {
    u64::deserialize(deserializer).map(ObjectCursor::At)
}

/// For each step that caches an object, by step index, the ordinal k of the
/// `expire` that names that object: the k-th `expire` advances the clock to
/// `k * EXPIRY_STEP`. An object no `expire` names never expires.
fn expiry_ordinals(steps: &[Step<State>]) -> BTreeMap<usize, u32> {
    let mut cached_by = BTreeMap::new();
    let mut ordinals = BTreeMap::new();
    let mut expiries = 0;
    for (index, pair) in steps.windows(2).enumerate() {
        let [before, step] = pair else {
            unreachable!("windows of two");
        };
        match step.action.as_str() {
            "insert" => {
                cached_by.insert(before.state.next_id, index + 1);
            }
            "refill" => {
                cached_by.insert(step.pick("i"), index + 1);
            }
            "expire" => {
                expiries += 1;
                ordinals.insert(cached_by[&step.pick("i")], expiries);
            }
            _ => {}
        }
    }
    ordinals
}

struct Driver {
    /// Leaked, one per trace, for `guard` to borrow.
    cache: &'static TrackCache,
    _runs: GroupRunsToken,
    subgroup_opened_receiver: broadcast::Receiver<SubgroupRun>,
    guard: Option<OpenSubgroupGuard<'static>>,
    readers: [Reader; 2],
    expiry_ordinals: BTreeMap<usize, u32>,
    steps_taken: usize,
    start: Instant,
}

impl quint_replay::Driver for Driver {
    type State = State;

    async fn new(_index: usize, steps: &[Step<State>]) -> Self {
        let cache: &'static TrackCache = Box::leak(Box::new(TrackCache::new()));
        let mut driver = Self {
            cache,
            _runs: cache.hold_group_runs(GROUP_ID),
            subgroup_opened_receiver: cache.subscribe_subgroup_opened(),
            guard: None,
            readers: [Reader::waiting_at(ObjectCursor::At(0)); 2],
            expiry_ordinals: expiry_ordinals(steps),
            steps_taken: 0,
            start: Instant::now(),
        };
        driver.open();
        driver
    }

    async fn step(&mut self, before: &State, step: &Step<State>) {
        self.steps_taken += 1;
        match step.action.as_str() {
            "insert" => self
                .guard
                .as_ref()
                .expect("the subgroup is open")
                .insert(self.object(before.next_id))
                .expect("the track is well formed"),
            "refill" => self
                .cache
                .insert(self.object(step.pick("i")))
                .expect("the track is well formed"),
            "expire" => tokio::time::advance(EXPIRY_STEP).await,
            "removeObject" => self.cache.evict_object(location(GROUP_ID, step.pick("i"))),
            "finish" => self.take_guard().finish(),
            "reset" => drop(self.take_guard()),
            "reopen" => self.open(),
            "poll" => self.poll(step.pick("g")),
            "stay" => {}
            other => panic!("unknown action {other}"),
        }
    }

    async fn check(&mut self, model: &State) {
        let cache = self.observe(model);
        assert_eq!(cache.cached, model.cached, "the cached objects");
        assert_eq!(cache.evicted, model.evicted, "the evicted objects");
        assert_eq!(cache.readers, model.readers, "the readers");
        assert_eq!(cache, *model);
    }
}

impl Driver {
    /// Like an egress reader, the reader of the announced run starts at the
    /// run's first object.
    fn open(&mut self) {
        self.guard = Some(self.cache.open_subgroup(stream_key(GROUP_ID)));
        let run = self
            .subgroup_opened_receiver
            .try_recv()
            .expect("opening the subgroup announces its run");
        self.readers[run.generation] = Reader::waiting_at(run.first_object_id);
    }

    fn object(&self, object_id: u64) -> CachedObject {
        CachedObject {
            expires_at: self
                .expiry_ordinals
                .get(&self.steps_taken)
                .map(|&ordinal| self.start + EXPIRY_STEP * ordinal),
            ..stream_object(GROUP_ID, object_id)
        }
    }

    fn take_guard(&mut self) -> OpenSubgroupGuard<'static> {
        self.guard.take().expect("the subgroup is open")
    }

    fn poll(&mut self, generation: usize) {
        let reader = &mut self.readers[generation];
        let next = pin!(self.cache.next_subgroup_object_or_wait(
            stream_key(GROUP_ID),
            generation,
            reader.cursor
        ));
        *reader = match next.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Pending => Reader::waiting_at(reader.cursor),
            Poll::Ready(Ok(NextObject::Object(object))) => Reader {
                cursor: ObjectCursor::after(object.object.location.object_id),
                outcome: Outcome::Object,
            },
            Poll::Ready(Ok(NextObject::Evicted { resume_from })) => Reader {
                cursor: resume_from,
                outcome: Outcome::Evicted,
            },
            Poll::Ready(Ok(NextObject::Finished)) => Reader {
                outcome: Outcome::Finished,
                ..*reader
            },
            Poll::Ready(Ok(NextObject::Aborted)) => Reader {
                outcome: Outcome::Aborted,
                ..*reader
            },
            Poll::Ready(other) => panic!("complete objects of a well-formed track: {other:?}"),
        };
    }

    fn observe(&self, model: &State) -> State {
        let ledger = self.cache.read();
        let key = stream_key(GROUP_ID);
        let phase = match (
            ledger.is_open(key),
            ledger.finished_subgroups.contains(&key),
            ledger.aborted_subgroups.contains_key(&key),
        ) {
            (true, false, false) => Phase::Open,
            (false, true, false) => Phase::Fin,
            (false, false, true) => Phase::Reset,
            other => panic!("the subgroup is open, finished or aborted: {other:?}"),
        };
        let run = ledger.latest_run(key);
        let now = Instant::now();
        let objects: Vec<_> = ledger
            .group_objects(GROUP_ID, ObjectCursor::At(0))
            .collect();
        let ids = |expired_only: bool| {
            objects
                .iter()
                .filter(|object| !expired_only || object.is_expired(now))
                .map(|object| object.object.location.object_id)
                .collect()
        };
        State {
            phase,
            generation: run.generation,
            boundary: run.first_object_id,
            cached: ids(false),
            expired: ids(true),
            evicted: (0..=1)
                .flat_map(|generation| (0..3).map(move |object_id| (generation, object_id)))
                .filter(|&(generation, object_id)| {
                    ledger.last_eviction_before(key, generation, Some(object_id + 1))
                        == Some(object_id)
                })
                .collect(),
            readers: self.readers,
            next_id: model.next_id,
        }
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
