use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use moqt::{object::Location, subscribe::FilterType};
use proptest::{collection::vec, option, prelude::*, test_runner::TestCaseError};

use crate::modules::{
    data_plane::cache::{subgroup_key::SubgroupKey, track_cache::OpenSubgroupGuard},
    domain::{delivery_control::DeliveryControl, publish_done_reason::PublishDoneReason},
    test_support::relay_harness::{
        EgressRunnerHandle, RelayHarness, Sent,
        fixtures::{
            cached_object::{datagram_object, stream_key, stream_object},
            location,
        },
    },
};

const GROUPS: u64 = 5;
const DATAGRAMS_PER_GROUP: u64 = 4;
/// Above every datagram of its group, so a stream object never takes a
/// datagram's Location.
const STREAM_OBJECT_ID: u64 = DATAGRAMS_PER_GROUP;
const SETTLE: Duration = Duration::from_millis(1);

#[derive(Clone, Debug)]
enum Operation {
    /// A datagram arrives; its group opens when it is not open. `settled`
    /// lets egress finish before the next operation.
    Arrive {
        at: Location,
        settled: bool,
    },
    Close {
        group_id: u64,
        finished: bool,
    },
    /// A Subgroup stream of one object opens and ends.
    Stream {
        group_id: u64,
    },
    /// A draft-18 FETCH fills a datagram of a group that has begun.
    Fetch(Location),
    /// The relay evicts its oldest object, but not the newest of a live track.
    Evict,
    /// The control plane reads the Largest Object for the update it applies next.
    ReadLargest,
    Forward(bool),
    Start(Location),
    /// The last group included; `None` is open-ended.
    EndGroup(Option<u64>),
    Priority(u8),
    EndUpstream,
}

fn at() -> impl Strategy<Value = Location> {
    (0..GROUPS, 0..DATAGRAMS_PER_GROUP)
        .prop_map(|(group_id, object_id)| location(group_id, object_id))
}

fn arrival() -> impl Strategy<Value = Operation> {
    prop_oneof![
        12 => (at(), prop::bool::weighted(0.7))
            .prop_map(|(at, settled)| Operation::Arrive { at, settled }),
        4 => (0..GROUPS, any::<bool>())
            .prop_map(|(group_id, finished)| Operation::Close { group_id, finished }),
        1 => (0..=GROUPS).prop_map(|group_id| Operation::Stream { group_id }),
    ]
}

fn operation() -> impl Strategy<Value = Operation> {
    prop_oneof![
        34 => arrival(),
        6 => at().prop_map(Operation::Fetch),
        3 => Just(Operation::Evict),
        4 => Just(Operation::ReadLargest),
        6 => any::<bool>().prop_map(Operation::Forward),
        4 => at().prop_map(Operation::Start),
        2 => option::of(0..GROUPS).prop_map(Operation::EndGroup),
        2 => any::<u8>().prop_map(Operation::Priority),
        1 => Just(Operation::EndUpstream),
    ]
}

#[derive(Clone, Debug)]
struct Sequence {
    /// What arrived before the subscription.
    before: Vec<Operation>,
    /// How many of `before` the Largest Object at the subscription covers.
    largest_after: usize,
    start_group: u64,
    end_group: Option<u64>,
    operations: Vec<Operation>,
}

fn sequence() -> impl Strategy<Value = Sequence> {
    (
        vec(arrival(), 0..6),
        0..6usize,
        0..GROUPS,
        option::weighted(0.3, 0..GROUPS),
        vec(operation(), 1..40),
    )
        .prop_map(
            |(before, largest_after, start_group, end_group, operations)| Sequence {
                largest_after: largest_after.min(before.len()),
                before,
                start_group,
                end_group,
                operations,
            },
        )
}

fn past(largest: Option<Location>) -> Option<Location> {
    largest.map(|largest| location(largest.group_id, largest.object_id + 1))
}

/// The datagrams the relay must deliver. By draft-14 §9.7 and draft-18 §5.1.2
/// and §10.9.1 that is every datagram at or after its Start and up to its End Group
/// that arrives while Forward is 1. A datagram that arrived while its group
/// was held back (Forward 0, or a Start past the group) is owed once an
/// update lets the group in again, when it lies past the Largest Object of
/// that update and its group stayed open.
/// Other datagrams in range may be sent or not.
struct Model {
    forward: bool,
    start: Location,
    /// The first group past the subscription.
    end: Option<u64>,
    /// Where a group not delivered yet starts: the Start, or just past the
    /// Largest Object of the update that last restarted delivery.
    floor: Location,
    /// Nothing before it may be sent.
    lowest: Location,
    /// No group is taken up any more: a group past the End Group began.
    over: bool,
    updated_since_over: bool,
    upstream_ended: bool,
    /// The open groups and the number of their run.
    runs: BTreeMap<u64, u32>,
    run_count: u32,
    /// The runs delivering when the schedule was over, which go on until
    /// their group closes.
    delivering_when_over: BTreeSet<(u64, u32)>,
    groups: BTreeSet<u64>,
    arrived: BTreeSet<Location>,
    evicted: BTreeSet<Location>,
    /// Datagrams of a held group, with the run they arrived in.
    held: Vec<(Location, u32)>,
    owed: BTreeSet<Location>,
    sent: BTreeSet<Location>,
    publish_done: bool,
}

impl Model {
    fn subscribed(
        start: Location,
        end: Option<u64>,
        largest: Option<Location>,
        before: &Arrivals,
    ) -> Self {
        let floor = start.max(past(largest).unwrap_or(start));
        let mut model = Self {
            forward: true,
            start,
            end,
            floor,
            lowest: floor,
            over: false,
            updated_since_over: false,
            upstream_ended: false,
            runs: before.runs.clone(),
            run_count: before.run_count,
            delivering_when_over: BTreeSet::new(),
            groups: before.groups.clone(),
            arrived: before.arrived.clone(),
            evicted: BTreeSet::new(),
            held: Vec::new(),
            owed: BTreeSet::new(),
            sent: BTreeSet::new(),
            publish_done: false,
        };
        model.owed = (model.arrived.iter().copied())
            .filter(|at| model.delivers(*at))
            .collect();
        model.end_the_schedule_past_the_range();
        model
    }

    fn in_range(&self, group_id: u64) -> bool {
        self.end.is_none_or(|end| group_id < end)
    }

    fn delivers(&self, at: Location) -> bool {
        self.forward && at >= self.floor && self.in_range(at.group_id)
    }

    fn holds(&self, group_id: u64) -> bool {
        !self.forward || group_id < self.start.group_id
    }

    fn end_the_schedule_past_the_range(&mut self) {
        let Some(end) = self.end else {
            return;
        };
        if self.over || (self.floor.group_id < end && self.groups.range(end..).next().is_none()) {
            return;
        }
        self.over = true;
        self.updated_since_over = false;
        self.delivering_when_over = (self.runs.iter())
            .filter(|(group_id, _)| self.delivers(location(**group_id, u64::MAX)))
            .map(|(group_id, run)| (*group_id, *run))
            .collect();
    }

    fn begin(&mut self, group_id: u64) {
        self.groups.insert(group_id);
        self.end_the_schedule_past_the_range();
    }

    fn arrive(&mut self, at: Location) {
        if !self.runs.contains_key(&at.group_id) {
            self.run_count += 1;
            self.runs.insert(at.group_id, self.run_count);
        }
        self.begin(at.group_id);
        if !self.arrived.insert(at) || self.upstream_ended {
            return;
        }
        let run = self.runs[&at.group_id];
        let goes_on = !self.over
            || (!self.updated_since_over
                && self.delivering_when_over.contains(&(at.group_id, run)));
        if goes_on && self.delivers(at) {
            self.owed.insert(at);
        } else if !self.over && self.in_range(at.group_id) && self.holds(at.group_id) {
            self.held.push((at, run));
        }
    }

    fn evict(&mut self, cached: &BTreeSet<Location>, cached_groups: &[u64]) {
        self.evicted
            .extend(self.arrived.difference(cached).copied());
        self.held.retain(|(at, _)| cached.contains(at));
        self.groups
            .retain(|group_id| cached_groups.contains(group_id));
    }

    fn close(&mut self, group_id: u64) {
        if let Some(closed) = self.runs.remove(&group_id) {
            self.held.retain(|(_, run)| *run != closed);
        }
    }

    fn update(
        &mut self,
        forward: bool,
        start: Location,
        end: Option<u64>,
        largest: Option<Location>,
    ) {
        let resumes = !self.forward && forward;
        let restarts = resumes || start < self.start;
        (self.forward, self.start, self.end) = (forward, start, end);
        self.updated_since_over = true;
        if restarts {
            let floor = start.max(past(largest).unwrap_or(start));
            self.lowest = self.lowest.min(floor);
            if resumes {
                self.lowest = self.lowest.max(past(largest).unwrap_or(self.lowest));
            }
            self.floor = floor;
        } else {
            self.floor = self.floor.max(start);
        }
        if restarts && forward && !self.over {
            let held = std::mem::take(&mut self.held);
            for (at, run) in held {
                if !self.delivers(at) {
                    self.held.push((at, run));
                } else if self.runs.get(&at.group_id) == Some(&run) {
                    self.owed.insert(at);
                }
            }
        }
        self.end_the_schedule_past_the_range();
    }

    fn end_upstream(&mut self) {
        self.upstream_ended = true;
        self.runs.clear();
        self.held.clear();
    }

    fn observe(&mut self, sent: &[Location], publish_done: bool) -> Result<(), TestCaseError> {
        for at in sent {
            prop_assert!(!self.publish_done, "{at:?} sent after PUBLISH_DONE");
            prop_assert!(self.arrived.contains(at), "{at:?} sent but never arrived");
            prop_assert!(self.sent.insert(*at), "{at:?} sent twice");
            let in_range = self.forward && *at >= self.start && self.in_range(at.group_id);
            prop_assert!(
                in_range && *at >= self.lowest,
                "{at:?} sent outside the subscription"
            );
        }
        self.publish_done |= publish_done;
        let unsent: Vec<_> = self.owed.difference(&self.sent).collect();
        prop_assert!(unsent.is_empty(), "owed datagrams not sent: {unsent:?}");
        Ok(())
    }
}

/// The arrivals of the cache, which both the subscription and what came
/// before it share.
#[derive(Default)]
struct Arrivals {
    runs: BTreeMap<u64, u32>,
    run_count: u32,
    groups: BTreeSet<u64>,
    arrived: BTreeSet<Location>,
}

impl Arrivals {
    fn apply(&mut self, operation: &Operation) {
        match *operation {
            Operation::Arrive { at, .. } => {
                self.groups.insert(at.group_id);
                if !self.runs.contains_key(&at.group_id) {
                    self.run_count += 1;
                    self.runs.insert(at.group_id, self.run_count);
                }
                self.arrived.insert(at);
            }
            Operation::Close { group_id, .. } => {
                self.runs.remove(&group_id);
            }
            Operation::Stream { group_id } => {
                self.groups.insert(group_id);
            }
            _ => unreachable!("only arrivals come before the subscription"),
        }
    }
}

struct Track<'a> {
    harness: &'a RelayHarness,
    open: BTreeMap<u64, OpenSubgroupGuard<'a>>,
}

impl Track<'_> {
    fn apply(&mut self, operation: &Operation) {
        let cache = self.harness.cache();
        match *operation {
            Operation::Arrive { at, .. } => {
                let group = self.open.entry(at.group_id).or_insert_with(|| {
                    cache.open_subgroup(SubgroupKey::Datagram {
                        group_id: at.group_id,
                    })
                });
                group
                    .insert(datagram_object(at.group_id, at.object_id))
                    .unwrap();
            }
            Operation::Close { group_id, finished } => {
                if let Some(group) = self.open.remove(&group_id)
                    && finished
                {
                    group.finish();
                }
            }
            Operation::Stream { group_id } => {
                let stream = cache.open_subgroup(stream_key(group_id));
                stream
                    .insert(stream_object(group_id, STREAM_OBJECT_ID))
                    .unwrap();
                stream.finish();
            }
            _ => unreachable!("only arrivals reach the cache"),
        }
    }
}

fn filter(start: Location, end_group: Option<u64>) -> FilterType {
    match end_group {
        Some(end_group) => FilterType::AbsoluteRange {
            location: start,
            end_group,
        },
        None => FilterType::AbsoluteStart { location: start },
    }
}

async fn settle(egress: &mut EgressRunnerHandle, model: &mut Model) -> Result<(), TestCaseError> {
    tokio::time::sleep(SETTLE).await;
    let sent: Vec<Location> = (egress.sent_so_far().into_iter())
        .filter_map(|sent| match sent {
            Sent::Datagram(object) => Some(object.location),
            _ => None,
        })
        .collect();
    model.observe(&sent, egress.publish_done_so_far().is_some())
}

fn cached(harness: &RelayHarness) -> BTreeSet<Location> {
    let payloads = harness.cache().cached_payloads();
    payloads.into_iter().map(|(at, _)| at).collect()
}

async fn run(sequence: &Sequence) -> Result<(), TestCaseError> {
    // Arrange: datagrams arrive before the subscription, some after its Largest Object was read
    let harness = RelayHarness::new();
    harness.cache().begin_live_ingest();
    let mut track = Track {
        harness: &harness,
        open: BTreeMap::new(),
    };
    let mut before = Arrivals::default();
    let mut largest = None;
    for (index, operation) in sequence.before.iter().enumerate() {
        if index == sequence.largest_after {
            largest = harness.cache().largest_location();
        }
        track.apply(operation);
        before.apply(operation);
    }
    if sequence.largest_after == sequence.before.len() {
        largest = harness.cache().largest_location();
    }
    let (mut start, mut end_group) = (location(sequence.start_group, 0), sequence.end_group);
    let (mut forward, mut priority) = (true, 128);
    let mut egress = harness
        .start_egress_with_filter(filter(start, end_group), largest)
        .await;
    let mut model = Model::subscribed(start, end_group.map(|end| end + 1), largest, &before);
    settle(&mut egress, &mut model).await?;

    // Act
    let mut read_largest = None;
    for operation in &sequence.operations {
        match *operation {
            Operation::Arrive { at, settled } => {
                // The relay knows a duplicate only while the first live copy is cached.
                if model.evicted.contains(&at) {
                    continue;
                }
                track.apply(operation);
                model.arrive(at);
                if !settled {
                    continue;
                }
            }
            Operation::Close { group_id, .. } => {
                track.apply(operation);
                model.close(group_id);
            }
            Operation::Stream { group_id } => {
                track.apply(operation);
                model.begin(group_id);
            }
            Operation::Fetch(at) => {
                if model.groups.contains(&at.group_id) {
                    let fetched = datagram_object(at.group_id, at.object_id);
                    harness.cache().insert(fetched).unwrap();
                }
            }
            Operation::Evict => {
                settle(&mut egress, &mut model).await?;
                harness.cache().evict_oldest_payload_for_memory_cap();
                model.evict(&cached(&harness), &harness.cache().groups_at_or_after(0));
            }
            Operation::ReadLargest => read_largest = Some(harness.cache().largest_location()),
            Operation::EndUpstream => {
                settle(&mut egress, &mut model).await?;
                track.open.clear();
                egress.end_upstream(PublishDoneReason::publisher_session_closed());
                model.end_upstream();
                break;
            }
            Operation::Forward(_)
            | Operation::Start(_)
            | Operation::EndGroup(_)
            | Operation::Priority(_) => {
                settle(&mut egress, &mut model).await?;
                match *operation {
                    Operation::Forward(to) => forward = to,
                    Operation::Start(to) => start = to,
                    Operation::EndGroup(to) => end_group = to,
                    Operation::Priority(to) => priority = to,
                    _ => unreachable!("matched above"),
                }
                let largest = read_largest
                    .take()
                    .unwrap_or_else(|| harness.cache().largest_location());
                egress.apply_subscribe_update(DeliveryControl::new(
                    priority,
                    forward,
                    &filter(start, end_group),
                    largest,
                ));
                model.update(forward, start, end_group.map(|end| end + 1), largest);
            }
        }
        // Assert: after each step, what is owed was sent, once, and nothing outside the range
        settle(&mut egress, &mut model).await?;
    }

    // Assert: delivery ends with PUBLISH_DONE, and no datagram follows
    settle(&mut egress, &mut model).await?;
    track.open.clear();
    if !model.over && !model.upstream_ended {
        egress.end_upstream(PublishDoneReason::publisher_session_closed());
    }
    model.end_upstream();
    if !model.publish_done {
        egress.expect_publish_done().await;
        model.publish_done = true;
    }
    settle(&mut egress, &mut model).await
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn a_subscription_gets_each_datagram_it_is_owed_once_whatever_the_arrival_order(
        sequence in sequence()
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(run(&sequence))?;
    }
}
