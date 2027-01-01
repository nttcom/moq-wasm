use std::{
    collections::{BTreeMap, BTreeSet},
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use moqt::object::Location;
use proptest::{
    collection::{btree_map, vec},
    prelude::*,
    sample::select,
};
use tokio::sync::broadcast::Receiver;

use crate::modules::{
    data_plane::cache::{
        subgroup_key::SubgroupKey,
        track_cache::{
            GroupRunsToken, NextObject, OpenSubgroupGuard, SubgroupRun, TrackCache, location,
        },
    },
    domain::{object_cursor::ObjectCursor, session_peer::SessionPeer},
    test_support::relay_harness::fixtures::cached_object::{
        stream_object_in_subgroup, subgroup_key as key,
    },
};

const GROUP_IDS: [u64; 3] = [0, u64::MAX - 1, u64::MAX];
const SUBGROUPS: u64 = 2;
const STREAMS: usize = 4;
const LAST_SEQUENCE: u64 = 5;
const TOP: u64 = u64::MAX - SUBGROUPS + 1;
const MIDDLE: u64 = SUBGROUPS * LAST_SEQUENCE;
const TTL: Duration = Duration::from_secs(10);

fn publisher_peer(stream: usize) -> SessionPeer {
    if stream.is_multiple_of(2) {
        SessionPeer::Client
    } else {
        SessionPeer::Relay
    }
}

fn positions() -> impl Iterator<Item = u64> {
    (0..=MIDDLE).chain(TOP..=u64::MAX)
}

fn object_id(subgroup_id: u64, sequence: u64) -> u64 {
    if sequence == LAST_SEQUENCE {
        TOP + subgroup_id
    } else {
        SUBGROUPS * sequence + subgroup_id
    }
}

fn end_of(group_id: u64, position: u64) -> Location {
    match position {
        MIDDLE => location(group_id, TOP),
        u64::MAX => location(group_id, 0),
        _ => location(group_id, position + 1),
    }
}

#[derive(Clone, Debug)]
enum Operation {
    Open {
        stream: usize,
        group_id: u64,
        subgroup_id: u64,
    },
    Deliver {
        stream: usize,
        step: u64,
    },
    Finish {
        stream: usize,
    },
    Reset {
        stream: usize,
    },
    Fill {
        group_id: u64,
        subgroup_id: u64,
        sequence: u64,
    },
    Read,
    Evict,
}

fn operation() -> impl Strategy<Value = Operation> {
    let stream = 0..STREAMS;
    let step = prop_oneof![6 => Just(1u64), 2 => Just(2u64), 1 => Just(3u64)];
    prop_oneof![
        4 => (stream.clone(), select(GROUP_IDS.to_vec()), 0..SUBGROUPS).prop_map(|(stream, group_id, subgroup_id)| {
            Operation::Open { stream, group_id, subgroup_id }
        }),
        8 => (stream.clone(), step).prop_map(|(stream, step)| Operation::Deliver { stream, step }),
        3 => stream.clone().prop_map(|stream| Operation::Finish { stream }),
        2 => stream.prop_map(|stream| Operation::Reset { stream }),
        1 => (select(GROUP_IDS.to_vec()), 0..SUBGROUPS, 0..=LAST_SEQUENCE).prop_map(
            |(group_id, subgroup_id, sequence)| Operation::Fill { group_id, subgroup_id, sequence }
        ),
        3 => Just(Operation::Read),
        1 => Just(Operation::Evict),
    ]
}

#[derive(Debug)]
struct ModelOpening {
    id: u64,
    streams: Vec<SessionPeer>,
    earliest_first_object_id: Option<u64>,
    /// The first Object ID of each stream that ended with a FIN.
    finished_first_object_ids: Vec<Option<u64>>,
}

#[derive(Debug, Default)]
struct ModelRun {
    first_object_id: ObjectCursor,
    delivered: BTreeSet<u64>,
    received: BTreeSet<u64>,
    cursor: ObjectCursor,
}

#[derive(Debug)]
struct ModelSubgroup {
    opening: Option<ModelOpening>,
    finished: bool,
    aborted: bool,
    runs: Vec<ModelRun>,
}

impl Default for ModelSubgroup {
    fn default() -> Self {
        Self {
            opening: None,
            finished: false,
            aborted: false,
            runs: vec![ModelRun::default()],
        }
    }
}

impl ModelSubgroup {
    fn latest_run_start(&self) -> ObjectCursor {
        self.runs
            .last()
            .map_or_else(ObjectCursor::default, |run| run.first_object_id)
    }

    fn push_run(&mut self, first_object_id: ObjectCursor) {
        self.runs.push(ModelRun {
            first_object_id,
            ..ModelRun::default()
        });
        if let Some(run) = self.runs.last_mut() {
            run.cursor = first_object_id;
        }
    }
}

struct Stream<'a> {
    guard: OpenSubgroupGuard<'a>,
    publisher_peer: SessionPeer,
    group_id: u64,
    subgroup_id: u64,
    opening_id: Option<u64>,
    first_object_id: Option<u64>,
    last_sequence: Option<u64>,
}

struct Harness<'a> {
    cache: &'a TrackCache,
    runtime: &'a tokio::runtime::Runtime,
    subgroup_opened_receiver: Receiver<SubgroupRun>,
    streams: Vec<Option<Stream<'a>>>,
    subgroups: BTreeMap<(u64, u64), ModelSubgroup>,
    objects: BTreeSet<(u64, u64, u64)>,
    known: BTreeSet<(u64, u64)>,
    live_frontiers: BTreeMap<u64, ObjectCursor>,
    next_opening_id: u64,
    _group_tokens: BTreeMap<u64, GroupRunsToken>,
}

impl<'a> Harness<'a> {
    fn new(cache: &'a TrackCache, runtime: &'a tokio::runtime::Runtime) -> Self {
        Self {
            cache,
            runtime,
            subgroup_opened_receiver: cache.subscribe_subgroup_opened(),
            streams: (0..STREAMS).map(|_| None).collect(),
            subgroups: GROUP_IDS
                .into_iter()
                .flat_map(|group_id| (0..SUBGROUPS).map(move |subgroup_id| (group_id, subgroup_id)))
                .map(|subgroup| (subgroup, ModelSubgroup::default()))
                .collect(),
            objects: BTreeSet::new(),
            known: BTreeSet::new(),
            live_frontiers: BTreeMap::new(),
            next_opening_id: 0,
            _group_tokens: GROUP_IDS
                .into_iter()
                .map(|group_id| (group_id, cache.hold_group_runs(group_id)))
                .collect(),
        }
    }

    fn group_is_live(&self, group_id: u64) -> bool {
        (0..SUBGROUPS).any(|subgroup_id| self.subgroups[&(group_id, subgroup_id)].opening.is_some())
    }

    fn last_cached_object_id(&self, group_id: u64, subgroup_id: u64) -> Option<u64> {
        self.objects
            .range((group_id, subgroup_id, 0)..=(group_id, subgroup_id, u64::MAX))
            .next_back()
            .map(|(_, _, object_id)| *object_id)
    }

    fn apply(&mut self, operation: &Operation) -> Result<(), TestCaseError> {
        match *operation {
            Operation::Open {
                stream,
                group_id,
                subgroup_id,
            } => {
                if self.streams[stream].is_none() {
                    self.open(stream, group_id, subgroup_id)?;
                }
            }
            Operation::Deliver { stream, step } => self.deliver(stream, step),
            Operation::Finish { stream } => {
                if let Some(opened) = self.streams[stream].take() {
                    self.close(&opened, true);
                    opened.guard.finish();
                }
            }
            Operation::Reset { stream } => {
                if let Some(opened) = self.streams[stream].take() {
                    self.close(&opened, false);
                    drop(opened.guard);
                }
            }
            Operation::Fill {
                group_id,
                subgroup_id,
                sequence,
            } => {
                let object_id = object_id(subgroup_id, sequence);
                let _ =
                    self.cache
                        .insert(stream_object_in_subgroup(group_id, subgroup_id, object_id));
                self.objects.insert((group_id, subgroup_id, object_id));
                let subgroup = self
                    .subgroups
                    .get_mut(&(group_id, subgroup_id))
                    .unwrap_or_else(|| unreachable!("the model holds every subgroup"));
                let generation = subgroup
                    .runs
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, run)| run.first_object_id <= ObjectCursor::At(object_id))
                    .map_or(0, |(generation, _)| generation);
                subgroup.runs[generation].delivered.insert(object_id);
            }
            Operation::Read => self.read_all()?,
            Operation::Evict => {
                self.runtime
                    .block_on(tokio::time::advance(TTL + Duration::from_secs(1)));
                self.cache.evict(TTL);
                for (group_id, _, object_id) in std::mem::take(&mut self.objects) {
                    self.known.remove(&(group_id, object_id));
                }
            }
        }
        Ok(())
    }

    fn open(
        &mut self,
        stream: usize,
        group_id: u64,
        subgroup_id: u64,
    ) -> Result<(), TestCaseError> {
        let publisher_peer = publisher_peer(stream);
        let guard = self
            .cache
            .open_subgroup_from(key(group_id, subgroup_id), publisher_peer);
        let announced = self.subgroup_opened_receiver.try_recv().ok();
        let after_cached_objects = self
            .last_cached_object_id(group_id, subgroup_id)
            .map_or(ObjectCursor::default(), ObjectCursor::after);
        let group_was_live = self.group_is_live(group_id);
        let subgroup = self
            .subgroups
            .get_mut(&(group_id, subgroup_id))
            .unwrap_or_else(|| unreachable!("the model holds every subgroup"));
        let opening_id = if subgroup.finished {
            None
        } else {
            if subgroup.opening.is_none() && subgroup.aborted {
                subgroup.aborted = false;
                let start = after_cached_objects.max(subgroup.latest_run_start());
                subgroup.push_run(start);
            }
            let opening = subgroup.opening.get_or_insert_with(|| {
                self.next_opening_id += 1;
                ModelOpening {
                    id: self.next_opening_id,
                    streams: Vec::new(),
                    earliest_first_object_id: None,
                    finished_first_object_ids: Vec::new(),
                }
            });
            opening.streams.push(publisher_peer);
            Some(opening.id)
        };
        let generation = subgroup.runs.len() - 1;
        let expected = opening_id.map(|_| SubgroupRun {
            key: key(group_id, subgroup_id),
            generation,
            first_object_id: subgroup.latest_run_start(),
        });
        prop_assert_eq!(announced, expected, "run announced on opening");
        if !group_was_live && opening_id.is_some() {
            self.live_frontiers
                .insert(group_id, ObjectCursor::default());
        }
        self.streams[stream] = Some(Stream {
            guard,
            publisher_peer,
            group_id,
            subgroup_id,
            opening_id,
            first_object_id: None,
            last_sequence: None,
        });
        Ok(())
    }

    fn deliver(&mut self, stream: usize, step: u64) {
        let Some(opened) = self.streams[stream].as_mut() else {
            return;
        };
        let sequence = opened.last_sequence.map_or(step - 1, |last| last + step);
        if sequence > LAST_SEQUENCE {
            return;
        }
        let (group_id, subgroup_id) = (opened.group_id, opened.subgroup_id);
        let object_id = object_id(subgroup_id, sequence);
        let _ = opened
            .guard
            .insert(stream_object_in_subgroup(group_id, subgroup_id, object_id));
        opened.last_sequence = Some(sequence);
        if opened.first_object_id.is_none() {
            opened.first_object_id = Some(object_id);
            let subgroup = self
                .subgroups
                .get_mut(&(group_id, subgroup_id))
                .unwrap_or_else(|| unreachable!("the model holds every subgroup"));
            if let Some(opening) = subgroup
                .opening
                .as_mut()
                .filter(|opening| Some(opening.id) == opened.opening_id)
            {
                opening.earliest_first_object_id = Some(
                    opening
                        .earliest_first_object_id
                        .map_or(object_id, |earliest| earliest.min(object_id)),
                );
            }
        }
        self.objects.insert((group_id, subgroup_id, object_id));
        let subgroup = self
            .subgroups
            .get_mut(&(group_id, subgroup_id))
            .unwrap_or_else(|| unreachable!("the model holds every subgroup"));
        let generation = subgroup
            .runs
            .iter()
            .enumerate()
            .rev()
            .find(|(_, run)| run.first_object_id <= ObjectCursor::At(object_id))
            .map_or(0, |(generation, _)| generation);
        subgroup.runs[generation].delivered.insert(object_id);
        // A live object proves only its own position (§10.4.2).
        self.known.insert((group_id, object_id));
        if let Some(frontier) = self.live_frontiers.get_mut(&group_id) {
            *frontier = (*frontier).max(ObjectCursor::after(object_id));
        }
    }

    fn close(&mut self, stream: &Stream<'_>, fin: bool) {
        let group_id = stream.group_id;
        let another_delivered_nothing = self.streams.iter().flatten().any(|other| {
            other.opening_id == stream.opening_id
                && (other.group_id, other.subgroup_id) == (group_id, stream.subgroup_id)
                && other.first_object_id.is_none()
        });
        let subgroup = self
            .subgroups
            .get_mut(&(group_id, stream.subgroup_id))
            .unwrap_or_else(|| unreachable!("the model holds every subgroup"));
        let Some(opening) = subgroup
            .opening
            .as_mut()
            .filter(|opening| Some(opening.id) == stream.opening_id)
        else {
            return;
        };
        let closed = opening
            .streams
            .iter()
            .position(|peer| *peer == stream.publisher_peer)
            .unwrap_or_else(|| unreachable!("the opening lists every open stream"));
        opening.streams.swap_remove(closed);
        if fin {
            opening
                .finished_first_object_ids
                .push(stream.first_object_id);
        }
        // Any close completes the subgroup once some FIN, of this stream or an
        // earlier one, is known to cover it.
        let completes = opening.finished_first_object_ids.iter().any(|&first| {
            first == Some(0)
                || !another_delivered_nothing
                    && opening
                        .earliest_first_object_id
                        .is_none_or(|earliest| first.is_some_and(|first| first <= earliest))
        });
        if !opening.streams.is_empty() && !completes {
            return;
        }
        subgroup.opening = None;
        if completes {
            subgroup.finished = true;
        } else {
            subgroup.aborted = true;
        }
        if self.group_is_live(group_id) {
            return;
        }
        let frontier = self
            .live_frontiers
            .remove(&group_id)
            .unwrap_or_else(|| unreachable!("a live group has a frontier"));
        let group_aborted =
            (0..SUBGROUPS).any(|subgroup_id| self.subgroups[&(group_id, subgroup_id)].aborted);
        if !group_aborted && frontier > ObjectCursor::At(0) {
            self.known.extend(
                positions()
                    .filter(|position| ObjectCursor::At(*position) >= frontier)
                    .map(|position| (group_id, position)),
            );
        }
    }

    fn read_all(&mut self) -> Result<(), TestCaseError> {
        let subgroups: Vec<_> = self.subgroups.keys().copied().collect();
        for (group_id, subgroup_id) in subgroups {
            let generations = self.subgroups[&(group_id, subgroup_id)].runs.len();
            for generation in 0..generations {
                let subgroup = &self.subgroups[&(group_id, subgroup_id)];
                let run = &subgroup.runs[generation];
                let from = run.cursor;
                let next_for = |subscriber_peer| {
                    let key = key(group_id, subgroup_id);
                    poll_next_for(self.cache, key, generation, from, subscriber_peer)
                };
                let actual = next_for(SessionPeer::Client);
                let left_to_relays = subgroup
                    .opening
                    .as_ref()
                    .is_some_and(|opening| !opening.streams.contains(&SessionPeer::Client));
                let expected_for_relay = if actual == Next::Waits && left_to_relays {
                    &Next::Aborted
                } else {
                    &actual
                };
                prop_assert_eq!(&next_for(SessionPeer::Relay), expected_for_relay);
                let is_latest = generation + 1 == subgroup.runs.len();
                let finished_or_open =
                    is_latest && (subgroup.finished || subgroup.opening.is_some());
                match actual {
                    Next::Object(object_id) => {
                        prop_assert_eq!(
                            run.delivered
                                .iter()
                                .find(|&&id| ObjectCursor::At(id) >= from),
                            Some(&object_id),
                            "reader skipped an unreported loss"
                        );
                        prop_assert!(
                            self.objects.contains(&(group_id, subgroup_id, object_id)),
                            "returned uncached object {object_id} of group {group_id} subgroup {subgroup_id}"
                        );
                        prop_assert!(
                            run.delivered.contains(&object_id),
                            "returned object {object_id} not delivered to run {generation}"
                        );
                        prop_assert!(
                            run.first_object_id <= ObjectCursor::At(object_id),
                            "returned object {object_id} before run {generation}"
                        );
                        if let Some(next_run) = subgroup.runs.get(generation + 1) {
                            prop_assert!(
                                ObjectCursor::At(object_id) < next_run.first_object_id,
                                "returned object {object_id} of the next run through run {generation}"
                            );
                        }
                        prop_assert!(
                            !run.received.contains(&object_id),
                            "reader received object {object_id} twice"
                        );
                        let run = &mut self
                            .subgroups
                            .get_mut(&(group_id, subgroup_id))
                            .unwrap()
                            .runs[generation];
                        run.received.insert(object_id);
                        run.cursor = ObjectCursor::after(object_id);
                    }
                    Next::Evicted(resume_from) => {
                        let missed_before_resume: Vec<u64> = run
                            .delivered
                            .iter()
                            .copied()
                            .filter(|&id| (from..resume_from).contains(&ObjectCursor::At(id)))
                            .collect();
                        prop_assert!(
                            !missed_before_resume.is_empty(),
                            "Evicted({resume_from:?}) at {from:?} without a missed object of group {group_id} subgroup {subgroup_id} run {generation}"
                        );
                        let next_run = subgroup.runs.get(generation + 1);
                        for id in missed_before_resume {
                            let in_run = next_run
                                .is_none_or(|next| ObjectCursor::At(id) < next.first_object_id);
                            prop_assert!(
                                !in_run || !self.objects.contains(&(group_id, subgroup_id, id)),
                                "reset skipped cached object {id}"
                            );
                        }
                        let run = &mut self
                            .subgroups
                            .get_mut(&(group_id, subgroup_id))
                            .unwrap()
                            .runs[generation];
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
                            "Finished at {from:?} missed objects {missed:?} of group {group_id} subgroup {subgroup_id} run {generation}"
                        );
                    }
                    Next::Aborted => {
                        if finished_or_open {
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
                                !missed.is_empty(),
                                "Aborted returned to a reader that missed nothing of group {group_id} subgroup {subgroup_id} run {generation}"
                            );
                        }
                    }
                    Next::Waits => {}
                }
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), TestCaseError> {
        for group_id in GROUP_IDS {
            for position in positions() {
                let at = location(group_id, position);
                prop_assert_eq!(
                    self.cache.covers(at, end_of(group_id, position)),
                    self.known.contains(&(group_id, position)),
                    "knowledge of {:?}",
                    at
                );
            }
        }
        prop_assert_eq!(
            self.cache.largest_location(),
            self.objects
                .iter()
                .map(|(group_id, _, object_id)| location(*group_id, *object_id))
                .max()
        );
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

fn poll_next(cache: &TrackCache, key: SubgroupKey, generation: usize, from: ObjectCursor) -> Next {
    poll_next_for(cache, key, generation, from, SessionPeer::Client)
}

fn poll_next_for(
    cache: &TrackCache,
    key: SubgroupKey,
    generation: usize,
    from: ObjectCursor,
    subscriber_peer: SessionPeer,
) -> Next {
    let next = pin!(cache.next_subgroup_object_for(key, generation, from, subscriber_peer));
    match next.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Pending => Next::Waits,
        Poll::Ready(Ok(NextObject::Object(object))) => {
            Next::Object(object.object.location.object_id)
        }
        Poll::Ready(Ok(NextObject::Evicted { resume_from })) => Next::Evicted(resume_from),
        Poll::Ready(Ok(NextObject::Finished)) => Next::Finished,
        Poll::Ready(Ok(NextObject::Aborted)) => Next::Aborted,
        Poll::Ready(other) => {
            unreachable!("no object is arriving and the track is well formed: {other:?}")
        }
    }
}

fn run_sequence(operations: &[Operation]) -> Result<(), TestCaseError> {
    // Arrange: eviction advances the paused clock
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let _runtime = runtime.enter();
    let cache = TrackCache::new();
    let mut harness = Harness::new(&cache, &runtime);
    for operation in operations {
        // Act
        harness.apply(operation)?;

        // Assert
        harness.check()?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn the_cache_keeps_its_subgroup_bookkeeping_over_any_stream_sequence(
        operations in vec(operation(), 1..60)
    ) {
        // Arrange: eviction advances the paused clock
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let cache = TrackCache::new();
        let mut harness = Harness::new(&cache, &runtime);

        for operation in &operations {
            // Act
            harness.apply(operation)?;

            // Assert
            harness.check()?;
        }
    }
}

#[derive(Clone, Debug)]
enum Lifecycle {
    Open {
        stream: usize,
        group_id: u64,
        subgroup_id: u64,
    },
    Deliver {
        stream: usize,
    },
    Finish {
        stream: usize,
    },
    Reset {
        stream: usize,
    },
    Hold {
        group_id: u64,
    },
    Release {
        group_id: u64,
    },
    Evict,
}

fn lifecycle() -> impl Strategy<Value = Lifecycle> {
    let stream = 0..STREAMS;
    let group_id = select(GROUP_IDS.to_vec());
    prop_oneof![
        4 => (stream.clone(), group_id.clone(), 0..SUBGROUPS).prop_map(|(stream, group_id, subgroup_id)| {
            Lifecycle::Open { stream, group_id, subgroup_id }
        }),
        2 => stream.clone().prop_map(|stream| Lifecycle::Deliver { stream }),
        1 => stream.clone().prop_map(|stream| Lifecycle::Finish { stream }),
        3 => stream.prop_map(|stream| Lifecycle::Reset { stream }),
        1 => group_id.clone().prop_map(|group_id| Lifecycle::Hold { group_id }),
        1 => group_id.prop_map(|group_id| Lifecycle::Release { group_id }),
        3 => Just(Lifecycle::Evict),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn a_run_generation_never_returns_for_a_subgroup(
        operations in vec(lifecycle(), 1..60)
    ) {
        // Arrange: eviction advances the paused clock
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let cache = TrackCache::new();
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        let mut streams: Vec<Option<(u64, OpenSubgroupGuard<'_>)>> =
            (0..STREAMS).map(|_| None).collect();
        let mut held = BTreeMap::new();
        // Per subgroup: its last run, and whether its group was forgotten since.
        let mut latest: BTreeMap<(u64, u64), (SubgroupRun, bool)> = BTreeMap::new();
        let mut next_object_id = 0;

        for operation in operations {
            // Act
            match operation {
                Lifecycle::Open { stream, group_id, subgroup_id } => {
                    if streams[stream].is_some() {
                        continue;
                    }
                    let guard = cache.open_subgroup(key(group_id, subgroup_id));
                    streams[stream] = Some((group_id, guard));
                    let Ok(run) = subgroup_opened_receiver.try_recv() else {
                        continue;
                    };
                    let earlier = latest.insert((group_id, subgroup_id), (run, false));

                    // Assert
                    let Some((earlier, forgotten)) = earlier else {
                        continue;
                    };
                    if forgotten {
                        prop_assert!(run.generation > earlier.generation, "{run:?} after {earlier:?}");
                        prop_assert_eq!(
                            poll_next(&cache, run.key, earlier.generation, ObjectCursor::At(0)),
                            Next::Aborted,
                            "a reader of a forgotten run reads nothing of the new one"
                        );
                    } else {
                        prop_assert!(run.generation >= earlier.generation, "{run:?} after {earlier:?}");
                    }
                }
                Lifecycle::Deliver { stream } => {
                    if let Some((group_id, guard)) = &streams[stream] {
                        let SubgroupKey::Stream { subgroup_id, .. } = guard.key else {
                            unreachable!("only Stream subgroups are opened");
                        };
                        next_object_id += 1;
                        let _ = guard.insert(stream_object_in_subgroup(
                            *group_id,
                            subgroup_id,
                            next_object_id,
                        ));
                    }
                }
                Lifecycle::Finish { stream } => {
                    if let Some((_, guard)) = streams[stream].take() {
                        guard.finish();
                    }
                }
                Lifecycle::Reset { stream } => drop(streams[stream].take()),
                Lifecycle::Hold { group_id } => {
                    held.insert(group_id, cache.hold_group_runs(group_id));
                }
                Lifecycle::Release { group_id } => {
                    held.remove(&group_id);
                }
                Lifecycle::Evict => {
                    runtime.block_on(tokio::time::advance(TTL + Duration::from_secs(1)));
                    cache.evict(TTL);
                    // Every object expired: what no stream feeds and no reader
                    // holds is forgotten.
                    for ((group_id, _), (_, forgotten)) in &mut latest {
                        *forgotten |= !held.contains_key(group_id)
                            && !streams.iter().flatten().any(|(open, _)| open == group_id);
                    }
                }
            }
        }
    }
}

#[test]
fn a_finished_run_does_not_reset_a_reader_that_received_every_object() {
    // Arrange: reader receives 0 and 2, then the finished group is evicted
    let operations = [
        Operation::Open {
            stream: 0,
            group_id: 0,
            subgroup_id: 0,
        },
        Operation::Deliver { stream: 0, step: 1 },
        Operation::Read,
        Operation::Deliver { stream: 0, step: 1 },
        Operation::Read,
        Operation::Finish { stream: 0 },
        Operation::Evict,
        Operation::Read,
    ];

    // Act / Assert
    if let Err(error) = run_sequence(&operations) {
        panic!("{error:?}");
    }
}

#[test]
fn a_finished_run_does_not_finish_a_reader_that_missed_an_evicted_object() {
    // Arrange: reader receives 0, object 2 is evicted before the reader asks for it
    let operations = [
        Operation::Open {
            stream: 0,
            group_id: 0,
            subgroup_id: 0,
        },
        Operation::Deliver { stream: 0, step: 1 },
        Operation::Read,
        Operation::Deliver { stream: 0, step: 1 },
        Operation::Finish { stream: 0 },
        Operation::Evict,
        Operation::Read,
        Operation::Read,
    ];

    // Act / Assert
    if let Err(error) = run_sequence(&operations) {
        panic!("{error:?}");
    }
}

#[test]
fn a_reopened_run_does_not_reset_after_reading_its_first_object() {
    // Arrange: run 0 aborts with 0 and 2, both evicted while subgroup 1 keeps
    // the group live; run 1 receives 0
    let operations = [
        Operation::Open {
            stream: 0,
            group_id: 0,
            subgroup_id: 1,
        },
        Operation::Open {
            stream: 1,
            group_id: 0,
            subgroup_id: 0,
        },
        Operation::Deliver { stream: 1, step: 1 },
        Operation::Deliver { stream: 1, step: 1 },
        Operation::Reset { stream: 1 },
        Operation::Evict,
        Operation::Open {
            stream: 2,
            group_id: 0,
            subgroup_id: 0,
        },
        Operation::Deliver { stream: 2, step: 1 },
        Operation::Read,
        Operation::Read,
    ];

    // Act / Assert
    if let Err(error) = run_sequence(&operations) {
        panic!("{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn refilling_the_last_eviction_preserves_earlier_loss() {
    // Arrange
    let cache = TrackCache::new();
    let _token = cache.hold_group_runs(0);
    let subgroup = key(0, 0);
    let guard = cache.open_subgroup(subgroup);
    for id in [0, 1] {
        guard.insert(stream_object_in_subgroup(0, 0, id)).unwrap();
    }
    tokio::time::advance(TTL + Duration::from_secs(1)).await;
    cache.evict(TTL);
    assert_eq!(cache.largest_location(), None);

    // Act
    cache.insert(stream_object_in_subgroup(0, 0, 1)).unwrap();
    guard.finish();

    // Assert
    let next = |id| poll_next(&cache, subgroup, 0, ObjectCursor::At(id));
    assert_eq!(next(0), Next::Evicted(ObjectCursor::At(1)));
    assert_eq!(next(1), Next::Object(1));
    assert_eq!(next(2), Next::Finished);
}

proptest! {
    #[test]
    fn refills_bound_each_loss_report(
        objects in btree_map(select(positions().collect::<Vec<_>>()), any::<bool>(), 1..=10),
    ) {
        // Arrange
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let cache = TrackCache::new();
        let _token = cache.hold_group_runs(0);
        for &id in objects.keys() {
            cache.insert(stream_object_in_subgroup(0, 0, id)).unwrap();
        }
        runtime.block_on(tokio::time::advance(TTL + Duration::from_secs(1)));
        cache.evict(TTL);

        // Act
        for (&id, &restore) in &objects {
            if restore {
                cache.insert(stream_object_in_subgroup(0, 0, id)).unwrap();
            }
        }

        // Assert
        for from in positions() {
            let mut pending = objects.range(from..);
            let expected = match pending.next() {
                None => Next::Finished,
                Some((&id, true)) => Next::Object(id),
                Some((&id, false)) => {
                    let last = pending
                        .take_while(|(_, restored)| !**restored)
                        .map(|(&id, _)| id)
                        .last()
                        .unwrap_or(id);
                    Next::Evicted(ObjectCursor::after(last))
                }
            };
            prop_assert_eq!(poll_next(&cache, key(0, 0), 0, ObjectCursor::At(from)), expected);
        }
    }
}
