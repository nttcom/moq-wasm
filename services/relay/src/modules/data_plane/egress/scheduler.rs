use std::{cmp::Ordering, collections::HashMap, sync::Arc};

use moqt::object::GroupOrder;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

#[cfg(test)]
use crate::modules::test_support::scheduler_steps::SchedulerSteps;
use crate::modules::{
    data_plane::{
        cache::subgroup_key::SubgroupKey,
        cache::track_cache::{SubgroupRun, TrackCache},
    },
    domain::{
        delivery_control::{DeliveryControl, Resumes, starts_before},
        object_cursor::ObjectCursor,
    },
};

/// Subscriptions only deliver objects newer than the subscribe-time Largest
/// Object (§9.7), so an absolute start at or below it is raised past it.
/// `None` when nothing can be delivered.
pub(super) fn resolve_start_location(
    start: Option<moqt::object::Location>,
    largest: &Option<moqt::object::Location>,
) -> Option<moqt::object::Location> {
    let start = start?;
    match largest {
        Some(largest) if start <= *largest => largest.next(),
        _ => Some(start),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchedulerExit {
    EndGroupReached,
    OpenEventsClosed,
    UpstreamEnded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupSendTask {
    pub(crate) key: SubgroupKey,
    pub(crate) generation: usize,
    pub(crate) object_id: ObjectCursor,
    pub(crate) resumes: Resumes,
    pub(crate) restarts: u64,
}

/// Where delivery starts, kept in step with the subscription's
/// `DeliveryControl`. Only Locations at or after `start` pass the filter
/// (draft-14 §9.7); `None` delivers nothing.
struct SchedulePosition {
    start: Option<moqt::object::Location>,
    restarts: (u64, Resumes),
}

impl SchedulePosition {
    /// Returns whether `control` restarted delivery: a Start Location moved
    /// back (draft-18 §10.9.1) and Forward turned on are served like a new
    /// subscription, from just past the Largest Object at the update.
    fn follow(&mut self, control: &DeliveryControl) -> bool {
        let restarts = (control.restarts, control.resumes);
        if restarts != self.restarts {
            self.restarts = restarts;
            self.start = resolve_start_location(control.start, &control.largest_at_restart);
            return true;
        }
        if starts_before(self.start, control.start) {
            self.start = control.start;
        }
        false
    }

    fn first_object_id(&self, group_id: u64) -> Option<u64> {
        let start = self.start?;
        match group_id.cmp(&start.group_id) {
            Ordering::Less => None,
            Ordering::Equal => Some(start.object_id),
            Ordering::Greater => Some(0),
        }
    }
}

const SCHEDULED_RUNS_PRUNE_FLOOR: usize = 1024;

/// The newest generation scheduled of each subgroup. Groups the cache no
/// longer holds are forgotten at `prune_at` entries, so a subscription's memory
/// follows the cache, not its age.
struct ScheduledRuns {
    generations: HashMap<SubgroupKey, usize>,
    prune_at: usize,
}

impl ScheduledRuns {
    fn new() -> Self {
        Self {
            generations: HashMap::new(),
            prune_at: SCHEDULED_RUNS_PRUNE_FLOOR,
        }
    }

    fn holds(&self, key: SubgroupKey) -> bool {
        self.generations.contains_key(&key)
    }

    /// Returns `false` when `run` or a newer run of its subgroup was already
    /// recorded; otherwise records it.
    fn record(&mut self, run: &SubgroupRun, cache: &TrackCache) -> bool {
        if self
            .generations
            .get(&run.key)
            .is_some_and(|&generation| generation >= run.generation)
        {
            return false;
        }
        if self.generations.len() >= self.prune_at {
            let cached = cache.groups_at_or_after(0);
            self.generations
                .retain(|key, _| cached.binary_search(&key.group_id()).is_ok());
            self.prune_at = (self.generations.len() * 2).max(SCHEDULED_RUNS_PRUNE_FLOOR);
        }
        self.generations.insert(run.key, run.generation);
        true
    }
}

enum Wake {
    Opened(SubgroupRun),
    Lagged,
    Updated,
}

pub(crate) struct EgressScheduler {
    cache: Arc<TrackCache>,
    group_order: GroupOrder,
    sender: mpsc::Sender<GroupSendTask>,
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    upstream_end_receiver: watch::Receiver<bool>,
    #[cfg(test)]
    steps: Arc<SchedulerSteps>,
}

impl EgressScheduler {
    pub(crate) fn new(
        cache: Arc<TrackCache>,
        group_order: GroupOrder,
        sender: mpsc::Sender<GroupSendTask>,
        delivery_control_receiver: watch::Receiver<DeliveryControl>,
        upstream_end_receiver: watch::Receiver<bool>,
    ) -> Self {
        Self {
            cache,
            group_order,
            sender,
            delivery_control_receiver,
            upstream_end_receiver,
            #[cfg(test)]
            steps: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_steps(self, steps: Arc<SchedulerSteps>) -> Self {
        Self { steps, ..self }
    }

    pub(crate) async fn run(self, ready_sender: oneshot::Sender<()>) -> SchedulerExit {
        let mut receiver = self.cache.subscribe_subgroup_opened();
        let mut delivery_control_receiver = self.delivery_control_receiver.clone();
        let mut scheduled = ScheduledRuns::new();

        let control = *delivery_control_receiver.borrow_and_update();
        let mut position = SchedulePosition {
            start: resolve_start_location(control.start, &control.largest_at_restart),
            restarts: (control.restarts, control.resumes),
        };
        if control.forward {
            self.schedule_cached_objects(&position, &control, &mut scheduled)
                .await;
        }
        let range_ended = receiver.is_empty()
            && self.range_ended(&position, &control, &delivery_control_receiver);
        let _ = ready_sender.send(());
        if range_ended {
            return SchedulerExit::EndGroupReached;
        }

        let mut upstream_end_receiver = self.upstream_end_receiver.clone();
        let mut upstream_ended = false;
        let mut delivery_control_open = true;
        // Groups from the End Group last scheduled by were left out: an update
        // that moves it further brings them back.
        let mut end_group = control.end_group_exclusive;
        loop {
            // An update not yet applied, or a change not yet seen, can still
            // give what the cache holds to be sent. `has_changed` fails on a
            // closed channel also with a value unread, which `changed` still
            // returns before it fails and closes the arm below.
            if upstream_ended
                && receiver.is_empty()
                && !(delivery_control_open
                    && delivery_control_receiver.has_changed().unwrap_or(true))
                && !delivery_control_receiver.borrow().resuming
            {
                return SchedulerExit::UpstreamEnded;
            }
            #[cfg(test)]
            let may_wake = self.steps.before_wake().await;
            #[cfg(test)]
            let (opened_may_wake, update_may_wake, end_may_wake) =
                (may_wake.opened, may_wake.updated, may_wake.upstream_ended);
            #[cfg(not(test))]
            let (opened_may_wake, update_may_wake, end_may_wake) = (true, true, true);
            let wake = tokio::select! {
                () = async {
                    if upstream_end_receiver.wait_for(|ended| *ended).await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }, if !upstream_ended && end_may_wake => {
                    upstream_ended = true;
                    continue;
                }
                event = receiver.recv(), if opened_may_wake => match event {
                    Ok(run) => Wake::Opened(run),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(lagged_messages = n, "egress scheduler receiver lagged");
                        Wake::Lagged
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return SchedulerExit::OpenEventsClosed;
                    }
                },
                changed = delivery_control_receiver.changed(), if delivery_control_open && update_may_wake => {
                    if changed.is_err() {
                        delivery_control_open = false;
                        continue;
                    }
                    Wake::Updated
                }
            };
            // Where delivery starts and ends is not known while an update is
            // being applied. Waited for on a clone, so that the apply still
            // wakes the loop as `Updated`.
            let _ = delivery_control_receiver
                .clone()
                .wait_for(|control| !control.resuming)
                .await;
            let control = *delivery_control_receiver.borrow();
            let restarted = position.follow(&control);
            let previous_end = std::mem::replace(&mut end_group, control.end_group_exclusive);
            let widened = previous_end.is_some_and(|end| {
                !control.is_past_end(end) && !self.cache.groups_at_or_after(end).is_empty()
            });
            let rescan = widened | restarted | matches!(wake, Wake::Lagged);
            if !rescan && let Wake::Opened(run) = wake {
                let group_id = run.key.group_id();
                if control.forward
                    && !control.is_past_end(group_id)
                    && let Some(object_id) = position.first_object_id(group_id)
                {
                    self.schedule(run, ObjectCursor::At(object_id), &control, &mut scheduled)
                        .await;
                }
            } else if rescan && control.forward {
                self.schedule_cached_objects(&position, &control, &mut scheduled)
                    .await;
            }
            // As for the upstream's end, a run still unread can be one to send.
            if receiver.is_empty()
                && self.range_ended(&position, &control, &delivery_control_receiver)
            {
                return SchedulerExit::EndGroupReached;
            }
        }
    }

    /// Whether the subscription reached the End Group of `control`, and
    /// `control` is still the one to decide by: not so while an update is
    /// taken, which may move the End Group out.
    fn range_ended(
        &self,
        position: &SchedulePosition,
        control: &DeliveryControl,
        current: &watch::Receiver<DeliveryControl>,
    ) -> bool {
        let Some(end_group_exclusive) = control.end_group_exclusive else {
            return false;
        };
        let ended = position
            .start
            .is_none_or(|start| start.group_id >= end_group_exclusive)
            || !self
                .cache
                .groups_at_or_after(end_group_exclusive)
                .is_empty();
        // Read after the cache: what arrived after the take is seen with it.
        ended && !control.resuming && *current.borrow() == *control
    }

    /// The Start Location is a lower bound (§9.7), not a group that has to
    /// exist: group ids may start anywhere and skip values (§2.3.1), so the
    /// first cached group can lie above the start group.
    async fn schedule_cached_objects(
        &self,
        position: &SchedulePosition,
        control: &DeliveryControl,
        scheduled: &mut ScheduledRuns,
    ) {
        let Some(start) = position.start else {
            return;
        };
        let mut group_ids = self.cache.groups_at_or_after(start.group_id);
        group_ids.retain(|&group_id| !control.is_past_end(group_id));
        if matches!(self.group_order, GroupOrder::Descending) {
            group_ids.reverse();
        }
        for group_id in group_ids {
            let Some(object_id) = position.first_object_id(group_id) else {
                continue;
            };
            let object_id = ObjectCursor::At(object_id);
            for run in self.cache.subgroup_runs_in_group(group_id, object_id) {
                // A recorded subgroup that has not opened since its group was
                // forgotten: a FETCH brought it back under a new run number.
                if matches!(run.key, SubgroupKey::Stream { .. })
                    && scheduled.holds(run.key)
                    && !self.cache.has_opened(run.key)
                {
                    continue;
                }
                self.schedule(run, object_id, control, scheduled).await;
            }
        }
    }

    async fn schedule(
        &self,
        run: SubgroupRun,
        object_id: ObjectCursor,
        control: &DeliveryControl,
        scheduled: &mut ScheduledRuns,
    ) {
        if !scheduled.record(&run, &self.cache) {
            return;
        }
        let task = GroupSendTask {
            key: run.key,
            generation: run.generation,
            object_id: object_id.max(run.first_object_id),
            resumes: control.resumes,
            restarts: control.restarts,
        };
        let _ = self.sender.send(task).await;
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use moqt::subscribe::FilterType;
    use proptest::prelude::*;

    use super::*;
    use crate::modules::test_support::{
        location_strategies::id_near_bounds,
        relay_harness::fixtures::{
            cached_object::{
                datagram_object, insert_aborted_group, insert_closed_group, open_group, stream_key,
                stream_object, stream_object_in_subgroup,
            },
            location,
        },
        scheduler_steps::{SchedulerSteps, SchedulerWake},
        settle,
    };

    const EXIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

    struct RunningScheduler {
        task_receiver: mpsc::Receiver<GroupSendTask>,
        delivery_control_sender: watch::Sender<DeliveryControl>,
        upstream_end_sender: watch::Sender<bool>,
        handle: tokio::task::JoinHandle<SchedulerExit>,
    }

    impl RunningScheduler {
        async fn exit(&mut self) -> SchedulerExit {
            tokio::time::timeout(EXIT_TIMEOUT, &mut self.handle)
                .await
                .expect("scheduler should exit")
                .expect("scheduler should not panic")
        }
    }

    impl Drop for RunningScheduler {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn start_scheduler(
        cache: Arc<TrackCache>,
        filter_type: FilterType,
        largest_location: Option<moqt::object::Location>,
    ) -> RunningScheduler {
        start_scheduler_with(
            cache,
            filter_type,
            largest_location,
            true,
            GroupOrder::Ascending,
        )
        .await
    }

    async fn start_scheduler_with(
        cache: Arc<TrackCache>,
        filter_type: FilterType,
        largest_location: Option<moqt::object::Location>,
        forward: bool,
        group_order: GroupOrder,
    ) -> RunningScheduler {
        let control = DeliveryControl::new(128, forward, &filter_type, largest_location);
        start_scheduler_controlled(cache, control, group_order).await
    }

    async fn start_scheduler_controlled(
        cache: Arc<TrackCache>,
        control: DeliveryControl,
        group_order: GroupOrder,
    ) -> RunningScheduler {
        start_scheduler_stepped(cache, control, group_order, Arc::default()).await
    }

    async fn start_scheduler_stepped(
        cache: Arc<TrackCache>,
        control: DeliveryControl,
        group_order: GroupOrder,
        steps: Arc<SchedulerSteps>,
    ) -> RunningScheduler {
        let (task_sender, task_receiver) = mpsc::channel(16);
        let (ready_sender, ready_receiver) = oneshot::channel();
        let upstream_end_sender = watch::Sender::new(false);
        let (delivery_control_sender, delivery_control_receiver) = watch::channel(control);
        let scheduler = EgressScheduler::new(
            cache,
            group_order,
            task_sender,
            delivery_control_receiver,
            upstream_end_sender.subscribe(),
        )
        .with_steps(steps);
        let handle = tokio::spawn(scheduler.run(ready_sender));
        ready_receiver
            .await
            .expect("scheduler should signal readiness");
        RunningScheduler {
            task_receiver,
            delivery_control_sender,
            upstream_end_sender,
            handle,
        }
    }

    // Largest Object (0x2) filter must start delivery just after the Largest
    // Object (§9.7: Start = {Largest.Group, Largest.Object + 1}), not include it.
    #[tokio::test]
    async fn largest_object_filter_starts_after_largest_for_stream() {
        // Arrange: object 0 of group 0 is the Largest Object at subscribe time
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        // Act
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::LargestObject,
            Some(location(0, 0)),
        )
        .await;
        // Assert
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(
            task,
            GroupSendTask {
                generation: 0,
                key: stream_key(0),
                object_id: ObjectCursor::At(1),
                resumes: Resumes::ZERO,
                restarts: 0
            }
        );
    }

    #[tokio::test]
    async fn an_update_before_the_first_read_starts_after_its_largest_object() {
        // Arrange: Forward turned on when object 1 was the Largest Object
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0, 1]);
        let mut control =
            DeliveryControl::new(128, false, &FilterType::LargestObject, Some(location(0, 0)));
        control.apply_update(control.requested(128, true, None, Some(location(0, 1))));

        // Act
        let mut scheduler =
            start_scheduler_controlled(cache.clone(), control, GroupOrder::Ascending).await;

        // Assert
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(task.object_id, ObjectCursor::At(2));
    }

    #[tokio::test]
    async fn a_lagged_scheduler_takes_up_every_run_of_a_reopened_subgroup() {
        // Arrange
        let cache = Arc::new(TrackCache::with_subgroup_opened_capacity(1));
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::AbsoluteStart {
                location: location(0, 0),
            },
            None,
        )
        .await;

        // Act: the subgroup reopens twice before the scheduler reads an event
        for object_id in 0..3 {
            let stream = cache.open_subgroup(stream_key(0));
            stream
                .insert(stream_object(0, object_id))
                .expect("the track is well formed");
        }

        // Assert
        for (generation, object_id) in [(0, 0), (1, 1), (2, 2)] {
            let task = tokio::time::timeout(EXIT_TIMEOUT, scheduler.task_receiver.recv())
                .await
                .expect("a task should be scheduled")
                .expect("the scheduler runs");
            assert_eq!(
                (task.generation, task.object_id),
                (generation, ObjectCursor::At(object_id))
            );
        }
    }

    #[tokio::test]
    async fn a_subgroup_only_a_fetch_filled_is_scheduled_when_its_live_stream_opens() {
        // Arrange: a joining FETCH cached the Largest Object before the upstream stream opened
        let cache = Arc::new(TrackCache::new());
        let _ = cache.insert(stream_object(0, 0));
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::LargestObject,
            Some(location(0, 0)),
        )
        .await;
        // Act
        let before_open = scheduler.task_receiver.try_recv();
        let _live = cache.open_subgroup(stream_key(0));
        let after_open = tokio::time::timeout(EXIT_TIMEOUT, scheduler.task_receiver.recv()).await;
        // Assert: no task before the open; the open then schedules the rest of the group
        assert!(before_open.is_err());
        assert_eq!(
            after_open.ok().flatten(),
            Some(GroupSendTask {
                generation: 0,
                key: stream_key(0),
                object_id: ObjectCursor::At(1),
                resumes: Resumes::ZERO,
                restarts: 0
            })
        );
    }

    #[tokio::test]
    async fn largest_object_filter_after_the_largest_object_id_starts_at_the_next_group() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[u64::MAX]);
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::LargestObject,
            Some(location(0, u64::MAX)),
        )
        .await;

        // Act
        let _next = open_group(&cache, 1, &[0]);
        let task = scheduler.task_receiver.recv().await;

        // Assert
        assert_eq!(
            task,
            Some(GroupSendTask {
                generation: 0,
                key: stream_key(1),
                object_id: ObjectCursor::At(0),
                resumes: Resumes::ZERO,
                restarts: 0
            })
        );
    }

    #[tokio::test]
    async fn a_subscription_after_the_last_location_schedules_nothing_even_after_an_update() {
        // Arrange: the Largest Object is the last Location, still open
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, u64::MAX, &[u64::MAX]);
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::LargestObject,
            Some(moqt::object::Location::MAX),
        )
        .await;

        // Act: the subscriber repeats the last Location as its start (draft-18 §10.9.1)
        scheduler.delivery_control_sender.send_modify(|control| {
            control.apply_update(control.requested(
                128,
                true,
                Some(FilterType::AbsoluteStart {
                    location: moqt::object::Location::MAX,
                }),
                Some(moqt::object::Location::MAX),
            ));
        });
        drop(open);
        let task = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            scheduler.task_receiver.recv(),
        )
        .await;

        // Assert
        assert!(task.is_err(), "nothing follows the last Location");
    }

    #[tokio::test]
    async fn forward_zero_at_start_schedules_no_cached_group() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 1, &[0]);

        // Act
        let mut scheduler = start_scheduler_with(
            cache,
            FilterType::LargestObject,
            None,
            false,
            GroupOrder::Ascending,
        )
        .await;

        // Assert
        assert!(scheduler.task_receiver.try_recv().is_err());
    }

    // Subscriptions only deliver newly published or received objects;
    // objects from the past are retrieved with FETCH (§9.7). An
    // AbsoluteStart in the past is therefore raised to just after the
    // subscribe-time Largest Object instead of replaying the cache.
    #[tokio::test]
    async fn absolute_start_in_the_past_does_not_replay_cache() {
        // Arrange: groups 0..=2 are cached and group 2, still open, holds the Largest Object
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 0, &[0]);
        insert_closed_group(&cache, 1, &[0]);
        let _open = open_group(&cache, 2, &[0]);
        // Act
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::AbsoluteStart {
                location: moqt::object::Location {
                    group_id: 0,
                    object_id: 0,
                },
            },
            Some(location(2, 0)),
        )
        .await;
        // Assert: only the tail of the largest group is scheduled; groups 0 and 1
        // stay in the cache for FETCH.
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(
            task,
            GroupSendTask {
                generation: 0,
                key: stream_key(2),
                object_id: ObjectCursor::At(1),
                resumes: Resumes::ZERO,
                restarts: 0
            }
        );
        assert!(
            scheduler.task_receiver.try_recv().is_err(),
            "past groups must not be scheduled"
        );
    }

    // The Start Location is a lower bound (§9.7): with no content yet the
    // start is {0, 0}, and delivery must begin from whatever group arrives
    // first — group ids may start anywhere (§2.3.1), so waiting for group 0
    // exactly would stall forever.
    #[tokio::test]
    async fn start_location_is_lower_bound_for_first_arriving_group() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let mut scheduler = start_scheduler(cache.clone(), FilterType::LargestObject, None).await;
        // Act
        let _open = cache.open_subgroup(stream_key(5));
        // Assert
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(task.key, stream_key(5));
    }

    #[tokio::test]
    async fn start_location_is_lower_bound_for_first_cached_group() {
        // Arrange: no content at subscribe time, group 5 already cached and closed
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 5, &[0]);
        // Act
        let mut scheduler = start_scheduler(cache, FilterType::NextGroupStart, None).await;
        // Assert
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(
            task,
            GroupSendTask {
                generation: 0,
                key: stream_key(5),
                object_id: ObjectCursor::At(0),
                resumes: Resumes::ZERO,
                restarts: 0
            }
        );
    }

    #[tokio::test]
    async fn absolute_range_schedules_no_cached_group_past_its_end_group() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        for group_id in 1..4 {
            insert_closed_group(&cache, group_id, &[0]);
        }
        let filter_type = FilterType::AbsoluteRange {
            location: location(1, 0),
            end_group: 2,
        };

        // Act
        let mut scheduler = start_scheduler(cache, filter_type, None).await;

        // Assert
        let mut scheduled_groups = Vec::new();
        while let Ok(task) = scheduler.task_receiver.try_recv() {
            scheduled_groups.push(task.key.group_id());
        }
        assert_eq!(scheduled_groups, vec![1, 2]);
    }

    #[tokio::test]
    async fn an_ended_upstream_schedules_the_groups_it_opened_and_then_exits() {
        // Arrange: the open events of both groups are queued, unread
        let cache = Arc::new(TrackCache::new());
        let mut scheduler = start_scheduler(cache.clone(), FilterType::LargestObject, None).await;
        insert_closed_group(&cache, 0, &[0]);
        insert_closed_group(&cache, 1, &[0]);

        // Act
        scheduler.upstream_end_sender.send_replace(true);
        let exit = scheduler.exit().await;

        // Assert
        let mut scheduled_groups = Vec::new();
        while let Ok(task) = scheduler.task_receiver.try_recv() {
            scheduled_groups.push(task.key.group_id());
        }
        assert_eq!(
            (exit, scheduled_groups),
            (SchedulerExit::UpstreamEnded, vec![0, 1])
        );
    }

    #[tokio::test]
    async fn opening_a_group_past_the_end_group_ends_the_schedule() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let filter_type = FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group: 1,
        };
        let mut scheduler = start_scheduler(cache.clone(), filter_type, None).await;

        // Act
        let _open = cache.open_subgroup(stream_key(2));

        // Assert
        assert_eq!(scheduler.exit().await, SchedulerExit::EndGroupReached);
        assert!(scheduler.task_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn start_past_the_end_group_ends_the_schedule_at_once() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let filter_type = FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group: 1,
        };

        // Act: the subscribe-time Largest Object raises the start to {3, 1}
        let mut scheduler = start_scheduler(cache, filter_type, Some(location(3, 0))).await;

        // Assert
        assert_eq!(scheduler.exit().await, SchedulerExit::EndGroupReached);
    }

    #[tokio::test]
    async fn a_resume_taken_before_the_scheduler_started_leaves_the_end_undecided() {
        // Arrange: a group past the End Group is cached
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 2, &[0]);
        let filter_type = FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group: 1,
        };
        let mut control = DeliveryControl::new(128, false, &filter_type, None);
        control.resuming = true;
        let mut scheduler = start_scheduler_controlled(cache, control, GroupOrder::Ascending).await;
        let ran_while_resuming = !scheduler.handle.is_finished();

        // Act: the resume is given up
        scheduler
            .delivery_control_sender
            .send_modify(|control| control.resuming = false);

        // Assert
        assert!(ran_while_resuming);
        assert_eq!(scheduler.exit().await, SchedulerExit::EndGroupReached);
    }

    #[tokio::test(start_paused = true)]
    async fn an_update_applied_just_before_its_control_closed_is_still_acted_on() {
        for datagram in [false, true] {
            // Arrange: a paused subscription takes the wake of an arriving
            // object and schedules nothing
            let cache = Arc::new(TrackCache::new());
            let filter_type = FilterType::LargestObject;
            let control = DeliveryControl::new(128, false, &filter_type, None);
            let steps = Arc::new(SchedulerSteps::default());
            steps.hold();
            let mut scheduler = start_scheduler_stepped(
                cache.clone(),
                control,
                GroupOrder::Ascending,
                steps.clone(),
            )
            .await;
            settle().await;
            let (key, object) = if datagram {
                (SubgroupKey::Datagram { group_id: 1 }, datagram_object(1, 0))
            } else {
                (stream_key(1), stream_object(1, 0))
            };
            let group = cache.open_subgroup(key);
            let _ = group.insert(object);
            steps.release(SchedulerWake::Opened);
            settle().await;

            // Act: the update is applied, the subscription ends and its control
            // closes; the upstream's end is what wakes the scheduler first
            scheduler.delivery_control_sender.send_modify(|control| {
                let requested = control.requested(128, true, None, None);
                control.apply_update(requested);
            });
            scheduler.delivery_control_sender = watch::Sender::new(control);
            scheduler.upstream_end_sender.send_replace(true);
            steps.release(SchedulerWake::UpstreamEnded);
            settle().await;
            while steps.is_waiting() {
                steps.release(SchedulerWake::Updated);
                settle().await;
            }

            // Assert
            assert_eq!(scheduler.exit().await, SchedulerExit::UpstreamEnded);
            let task = scheduler.task_receiver.try_recv();
            assert_eq!(task.map(|task| task.key).ok(), Some(key), "{key:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_taken_while_a_scan_is_blocked_leaves_the_end_undecided() {
        // Arrange: a scan of more groups than the task channel holds, up to an
        // End Group with further groups cached past it
        let cache = Arc::new(TrackCache::new());
        for group_id in 0..30 {
            insert_closed_group(&cache, group_id, &[0]);
        }
        let ending_with = |end_group| FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group,
        };
        let control = DeliveryControl::new(128, false, &ending_with(99), None);
        let mut scheduler = start_scheduler_controlled(cache, control, GroupOrder::Ascending).await;
        scheduler.delivery_control_sender.send_modify(|control| {
            let requested = control.requested(128, true, Some(ending_with(20)), None);
            control.apply_update(requested);
        });
        settle().await;

        // Act: the resume is taken before the scan is done
        scheduler.delivery_control_sender.send_modify(|control| {
            let requested = control.requested(128, false, None, None);
            control.apply_update(requested);
            control.resuming = true;
        });
        for _ in 0..=20 {
            scheduler.task_receiver.recv().await.expect("a task");
        }
        settle().await;

        // Assert
        assert!(!scheduler.handle.is_finished());
    }

    #[tokio::test]
    async fn update_moving_end_group_to_an_opened_group_ends_the_schedule() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let mut scheduler = start_scheduler(cache.clone(), FilterType::LargestObject, None).await;
        let _open = cache.open_subgroup(stream_key(3));
        let _ = scheduler.task_receiver.recv().await;

        // Act
        scheduler.delivery_control_sender.send_modify(|control| {
            control.apply_update(DeliveryControl::from_subscribe_update(
                true,
                location(0, 0),
                3,
            ));
        });

        // Assert
        assert_eq!(scheduler.exit().await, SchedulerExit::EndGroupReached);
    }

    #[tokio::test(start_paused = true)]
    async fn an_update_reaching_the_end_group_sends_the_groups_still_unread() {
        for group_ids in [[2, 3], [3, 2]] {
            // Arrange: two groups open while the scheduler waits to wake
            let cache = Arc::new(TrackCache::new());
            let steps = Arc::new(SchedulerSteps::default());
            steps.hold();
            let filter_type = FilterType::AbsoluteStart {
                location: location(0, 0),
            };
            let control = DeliveryControl::new(128, true, &filter_type, None);
            let mut scheduler = start_scheduler_stepped(
                cache.clone(),
                control,
                GroupOrder::Ascending,
                steps.clone(),
            )
            .await;
            settle().await;
            let _groups = group_ids.map(|group_id| cache.open_subgroup(stream_key(group_id)));

            // Act: End Group 2 is set, and taken before the groups
            scheduler.delivery_control_sender.send_modify(|control| {
                control.apply_update(DeliveryControl::from_subscribe_update(
                    true,
                    location(0, 0),
                    3,
                ));
            });
            steps.release(SchedulerWake::Updated);
            settle().await;
            while steps.is_waiting() {
                steps.release(SchedulerWake::Opened);
                settle().await;
            }

            // Assert: only group 2 is in range
            assert_eq!(scheduler.exit().await, SchedulerExit::EndGroupReached);
            let sent: Vec<_> = std::iter::from_fn(|| scheduler.task_receiver.try_recv().ok())
                .map(|task| task.key)
                .collect();
            assert_eq!(sent, [stream_key(2)], "{group_ids:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_group_moved_out_brings_back_a_group_taken_past_it() {
        // Arrange: groups 1 and 0 open, and the End Group is 0
        let cache = Arc::new(TrackCache::new());
        let steps = Arc::new(SchedulerSteps::default());
        steps.hold();
        let control = DeliveryControl::from_subscribe_update(true, location(0, 0), 1);
        let mut scheduler =
            start_scheduler_stepped(cache.clone(), control, GroupOrder::Ascending, steps.clone())
                .await;
        settle().await;
        let _groups = [1, 0].map(|group_id| cache.open_subgroup(stream_key(group_id)));
        steps.release(SchedulerWake::Opened);
        settle().await;

        // Act: the End Group moves to 1 while group 0 is still unread
        scheduler.delivery_control_sender.send_modify(|control| {
            control.apply_update(DeliveryControl::from_subscribe_update(
                true,
                location(0, 0),
                2,
            ));
        });
        steps.release(SchedulerWake::Updated);
        settle().await;

        // Assert
        let sent: Vec<_> = std::iter::from_fn(|| scheduler.task_receiver.try_recv().ok())
            .map(|task| task.key)
            .collect();
        assert_eq!(sent, [stream_key(0), stream_key(1)]);
        assert!(!scheduler.handle.is_finished());
    }

    #[tokio::test]
    async fn update_moving_end_group_past_the_open_groups_keeps_scheduling() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let mut scheduler = start_scheduler(cache.clone(), FilterType::LargestObject, None).await;
        let _open = cache.open_subgroup(stream_key(3));
        let _ = scheduler.task_receiver.recv().await;
        scheduler.delivery_control_sender.send_modify(|control| {
            control.apply_update(DeliveryControl::from_subscribe_update(
                true,
                location(0, 0),
                5,
            ));
        });

        // Act
        let _next = cache.open_subgroup(stream_key(4));

        // Assert
        let task = scheduler.task_receiver.recv().await;
        assert_eq!(task.map(|task| task.key), Some(stream_key(4)));
        assert!(!scheduler.handle.is_finished());
    }

    #[tokio::test]
    async fn next_group_start_schedules_cached_groups_across_a_group_id_gap() {
        // Arrange: group 3 holds the Largest Object; the publisher skipped to group 7
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 3, &[0]);
        insert_closed_group(&cache, 7, &[0]);
        // Act
        let mut scheduler =
            start_scheduler(cache, FilterType::NextGroupStart, Some(location(3, 0))).await;
        // Assert
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(
            task,
            GroupSendTask {
                generation: 0,
                key: stream_key(7),
                object_id: ObjectCursor::At(0),
                resumes: Resumes::ZERO,
                restarts: 0
            }
        );
    }

    #[tokio::test]
    async fn descending_order_schedules_every_cached_group_after_the_largest_newest_first() {
        // Arrange: open group 3 holds the Largest Object; groups 7 and 9 arrived before egress started
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 3, &[0]);
        insert_closed_group(&cache, 7, &[0]);
        insert_closed_group(&cache, 9, &[0]);
        // Act
        let mut scheduler = start_scheduler_with(
            cache.clone(),
            FilterType::AbsoluteStart {
                location: location(0, 0),
            },
            Some(location(3, 0)),
            true,
            GroupOrder::Descending,
        )
        .await;
        // Assert: group 3 resumes after the Largest Object
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let task = tokio::time::timeout(EXIT_TIMEOUT, scheduler.task_receiver.recv()).await;
            tasks.push(
                task.ok()
                    .flatten()
                    .map(|task| (task.key, task.object_id.object_id())),
            );
        }
        assert_eq!(
            tasks,
            [
                Some((stream_key(9), Some(0))),
                Some((stream_key(7), Some(0))),
                Some((stream_key(3), Some(1))),
            ]
        );
    }

    // §7.1: Group Order only orders delivery.
    #[tokio::test]
    async fn groups_lost_to_receiver_lag_are_recovered_in_either_group_order() {
        // Act / Assert
        for group_order in [GroupOrder::Ascending, GroupOrder::Descending] {
            assert_eq!(
                groups_missed_after_receiver_lag(group_order).await,
                Vec::<u64>::new(),
                "{group_order:?}"
            );
        }
    }

    async fn groups_missed_after_receiver_lag(group_order: GroupOrder) -> Vec<u64> {
        // Arrange: the task channel is full, so the scheduler blocks sending group 16
        let cache = Arc::new(TrackCache::new());
        let mut scheduler = start_scheduler_with(
            cache.clone(),
            FilterType::LargestObject,
            None,
            true,
            group_order,
        )
        .await;
        for group_id in 0..=16 {
            insert_closed_group(&cache, group_id, &[0]);
        }
        while scheduler.task_receiver.len() < scheduler.task_receiver.max_capacity() {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        // Act: while the scheduler is blocked, open more groups than the open-event channel holds
        for group_id in 17..=316 {
            insert_closed_group(&cache, group_id, &[0]);
        }
        let mut scheduled_groups = std::collections::BTreeSet::new();
        while let Ok(Some(task)) = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            scheduler.task_receiver.recv(),
        )
        .await
        {
            scheduled_groups.insert(task.key.group_id());
        }
        (0..=316)
            .filter(|group_id| !scheduled_groups.contains(group_id))
            .collect()
    }

    /// A scheduler that sent group 0, which then expired, was forgotten and was
    /// brought back by a FETCH. It is held before its next wake.
    async fn with_a_sent_group_refilled_by_a_fetch(
        cache: Arc<TrackCache>,
        control: DeliveryControl,
    ) -> (RunningScheduler, Arc<SchedulerSteps>) {
        let steps = Arc::new(SchedulerSteps::default());
        steps.hold();
        let mut scheduler =
            start_scheduler_stepped(cache.clone(), control, GroupOrder::Ascending, steps.clone())
                .await;
        settle().await;
        insert_closed_group(&cache, 0, &[0]);
        steps.release(SchedulerWake::Opened);
        settle().await;
        assert_eq!(scheduled_group_ids(&mut scheduler), [0]);
        tokio::time::advance(std::time::Duration::from_secs(11)).await;
        cache.evict(std::time::Duration::from_secs(10));
        let _ = cache.insert(stream_object(0, 0));
        (scheduler, steps)
    }

    fn scheduled_group_ids(scheduler: &mut RunningScheduler) -> Vec<u64> {
        std::iter::from_fn(|| scheduler.task_receiver.try_recv().ok())
            .map(|task| task.key.group_id())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_lagged_scheduler_does_not_send_a_group_refilled_by_a_fetch_again() {
        // Arrange: group 3 only a FETCH filled, and was never sent
        let cache = Arc::new(TrackCache::with_subgroup_opened_capacity(1));
        let from_the_first = FilterType::AbsoluteStart {
            location: location(0, 0),
        };
        let control = DeliveryControl::new(128, true, &from_the_first, None);
        let (mut scheduler, steps) =
            with_a_sent_group_refilled_by_a_fetch(cache.clone(), control).await;
        let _ = cache.insert(stream_object(3, 0));

        // Act: more groups open than the open-event channel holds
        insert_closed_group(&cache, 6, &[0]);
        insert_closed_group(&cache, 7, &[0]);
        steps.release(SchedulerWake::Opened);
        settle().await;
        let mut joined_after = start_scheduler(cache, from_the_first, None).await;
        settle().await;

        // Assert
        assert_eq!(scheduled_group_ids(&mut scheduler), [3, 6, 7]);
        assert_eq!(scheduled_group_ids(&mut joined_after), [0, 3, 6, 7]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_group_moved_out_does_not_send_a_group_refilled_by_a_fetch_again() {
        // Arrange: End Group 5, and group 9 opens past it
        let cache = Arc::new(TrackCache::new());
        let control = DeliveryControl::from_subscribe_update(true, location(0, 0), 6);
        let (mut scheduler, steps) =
            with_a_sent_group_refilled_by_a_fetch(cache.clone(), control).await;
        insert_closed_group(&cache, 9, &[0]);

        // Act: the End Group moves to 9
        scheduler.delivery_control_sender.send_modify(|control| {
            control.apply_update(DeliveryControl::from_subscribe_update(
                true,
                location(0, 0),
                10,
            ));
        });
        steps.release(SchedulerWake::Updated);
        settle().await;

        // Assert
        assert_eq!(scheduled_group_ids(&mut scheduler), [9]);
    }

    #[tokio::test]
    async fn new_upstream_largest_object_without_content_starts_from_first_object() {
        // Arrange: the cache already holds object 0, but SUBSCRIBE_OK reported no content
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 0, &[0]);
        // Act
        let mut scheduler = start_scheduler(cache, FilterType::LargestObject, None).await;
        // Assert
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(
            task,
            GroupSendTask {
                generation: 0,
                key: stream_key(0),
                object_id: ObjectCursor::At(0),
                resumes: Resumes::ZERO,
                restarts: 0
            }
        );
    }

    #[tokio::test]
    async fn new_upstream_largest_object_with_content_starts_after_subscribe_ok_location() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 0, &[0, 1]);
        // Act
        let mut scheduler =
            start_scheduler(cache, FilterType::LargestObject, Some(location(0, 0))).await;
        // Assert
        let task = scheduler
            .task_receiver
            .recv()
            .await
            .expect("a task should be scheduled");
        assert_eq!(
            task,
            GroupSendTask {
                generation: 0,
                key: stream_key(0),
                object_id: ObjectCursor::At(1),
                resumes: Resumes::ZERO,
                restarts: 0
            }
        );
    }

    #[tokio::test]
    async fn reopened_subgroup_is_scheduled_again_for_its_new_run() {
        // Arrange: objects 0..=2 were cached before the upstream stream was reset
        let cache = Arc::new(TrackCache::new());
        insert_aborted_group(&cache, 0, &[0, 1, 2]);
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::LargestObject,
            Some(location(0, 2)),
        )
        .await;
        // Act
        let _reopened = cache.open_subgroup(stream_key(0));
        let _duplicate = cache.open_subgroup(stream_key(0));
        let _next_group = cache.open_subgroup(stream_key(1));
        // Assert: the duplicate open of the same run is skipped
        let tasks = [
            scheduler.task_receiver.recv().await,
            scheduler.task_receiver.recv().await,
        ];
        assert_eq!(
            tasks.map(|task| task.map(|task| (
                task.key,
                task.generation,
                task.object_id.object_id()
            ))),
            [
                Some((stream_key(0), 1, Some(3))),
                Some((stream_key(1), 0, Some(0)))
            ]
        );
    }

    #[tokio::test]
    async fn every_subgroup_opening_in_the_start_group_starts_at_the_start_object() {
        // Arrange: Largest Object {0, 3}, so the Start Location is {0, 4}
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0, 3]);
        let mut scheduler = start_scheduler(
            cache.clone(),
            FilterType::LargestObject,
            Some(location(0, 3)),
        )
        .await;
        let cached = scheduler.task_receiver.recv().await.unwrap();
        // Act
        let key = |subgroup_id| SubgroupKey::Stream {
            group_id: 0,
            subgroup_id,
        };
        let _first = cache.open_subgroup(key(1));
        let _second = cache.open_subgroup(key(2));
        let first = scheduler.task_receiver.recv().await.unwrap();
        let second = scheduler.task_receiver.recv().await.unwrap();
        // Assert
        assert_eq!(
            [cached.object_id, first.object_id, second.object_id],
            [ObjectCursor::At(4); 3]
        );
    }

    #[tokio::test]
    async fn a_subgroup_of_the_last_scheduled_group_lost_to_receiver_lag_is_recovered() {
        // Arrange: the task channel is full, so the scheduler blocks sending group 16
        let cache = Arc::new(TrackCache::new());
        let mut scheduler = start_scheduler(cache.clone(), FilterType::LargestObject, None).await;
        for group_id in 0..=16 {
            insert_closed_group(&cache, group_id, &[0]);
        }
        while scheduler.task_receiver.len() < scheduler.task_receiver.max_capacity() {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        // Act: a second subgroup of group 16 opens, then more groups than the open-event channel holds
        let late_key = SubgroupKey::Stream {
            group_id: 16,
            subgroup_id: 1,
        };
        let late = cache.open_subgroup(late_key);
        let _ = late.insert(stream_object_in_subgroup(16, 1, 1));
        late.finish();
        for group_id in 17..=316 {
            insert_closed_group(&cache, group_id, &[0]);
        }
        let mut scheduled_keys = std::collections::BTreeSet::new();
        while let Ok(Some(task)) = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            scheduler.task_receiver.recv(),
        )
        .await
        {
            scheduled_keys.insert(task.key);
        }
        // Assert
        assert!(scheduled_keys.contains(&late_key));
    }

    proptest! {
        #[test]
        fn first_object_id_is_the_smallest_location_of_the_group_at_or_after_start(
            start in proptest::option::of(
                (id_near_bounds(), id_near_bounds())
                    .prop_map(|(group_id, object_id)| location(group_id, object_id)),
            ),
            group_id in id_near_bounds(),
        ) {
            // Arrange
            let position = SchedulePosition {
                start,
                restarts: (0, Resumes::ZERO),
            };
            let model = start.and_then(|start| {
                [Some(0), Some(start.object_id)]
                    .into_iter()
                    .flatten()
                    .map(|object_id| location(group_id, object_id))
                    .filter(|candidate| *candidate >= start)
                    .min()
                    .map(|candidate| candidate.object_id)
            });

            // Act
            let first = position.first_object_id(group_id);

            // Assert
            prop_assert_eq!(first, model);
        }
    }

    #[test]
    fn scheduled_runs_forget_groups_the_cache_no_longer_holds() {
        // Arrange: group 0 is cached; groups 1..=1023 were scheduled and have left the cache
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0]);
        let run = |group_id| SubgroupRun {
            key: stream_key(group_id),
            generation: 0,
            first_object_id: ObjectCursor::At(0),
        };
        let mut scheduled = ScheduledRuns::new();
        for group_id in 0..SCHEDULED_RUNS_PRUNE_FLOOR as u64 {
            scheduled.record(&run(group_id), &cache);
        }

        // Act
        let recorded = scheduled.record(&run(5000), &cache);

        // Assert: only the cached group and the new run remain, and the cached group stays deduplicated
        assert!(recorded);
        assert_eq!(scheduled.generations.len(), 2);
        assert!(!scheduled.record(&run(0), &cache));
    }
}
