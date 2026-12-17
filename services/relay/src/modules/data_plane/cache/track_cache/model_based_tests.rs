use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use model_traces::{Trace, Value, action, map, nondet, set, tag, traces, tuple, uint, var};
use tokio::{runtime::Builder, sync::broadcast, time::Instant};

use super::{
    Eviction, GroupRunsToken, NextObject, OpenSubgroupGuard, SubgroupRun, TrackCache, location,
};
use crate::modules::{
    data_plane::cache::cached_object::CachedObject,
    domain::object_cursor::ObjectCursor,
    test_support::relay_harness::fixtures::cached_object::{stream_key, stream_object},
};

const GROUP_ID: u64 = 0;
/// Each `expire` of a trace advances the clock by this much, to the deadline
/// of the object it names.
const EXPIRY_STEP: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    Fin,
    Reset,
}

/// The model's `Result` of a reader's last poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Waiting,
    Object,
    Evicted,
    Finished,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reader {
    cursor: ObjectCursor,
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

#[derive(Debug, PartialEq, Eq)]
struct State {
    phase: Phase,
    generation: usize,
    boundary: ObjectCursor,
    cached: BTreeSet<u64>,
    expired: BTreeSet<u64>,
    /// (run generation, Object ID) pairs.
    evicted: BTreeSet<(usize, u64)>,
    /// Indexed by the generation of the run each reads.
    readers: [Reader; 2],
}

struct Step {
    action: String,
    i: Option<u64>,
    g: Option<usize>,
    next_id: u64,
    state: State,
}

fn phase(value: &Value) -> Phase {
    match tag(value) {
        "Open" => Phase::Open,
        "Fin" => Phase::Fin,
        "Reset" => Phase::Reset,
        other => panic!("unknown Phase {other}"),
    }
}

fn outcome(value: &Value) -> Outcome {
    match tag(value) {
        "Waiting" => Outcome::Waiting,
        "Object" => Outcome::Object,
        "Evicted" => Outcome::Evicted,
        "Finished" => Outcome::Finished,
        "Aborted" => Outcome::Aborted,
        other => panic!("unknown Result {other}"),
    }
}

fn generation(value: &Value) -> usize {
    usize::try_from(uint(value)).unwrap()
}

fn object_ids(value: &Value) -> BTreeSet<u64> {
    set(value).iter().map(uint).collect()
}

impl Step {
    fn new(state: &Value) -> Self {
        let st = var(state, "st");
        let readers: BTreeMap<usize, Reader> = map(&st["readers"])
            .map(|(g, reader)| {
                let reader = Reader {
                    cursor: ObjectCursor::At(uint(&reader["cursor"])),
                    outcome: outcome(&reader["result"]),
                };
                (generation(g), reader)
            })
            .collect();
        Self {
            action: action(state).to_owned(),
            i: nondet(state, "i").map(uint),
            g: nondet(state, "g").map(generation),
            next_id: uint(&st["nextId"]),
            state: State {
                phase: phase(&st["phase"]),
                generation: generation(&st["gen"]),
                boundary: ObjectCursor::At(uint(&st["boundary"])),
                cached: object_ids(&st["cached"]),
                expired: object_ids(&st["expired"]),
                evicted: set(&st["evicted"])
                    .iter()
                    .map(|pair| {
                        let [g, i] = tuple(pair) else {
                            panic!("an evicted object is a (generation, Object ID) pair");
                        };
                        (generation(g), uint(i))
                    })
                    .collect(),
                readers: [readers[&0], readers[&1]],
            },
        }
    }

    fn i(&self) -> u64 {
        self.i.expect("every step picks i")
    }
}

/// For each step that caches an object, by step index, the ordinal k of the
/// `expire` that names that object: the k-th `expire` advances the clock to
/// `k * EXPIRY_STEP`. An object no `expire` names never expires.
fn expiry_ordinals(steps: &[Step]) -> BTreeMap<usize, u32> {
    let mut cached_by = BTreeMap::new();
    let mut ordinals = BTreeMap::new();
    let mut expiries = 0;
    for (index, pair) in steps.windows(2).enumerate() {
        let [before, step] = pair else {
            unreachable!("windows of two");
        };
        match step.action.as_str() {
            "insert" => {
                cached_by.insert(before.next_id, index + 1);
            }
            "refill" => {
                cached_by.insert(step.i(), index + 1);
            }
            "expire" => {
                expiries += 1;
                ordinals.insert(cached_by[&step.i()], expiries);
            }
            _ => {}
        }
    }
    ordinals
}

/// What `TrackCache::evict` does to each object it removes: which objects an
/// eviction removes is the retention policy, outside the model.
fn evict(cache: &TrackCache, at: moqt::object::Location) {
    let mut ledger = cache.write();
    let mut eviction = Eviction::default();
    eviction.remove(&mut ledger, at);
    cache.finish_eviction(&mut ledger, eviction, None, false);
}

struct Driver<'a> {
    cache: &'a TrackCache,
    _runs: GroupRunsToken,
    subgroup_opened_receiver: broadcast::Receiver<SubgroupRun>,
    guard: Option<OpenSubgroupGuard<'a>>,
    readers: [Reader; 2],
    expiry_ordinals: BTreeMap<usize, u32>,
    start: Instant,
}

impl<'a> Driver<'a> {
    fn new(cache: &'a TrackCache, expiry_ordinals: BTreeMap<usize, u32>) -> Self {
        let mut driver = Self {
            cache,
            _runs: cache.hold_group_runs(GROUP_ID),
            subgroup_opened_receiver: cache.subscribe_subgroup_opened(),
            guard: None,
            readers: [Reader::waiting_at(ObjectCursor::At(0)); 2],
            expiry_ordinals,
            start: Instant::now(),
        };
        driver.open();
        driver
    }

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

    fn object(&self, step: usize, object_id: u64) -> CachedObject {
        CachedObject {
            expires_at: self
                .expiry_ordinals
                .get(&step)
                .map(|&ordinal| self.start + EXPIRY_STEP * ordinal),
            ..stream_object(GROUP_ID, object_id)
        }
    }

    fn take_guard(&mut self) -> OpenSubgroupGuard<'a> {
        self.guard.take().expect("the subgroup is open")
    }

    async fn step(&mut self, index: usize, before: &Step, step: &Step) {
        match step.action.as_str() {
            "insert" => self
                .guard
                .as_ref()
                .expect("the subgroup is open")
                .insert(self.object(index, before.next_id))
                .expect("the track is well formed"),
            "refill" => self
                .cache
                .insert(self.object(index, step.i()))
                .expect("the track is well formed"),
            "expire" => tokio::time::advance(EXPIRY_STEP).await,
            "removeObject" => evict(self.cache, location(GROUP_ID, step.i())),
            "finish" => self.take_guard().finish(),
            "reset" => drop(self.take_guard()),
            "reopen" => self.open(),
            "poll" => self.poll(step.g.expect("every step picks g")),
            "stay" => {}
            other => panic!("unknown action {other}"),
        }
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

    fn observe(&self) -> State {
        let ledger = self.cache.read();
        let key = stream_key(GROUP_ID);
        let phase = match (
            ledger.is_open(key),
            ledger.finished_subgroups.contains(&key),
            ledger.aborted_subgroups.contains(&key),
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
        }
    }

    fn check(&self, model: &State) {
        let cache = self.observe();
        assert_eq!(cache.cached, model.cached, "the cached objects");
        assert_eq!(cache.evicted, model.evicted, "the evicted objects");
        assert_eq!(cache.readers, model.readers, "the readers");
        assert_eq!(cache, *model);
    }
}

async fn replay(trace: &Trace, replayed: &mut BTreeMap<String, usize>) {
    let steps: Vec<Step> = trace.states.iter().map(Step::new).collect();
    let cache = TrackCache::new();
    let mut driver = Driver::new(&cache, expiry_ordinals(&steps));
    driver.check(&steps[0].state);
    for (index, pair) in steps.windows(2).enumerate() {
        let [before, step] = pair else {
            unreachable!("windows of two");
        };
        eprintln!(
            "{} step {}: {} i={:?} g={:?}",
            trace.path.display(),
            index + 1,
            step.action,
            step.i,
            step.g
        );
        driver.step(index + 1, before, step).await;
        driver.check(&step.state);
        *replayed.entry(step.action.clone()).or_default() += 1;
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();
    let mut replayed = BTreeMap::new();

    // Act / Assert
    for trace in &traces {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(replay(trace, &mut replayed));
    }
    // Not `eprintln!`, which a passing test keeps to itself.
    writeln!(std::io::stderr(), "replayed steps: {replayed:?}").unwrap();
}
