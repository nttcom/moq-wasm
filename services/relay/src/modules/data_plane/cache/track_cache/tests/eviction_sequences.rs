use std::{
    collections::{BTreeMap, BTreeSet},
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use bytes::Bytes;
use moqt::{TrackProperties, object::Location};
use proptest::{collection::vec, prelude::*, sample::select};
use tokio::time::Instant;

use crate::modules::{
    data_plane::cache::{
        cached_object::CacheStamp,
        disk_cache::StoredPayload,
        track_cache::{
            CacheOccupancy, GroupRunsToken, NextObject, PUBLISHER_GONE_GRACE, TrackCache, location,
        },
    },
    domain::{object_cursor::ObjectCursor, session_id::SessionId},
    test_support::relay_harness::fixtures::cached_object::{stream_key, stream_object},
};

const TTL: Duration = Duration::from_secs(10);
const GROUPS: u64 = 3;
const OBJECT_IDS: [u64; 4] = [0, 1, 2, u64::MAX - 1];
const PAYLOAD_LEN: u64 = b"payload".len() as u64;

#[derive(Clone, Debug)]
enum Operation {
    Insert {
        at: Location,
        max_cache_duration: Option<Duration>,
        live: bool,
    },
    BeginLiveIngest,
    EndLiveIngest,
    PublisherLeft,
    PublisherStarted,
    Advance(Duration),
    Evict,
    Read,
}

fn at() -> impl Strategy<Value = Location> {
    (0..GROUPS, select(OBJECT_IDS.to_vec()))
        .prop_map(|(group_id, object_id)| location(group_id, object_id))
}

fn duration() -> impl Strategy<Value = Duration> {
    select(vec![0, 1, 5, 9, 10, 11]).prop_map(Duration::from_secs)
}

fn operation() -> impl Strategy<Value = Operation> {
    let max_cache_duration = prop_oneof![3 => Just(None), 1 => duration().prop_map(Some)];
    prop_oneof![
        6 => (at(), max_cache_duration, prop::bool::weighted(2.0 / 3.0)).prop_map(
            |(at, max_cache_duration, live)| Operation::Insert { at, max_cache_duration, live }
        ),
        1 => Just(Operation::BeginLiveIngest),
        1 => Just(Operation::EndLiveIngest),
        1 => Just(Operation::PublisherLeft),
        1 => Just(Operation::PublisherStarted),
        3 => duration().prop_map(Operation::Advance),
        3 => Just(Operation::Evict),
        4 => Just(Operation::Read),
    ]
}

#[derive(Debug)]
struct ModelObject {
    received_at: Instant,
    expires_at: Option<Instant>,
    /// Live ingest delivered it, so its position is known (§10.4.2).
    live: bool,
}

#[derive(Debug, Default)]
struct ModelRun {
    delivered: BTreeSet<u64>,
    received: BTreeSet<u64>,
    cursor: ObjectCursor,
}

struct Harness<'a> {
    cache: TrackCache,
    runtime: &'a tokio::runtime::Runtime,
    objects: BTreeMap<Location, ModelObject>,
    runs: BTreeMap<u64, ModelRun>,
    live_ingests: usize,
    publisher_left_at: Option<Instant>,
    eviction_generation: u64,
    _group_tokens: Vec<GroupRunsToken>,
}

impl<'a> Harness<'a> {
    fn new(runtime: &'a tokio::runtime::Runtime) -> Self {
        let cache = TrackCache::new();
        let group_tokens = (0..GROUPS)
            .map(|group_id| cache.hold_group_runs(group_id))
            .collect();
        Self {
            cache,
            runtime,
            objects: BTreeMap::new(),
            runs: (0..GROUPS)
                .map(|group_id| (group_id, ModelRun::default()))
                .collect(),
            live_ingests: 0,
            publisher_left_at: None,
            eviction_generation: 0,
            _group_tokens: group_tokens,
        }
    }

    fn insert(&mut self, at: Location, max_cache_duration: Option<Duration>, live: bool) {
        let object = CacheStamp {
            max_cache_duration,
            persist: false,
            status_may_change: false,
        }
        .apply(stream_object(at.group_id, at.object_id));
        let model = ModelObject {
            received_at: object.received_at,
            expires_at: max_cache_duration.map(|duration| object.received_at + duration),
            live,
        };
        let _ = if live {
            self.cache.insert_live(object)
        } else {
            self.cache.insert(object)
        };
        self.objects.entry(at).or_insert(model).live |= live;
        let run = self
            .runs
            .get_mut(&at.group_id)
            .unwrap_or_else(|| unreachable!("the model holds every group"));
        run.delivered.insert(at.object_id);
    }

    fn apply(&mut self, operation: &Operation) -> Result<(), TestCaseError> {
        match *operation {
            Operation::Insert {
                at,
                max_cache_duration,
                live,
            } => self.insert(at, max_cache_duration, live),
            Operation::BeginLiveIngest => {
                self.cache.begin_live_ingest();
                self.live_ingests += 1;
            }
            Operation::EndLiveIngest => {
                if self.live_ingests > 0 {
                    self.cache.end_live_ingest();
                    self.live_ingests -= 1;
                }
            }
            Operation::PublisherLeft => {
                self.cache.publisher_left();
                self.publisher_left_at = Some(Instant::now());
            }
            Operation::PublisherStarted => {
                self.cache
                    .publisher_started(SessionId::new(1), TrackProperties::default());
                self.publisher_left_at = None;
            }
            Operation::Advance(duration) => self.runtime.block_on(tokio::time::advance(duration)),
            Operation::Evict => {
                self.cache.evict(TTL);
                self.evict();
            }
            Operation::Read => self.read_all()?,
        }
        Ok(())
    }

    fn evict(&mut self) {
        let now = Instant::now();
        let live = self.live_ingests > 0;
        // A late subscriber joins a live track at its newest object (§9.8).
        let newest_of_live_track = live
            .then(|| self.objects.last_key_value().map(|(at, _)| *at))
            .flatten();
        let purge = !live
            && self
                .publisher_left_at
                .is_some_and(|left_at| now.duration_since(left_at) >= PUBLISHER_GONE_GRACE);
        if purge {
            self.publisher_left_at = None;
        }
        let removed: Vec<Location> = self
            .objects
            .iter()
            .filter(|(at, object)| {
                purge
                    || match object.expires_at {
                        // MAX_CACHE_DURATION replaces the TTL (§9.2.1.3).
                        Some(expires_at) => now >= expires_at,
                        None => {
                            now.duration_since(object.received_at) > TTL
                                && Some(**at) != newest_of_live_track
                        }
                    }
            })
            .map(|(at, _)| *at)
            .collect();
        for at in &removed {
            self.objects.remove(at);
        }
        if !removed.is_empty() {
            self.eviction_generation += 1;
        }
    }

    fn read_all(&mut self) -> Result<(), TestCaseError> {
        for group_id in 0..GROUPS {
            let run = &self.runs[&group_id];
            let from = run.cursor;
            let next = pin!(
                self.cache
                    .next_subgroup_object_or_wait(stream_key(group_id), 0, from,)
            );
            let actual = match next.poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Pending => Next::Waits,
                Poll::Ready(Ok(other)) => Next::from(other),
                Poll::Ready(Err(error)) => {
                    return Err(TestCaseError::fail(format!("malformed track: {error:?}")));
                }
            };
            match actual {
                Next::Object(object_id) => {
                    let at = location(group_id, object_id);
                    prop_assert!(
                        self.objects.get(&at).is_some_and(|object| {
                            object
                                .expires_at
                                .is_none_or(|expires_at| Instant::now() < expires_at)
                        }),
                        "returned uncached or expired object {:?}",
                        at
                    );
                    prop_assert!(
                        run.delivered.contains(&object_id),
                        "returned object {:?} that was never inserted",
                        at
                    );
                    prop_assert!(
                        !run.received.contains(&object_id),
                        "reader received object {:?} twice",
                        at
                    );
                    let run = self
                        .runs
                        .get_mut(&group_id)
                        .unwrap_or_else(|| unreachable!("the model holds every group"));
                    run.received.insert(object_id);
                    run.cursor = ObjectCursor::after(object_id);
                }
                Next::Evicted(resume_from) => {
                    let missed_before_resume: Vec<u64> = run
                        .delivered
                        .iter()
                        .copied()
                        .filter(|&object_id| {
                            ObjectCursor::At(object_id) >= from
                                && ObjectCursor::At(object_id) < resume_from
                                && !run.received.contains(&object_id)
                        })
                        .collect();
                    prop_assert!(
                        !missed_before_resume.is_empty(),
                        "Evicted({resume_from:?}) at {from:?} without a missed object of group {group_id}"
                    );
                    let run = self
                        .runs
                        .get_mut(&group_id)
                        .unwrap_or_else(|| unreachable!("the model holds every group"));
                    run.cursor = resume_from;
                }
                Next::Finished => {
                    let missed: Vec<u64> = run
                        .delivered
                        .iter()
                        .copied()
                        .filter(|&object_id| {
                            ObjectCursor::At(object_id) >= from
                                && !run.received.contains(&object_id)
                        })
                        .collect();
                    prop_assert!(
                        missed.is_empty(),
                        "Finished at {from:?} for group {group_id} after missing {missed:?}"
                    );
                }
                Next::Aborted => {}
                Next::Waits => {}
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), TestCaseError> {
        let cached: Vec<Location> = self.cache.read().objects().keys().copied().collect();
        prop_assert_eq!(
            cached,
            self.objects.keys().copied().collect::<Vec<_>>(),
            "cached objects"
        );
        prop_assert_eq!(
            self.cache.occupancy(),
            CacheOccupancy {
                objects: self.objects.len() as u64,
                payload_bytes: self.objects.len() as u64 * PAYLOAD_LEN,
            }
        );
        prop_assert_eq!(
            self.cache.eviction_generation(),
            self.eviction_generation,
            "eviction generation"
        );
        prop_assert_eq!(self.cache.is_removable(TTL), self.objects.is_empty());
        for group_id in 0..GROUPS {
            for object_id in OBJECT_IDS {
                let at = location(group_id, object_id);
                prop_assert_eq!(
                    self.cache.covers(at, location(group_id, object_id + 1)),
                    self.objects.get(&at).is_some_and(|object| object.live),
                    "knowledge of {:?}",
                    at
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Object(u64),
    Evicted(ObjectCursor),
    Finished,
    Aborted,
    Waits,
}

impl From<NextObject> for Next {
    fn from(next: NextObject) -> Self {
        match next {
            NextObject::Object(object) => Self::Object(object.object.location.object_id),
            NextObject::Evicted { resume_from } => Self::Evicted(resume_from),
            NextObject::Finished => Self::Finished,
            NextObject::Aborted => Self::Aborted,
            other => unreachable!("no object is arriving: {other:?}"),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn eviction_keeps_what_the_model_keeps_over_any_sequence(
        operations in vec(operation(), 1..60)
    ) {
        // Arrange: operations advance the paused clock
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let mut harness = Harness::new(&runtime);

        for operation in &operations {
            // Act
            harness.apply(operation)?;

            // Assert
            harness.check()?;
        }
    }
}

#[derive(Clone, Debug)]
enum IndexOperation {
    Insert {
        at: Location,
        payload: bool,
        persist: bool,
    },
    Stored(Location),
    EvictForMemoryCap,
    Advance(Duration),
    Evict,
}

fn index_operation() -> impl Strategy<Value = IndexOperation> {
    prop_oneof![
        6 => (at(), any::<bool>(), any::<bool>()).prop_map(|(at, payload, persist)| {
            IndexOperation::Insert { at, payload, persist }
        }),
        2 => at().prop_map(IndexOperation::Stored),
        4 => Just(IndexOperation::EvictForMemoryCap),
        1 => duration().prop_map(IndexOperation::Advance),
        1 => Just(IndexOperation::Evict),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn the_payload_and_status_indexes_match_the_objects_over_any_sequence(
        operations in vec(index_operation(), 1..60)
    ) {
        // Arrange: operations advance the paused clock
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let cache = TrackCache::new();

        for operation in operations {
            // Act
            match operation {
                IndexOperation::Insert { at, payload, persist } => {
                    let mut object = stream_object(at.group_id, at.object_id);
                    if !payload {
                        object.object.payload = Bytes::new();
                    }
                    let stamp = CacheStamp {
                        max_cache_duration: None,
                        persist,
                        status_may_change: false,
                    };
                    // A conflicting duplicate is refused and changes nothing.
                    let _ = cache.insert(stamp.apply(object));
                }
                IndexOperation::Stored(at) => {
                    cache.record_stored(at, StoredPayload::unwritten(PAYLOAD_LEN as usize));
                }
                IndexOperation::EvictForMemoryCap => {
                    cache.evict_one_for_memory_cap();
                }
                IndexOperation::Advance(duration) => {
                    runtime.block_on(tokio::time::advance(duration));
                }
                IndexOperation::Evict => cache.evict(TTL),
            }

            // Assert
            prop_assert!(cache.read().indexes_match_objects());
        }
    }
}
