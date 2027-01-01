use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::Duration,
};

use futures::future::BoxFuture;
use moqt::{
    object::{DataStreamResetCode, ObjectStatus, StreamPriority, SubgroupPart, UnencodableObject},
    subscribe::FilterType,
};
use quint_replay::{Trace, Value, action, boolean, int, replay_every_trace, set, tag, uint, var};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::unconstrained,
    time::Instant,
};

use super::{
    GroupSender, SentSubgroup,
    tests::{group_sender, send_task, stream_send_task},
};
use crate::modules::{
    data_plane::cache::track_cache::{OpenSubgroupGuard, TrackCache},
    domain::{
        delivery_control::{DeliveryControl, ResumingDelivery},
        object_cursor::ObjectCursor,
    },
    session::data_sender::{DataSender, stream_sender_factory::StreamSenderFactory},
    test_support::{
        relay_harness::{
            MockPublisher,
            fixtures::{
                cached_object::{status_object, stream_key, stream_object},
                location,
            },
        },
        send_task_steps::{SendTaskStep, SendTaskSteps},
    },
};

const PRIORITY: u8 = 128;
/// The group of the subgroup: there is one before it and one after it.
const GROUP_ID: u64 = 1;
/// The model's positions outside the group (`BEFORE`, `AFTER`).
const BEFORE: i64 = -1;
const AFTER: i64 = 10;
/// The model's `SKIPPABLE` object.
const SKIPPABLE: u64 = 1;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(1);
/// Apart, so that each object has a delivery deadline of its own.
const ARRIVAL_SPACING: Duration = Duration::from_millis(10);
/// Less than `ARRIVAL_SPACING`, more than the timer's millisecond.
const DEADLINE_MARGIN: Duration = Duration::from_millis(2);

/// An await of the send task that the model ends with an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Open,
    Header,
    Write(u64),
    Acknowledgement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Open,
    Fin,
    Reset,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stream {
    objects: Vec<u64>,
    end: End,
}

/// The downstream transport: an open, a header write, an object write and an
/// acknowledgement complete when the test says so.
#[derive(Default)]
struct Transport {
    pending: Mutex<Option<(Operation, oneshot::Sender<bool>)>>,
    streams: Mutex<Vec<Stream>>,
}

impl Transport {
    /// Whether the test let `operation` succeed.
    async fn completed_by_test(&self, operation: Operation) -> bool {
        let (sender, receiver) = oneshot::channel();
        *self.pending.lock().unwrap() = Some((operation, sender));
        receiver.await.expect("the test completes what it drops")
    }

    /// What the task waits for now; `None` also once it gave the wait up.
    fn pending(&self) -> Option<Operation> {
        let pending = self.pending.lock().unwrap();
        pending
            .as_ref()
            .filter(|(_, sender)| !sender.is_closed())
            .map(|(operation, _)| *operation)
    }

    fn complete(&self, succeeds: bool) {
        let (_, sender) = self
            .pending
            .lock()
            .unwrap()
            .take()
            .expect("the task waits for the transport");
        sender.send(succeeds).expect("the task still waits");
    }

    fn end_stream(&self, end: End) {
        let mut streams = self.streams.lock().unwrap();
        let stream = streams.last_mut().expect("a stream was opened");
        // A closed stream can still be reset, until it is acknowledged.
        match (stream.end, end) {
            (End::Open, _) | (End::Fin, End::Reset) => stream.end = end,
            ends => panic!("the stream ends again: {ends:?}"),
        }
    }
}

struct Factory(Arc<Transport>);

impl StreamSenderFactory for Factory {
    fn next(&self, _: StreamPriority) -> BoxFuture<'_, anyhow::Result<Box<dyn DataSender>>> {
        Box::pin(async move {
            anyhow::ensure!(
                self.0.completed_by_test(Operation::Open).await,
                "the open failed"
            );
            self.0.streams.lock().unwrap().push(Stream {
                objects: Vec::new(),
                end: End::Open,
            });
            Ok(Box::new(Sender(self.0.clone())) as Box<dyn DataSender>)
        })
    }

    fn out_of_credit(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

struct Sender(Arc<Transport>);

impl DataSender for Sender {
    fn send_object(&mut self, part: SubgroupPart) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            match part {
                SubgroupPart::Header(_) => {
                    self.0.completed_by_test(Operation::Header).await;
                }
                SubgroupPart::Object(object) => {
                    let object_id = object.location.object_id;
                    self.0.completed_by_test(Operation::Write(object_id)).await;
                    // As a draft-18 subscriber refuses the status.
                    if object.status == ObjectStatus::DoesNotExist {
                        return Err(UnencodableObject::DoesNotExistStatus.into());
                    }
                    let mut streams = self.0.streams.lock().unwrap();
                    let stream = streams.last_mut().expect("a stream was opened");
                    assert_eq!(stream.end, End::Open, "a write after the stream ended");
                    stream.objects.push(object_id);
                }
                part => panic!("every object is complete: {part:?}"),
            }
            Ok(())
        })
    }

    fn set_priority(&mut self, priority: StreamPriority) -> BoxFuture<'_, anyhow::Result<()>> {
        panic!("one group and one Subscriber Priority: {priority:?}")
    }

    fn close(&mut self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.0.end_stream(End::Fin);
        Box::pin(async { Ok(()) })
    }

    fn reset(&mut self, _: DataStreamResetCode) -> BoxFuture<'_, anyhow::Result<()>> {
        self.0.end_stream(End::Reset);
        Box::pin(async { Ok(()) })
    }

    fn acknowledged(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.0.completed_by_test(Operation::Acknowledgement).await;
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    Reading,
    Opening,
    Header,
    Writing(u64),
    Held,
    LeftOut,
    Draining,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Control {
    forward: bool,
    resuming: bool,
    start: i64,
    past_end: bool,
    /// The Largest Object at the last restart.
    lar: i64,
    restarts: u64,
    resumes: u64,
}

/// The model's `pending` update.
#[derive(Clone, Copy)]
struct Update {
    forward: bool,
    start: i64,
    past_end: bool,
}

struct Model {
    control: Control,
    /// Set from its `take` until it is applied or given up.
    pending: Update,
    task: Task,
    /// The `o` of `Opening(o)`, `Header(o)` and `Writing(o)`, and the reason of
    /// `Ended(reason)`.
    object_id: u64,
    reason: String,
    next_id: u64,
    evicted: BTreeSet<u64>,
    upstream_open: bool,
    unsent: i64,
    resumes: u64,
    restarts: u64,
    deadline: Option<usize>,
    wire: Vec<Stream>,
}

impl Model {
    fn new(state: &Value) -> Self {
        let s = var(state, "s");
        let control = &s["control"];
        let task = &s["task"];
        let (task_tag, value) = (tag(task), &task["value"]);
        let pending = &s["pending"];
        Self {
            pending: Update {
                forward: boolean(&pending["f"]),
                start: int(&pending["start"]),
                past_end: boolean(&pending["pastEnd"]),
            },
            control: Control {
                forward: boolean(&control["forward"]),
                resuming: boolean(&control["resuming"]),
                start: int(&control["start"]),
                past_end: boolean(&control["pastEnd"]),
                lar: int(&control["lar"]),
                restarts: uint(&control["restarts"]),
                resumes: uint(&control["resumes"]),
            },
            task: match task_tag {
                "Reading" => Task::Reading,
                "Opening" => Task::Opening,
                "Header" => Task::Header,
                "Writing" => Task::Writing(uint(value)),
                "Held" => Task::Held,
                "LeftOut" => Task::LeftOut,
                "Draining" => Task::Draining,
                "Ended" => Task::Ended,
                other => panic!("unknown Task {other}"),
            },
            object_id: match task_tag {
                "Opening" | "Header" | "Writing" => uint(value),
                _ => 0,
            },
            reason: match task_tag {
                "Ended" => tag(value).to_owned(),
                _ => String::new(),
            },
            next_id: uint(&s["nextId"]),
            evicted: set(&s["evicted"]).iter().map(uint).collect(),
            upstream_open: tag(&s["upstream"]) == "UpOpen",
            unsent: int(&s["unsent"]),
            resumes: uint(&s["resumes"]),
            restarts: uint(&s["restarts"]),
            deadline: usize::try_from(int(&s["deadline"])).ok(),
            wire: s["wire"]
                .as_array()
                .unwrap()
                .iter()
                .map(|stream| Stream {
                    objects: stream["objs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(uint)
                        .collect(),
                    end: match tag(&stream["end"]) {
                        "Open" => End::Open,
                        "Fin" => End::Fin,
                        "Reset" => End::Reset,
                        other => panic!("unknown StreamEnd {other}"),
                    },
                })
                .collect(),
        }
    }

    // The model's guards of the same name: the task is polled only when they
    // say that polling alone takes no step of the model.

    fn holds(&self) -> bool {
        self.control.start == AFTER || !self.control.forward || self.control.resumes != self.resumes
    }

    fn interrupted(&self) -> bool {
        self.control.past_end || self.holds()
    }

    fn next_cached(&self) -> Option<u64> {
        (0..self.next_id)
            .find(|id| i64::try_from(*id).unwrap() >= self.unsent && !self.evicted.contains(id))
    }

    fn lost_before(&self) -> Option<u64> {
        let next = self.next_cached().unwrap_or(u64::MAX);
        self.evicted
            .iter()
            .copied()
            .filter(|&id| i64::try_from(id).unwrap() >= self.unsent && id < next)
            .max()
    }

    fn may_read(&self) -> bool {
        let restarted = self.control.restarts != self.restarts;
        let blocked = !self.interrupted()
            && !restarted
            && self.next_cached().is_none()
            && self.lost_before().is_none()
            && self.upstream_open;
        let waits_for_apply = self.control.resuming && !self.interrupted() && !restarted;
        !blocked && !waits_for_apply
    }

    fn releases_held(&self) -> bool {
        self.control.past_end || (self.control.forward && self.control.start != AFTER)
    }

    fn may_give_up(&self) -> bool {
        !self.releases_held() && !self.upstream_open && !self.control.resuming
    }

    fn polling_takes_a_step(&self) -> bool {
        match self.task {
            Task::Reading => self.may_read(),
            Task::Opening => self.interrupted(),
            Task::Held => self.releases_held() || self.may_give_up(),
            Task::LeftOut => !self.control.past_end && !self.control.resuming,
            _ => false,
        }
    }
}

/// The model's position as a Location, `AFTER` in the next group.
fn location_of(position: i64) -> moqt::object::Location {
    match position {
        BEFORE => location(GROUP_ID - 1, 0),
        AFTER => location(GROUP_ID + 1, 0),
        object_id => location(GROUP_ID, u64::try_from(object_id).unwrap()),
    }
}

/// The reverse of `location_of`; no Location is `BEFORE`.
fn position_of(at: Option<moqt::object::Location>) -> i64 {
    match at {
        Some(at) if at.group_id > GROUP_ID => AFTER,
        Some(at) if at.group_id == GROUP_ID => i64::try_from(at.object_id).unwrap(),
        _ => BEFORE,
    }
}

/// With an End Group, the subscription ends before the group of the subgroup.
fn filter(start: i64, past_end: bool) -> FilterType {
    let location = location_of(start);
    if past_end {
        FilterType::AbsoluteRange {
            location,
            end_group: GROUP_ID - 1,
        }
    } else {
        FilterType::AbsoluteStart { location }
    }
}

/// An update that was taken and is not applied yet.
struct Taken {
    _resuming: ResumingDelivery,
    arrival: u64,
    update: Update,
}

struct Driver<'a> {
    cache: &'a TrackCache,
    /// `None` once the upstream stream ended.
    upstream: Option<OpenSubgroupGuard<'a>>,
    /// Kept alive: the schedule is over once it is dropped.
    _group_sender: GroupSender,
    control: watch::Sender<DeliveryControl>,
    taken: Option<Taken>,
    transport: Arc<Transport>,
    steps: Arc<SendTaskSteps>,
    /// Polled by hand, so that the task runs only when the model says.
    send: BoxFuture<'static, SentSubgroup>,
    sent: Option<SentSubgroup>,
    /// When each Object ID arrived.
    arrived_at: BTreeMap<u64, Instant>,
    /// Whether an `openFail` times the open out rather than failing it.
    times_opens_out: bool,
    lost_an_object: bool,
    /// The `end_reason`s the task may end with.
    end_reasons: &'static [&'static str],
}

impl<'a> Driver<'a> {
    fn new(cache: &'a Arc<TrackCache>, init: &Model, times_opens_out: bool) -> Self {
        let upstream = cache.open_subgroup(stream_key(GROUP_ID));
        let control = DeliveryControl::new(
            PRIORITY,
            init.control.forward,
            &filter(init.control.start, false),
            None,
        )
        .with_delivery_timeout(Some(DELIVERY_TIMEOUT));
        let (control, control_receiver) = watch::channel(control);
        let group_sender = group_sender(
            cache,
            MockPublisher::channel().0,
            mpsc::channel(1).1,
            control_receiver,
            mpsc::channel(1).0,
            Arc::default(),
        );
        let transport = Arc::new(Transport::default());
        let steps = Arc::new(SendTaskSteps::default());
        steps.hold();
        let task = super::GroupSendTask {
            object_id: ObjectCursor::At(u64::try_from(init.unsent).unwrap()),
            ..send_task(GROUP_ID)
        };
        let mut task = stream_send_task(&group_sender, &task, Arc::new(Factory(transport.clone())));
        task.source.position = Some(Arc::new(group_sender.group_positions.enter(GROUP_ID)));
        task.source.steps = steps.clone();
        let mut driver = Self {
            cache,
            upstream: Some(upstream),
            _group_sender: group_sender,
            control,
            taken: None,
            transport,
            steps,
            // Without a task there is no cooperative budget to yield to.
            send: Box::pin(unconstrained(GroupSender::send_stream(task))),
            sent: None,
            arrived_at: BTreeMap::new(),
            times_opens_out,
            lost_an_object: false,
            end_reasons: &[],
        };
        // Up to its first read.
        driver.poll();
        driver.run_up_to_the_next_step(init);
        driver
    }

    /// Runs the task until it waits or ends.
    fn poll(&mut self) {
        if self.sent.is_some() {
            return;
        }
        self.steps.release();
        let mut context = Context::from_waker(Waker::noop());
        if let Poll::Ready(sent) = self.send.as_mut().poll(&mut context) {
            self.sent = Some(sent);
        }
    }

    /// Lets the task go on to wait where the model waits, so that it sees what
    /// changes meanwhile as the relay's task would.
    fn run_up_to_the_next_step(&mut self, model: &Model) {
        if !model.polling_takes_a_step() {
            self.poll();
        }
    }

    fn delivery_deadline(&self, object_id: u64) -> Instant {
        self.arrived_at[&object_id] + DELIVERY_TIMEOUT
    }

    /// The task still waits just before `deadline`, and no longer just after.
    async fn pass(&mut self, deadline: Instant) {
        let waiting = self.transport.pending();
        tokio::time::advance(deadline - DEADLINE_MARGIN - Instant::now()).await;
        self.poll();
        assert_eq!(self.transport.pending(), waiting, "before the deadline");
        assert!(self.sent.is_none(), "ended before the deadline");
        tokio::time::advance(DEADLINE_MARGIN * 2).await;
        self.poll();
    }

    async fn step(&mut self, action: &str, before: &Model, after: &Model) {
        match action {
            "arrive" => {
                tokio::time::advance(ARRIVAL_SPACING).await;
                let object_id = before.next_id;
                self.arrived_at.insert(object_id, Instant::now());
                let object = if object_id == SKIPPABLE {
                    status_object(GROUP_ID, object_id, ObjectStatus::DoesNotExist)
                } else {
                    stream_object(GROUP_ID, object_id)
                };
                let upstream = self.upstream.as_ref().expect("the upstream stream is open");
                upstream.insert(object).expect("the track is well formed");
            }
            "finishUpstream" => self.upstream.take().expect("it is open").finish(),
            "abortUpstream" => drop(self.upstream.take().expect("it is open")),
            "laterGroup" => {
                let later = self.cache.open_subgroup(stream_key(GROUP_ID + 1));
                later
                    .insert(stream_object(GROUP_ID + 1, 0))
                    .expect("the track is well formed");
                later.finish();
            }
            "evict" => {
                for &object_id in after.evicted.difference(&before.evicted) {
                    self.cache.evict_object(location(GROUP_ID, object_id));
                }
            }
            "take" => {
                self.taken = Some(Taken {
                    _resuming: ResumingDelivery::mark(self.control.clone()),
                    arrival: self.cache.arrivals(),
                    update: after.pending,
                });
            }
            // As `SubscribeUpdate::apply` does.
            "applyUpdate" => {
                let Taken {
                    _resuming,
                    arrival,
                    update,
                } = self.taken.take().expect("an update was taken");
                let largest = self.cache.largest_before(arrival);
                self.control.send_modify(|control| {
                    let filter = filter(update.start, update.past_end);
                    let requested =
                        control.requested(PRIORITY, update.forward, Some(filter), largest);
                    control.apply_update(requested);
                });
            }
            "giveUpResume" => drop(self.taken.take()),
            "read" | "openCancel" | "release" | "takenBack" | "giveUp" => self.poll(),
            "openDone" | "headerDone" | "writeDone" | "acknowledged" => {
                self.transport.complete(true);
                self.poll();
            }
            "openFail" if self.times_opens_out => {
                self.pass(self.delivery_deadline(before.object_id)).await;
            }
            "openFail" => {
                self.transport.complete(false);
                self.poll();
            }
            "writeTimeout" => self.pass(self.delivery_deadline(before.object_id)).await,
            "drainTimeout" => {
                let stream = &before.wire[before.deadline.expect("a deadline is set")];
                let last = *stream.objects.last().expect("an object set the deadline");
                self.pass(self.delivery_deadline(last)).await;
            }
            other => panic!("unknown action {other}"),
        }
        if action == "read" && !before.interrupted() && before.restarts == before.control.restarts {
            self.lost_an_object |= before.lost_before().is_some();
        }
        if after.task == Task::Ended && before.task != Task::Ended {
            self.end_reasons = self.expected_end_reasons(action, before, after);
        }
        if after.task == Task::Draining && after.deadline.is_none() {
            tokio::time::advance(DELIVERY_TIMEOUT * 2).await;
            self.poll();
        }
        self.run_up_to_the_next_step(after);
    }

    /// `SentSubgroup::end_reason` of a task the model ends by `action`.
    fn expected_end_reasons(
        &self,
        action: &str,
        before: &Model,
        after: &Model,
    ) -> &'static [&'static str] {
        // What a task that ends without an open stream last recorded.
        let unrecorded: &[&str] = if self.lost_an_object {
            &["evicted"]
        } else {
            &["no_objects"]
        };
        match (after.reason.as_str(), action) {
            ("Finished", "acknowledged") => &["cache_closed"],
            ("Finished", _) => unrecorded,
            ("LeftRange", _) => &["left_range"],
            ("NotResumed", _) => &["not_resumed"],
            ("UpstreamAborted", _) => match before.wire.last() {
                Some(stream) if stream.end == End::Open => &["upstream_aborted"],
                _ => unrecorded,
            },
            ("Timeout", _) => &["delivery_timeout"],
            ("OpenFailed", _) if self.times_opens_out => &["delivery_timeout"],
            ("OpenFailed", _) => &["open_failed"],
            other => panic!("no end_reason for {other:?}"),
        }
    }

    fn task(&self) -> Task {
        if self.sent.is_some() {
            return Task::Ended;
        }
        match (self.transport.pending(), self.steps.last()) {
            (Some(Operation::Open), _) => Task::Opening,
            (Some(Operation::Header), _) => Task::Header,
            (Some(Operation::Write(object_id)), _) => Task::Writing(object_id),
            (Some(Operation::Acknowledgement), _) => Task::Draining,
            (None, SendTaskStep::Read) => Task::Reading,
            (None, SendTaskStep::Held) => Task::Held,
            (None, SendTaskStep::LeftOut) => Task::LeftOut,
        }
    }

    fn check(&self, model: &Model) {
        let control = *self.control.borrow();
        let observed = Control {
            forward: control.forward,
            resuming: control.resuming,
            start: position_of(control.start),
            past_end: control.end_group_exclusive.is_some(),
            lar: position_of(control.largest_at_restart),
            restarts: control.restarts,
            resumes: format!("{:?}", control.resumes).parse().unwrap(),
        };
        assert_eq!(observed, model.control, "the delivery control");
        assert_eq!(self.task(), model.task, "the send task");
        assert_eq!(
            *self.transport.streams.lock().unwrap(),
            model.wire,
            "the downstream streams"
        );
        let Some(sent) = &self.sent else {
            return;
        };
        assert!(
            self.end_reasons.contains(&sent.end_reason),
            "ended as {}, not {:?}",
            sent.end_reason,
            self.end_reasons
        );
        let written: usize = model.wire.iter().map(|stream| stream.objects.len()).sum();
        assert_eq!(sent.object_count, written as u64, "the objects sent");
        assert_eq!(
            sent.unsent,
            ObjectCursor::At(u64::try_from(model.unsent).unwrap()),
            "the next object"
        );
    }
}

async fn replay(
    trace: &Trace,
    times_opens_out: bool,
    outwaits_header: bool,
    replayed: &mut BTreeMap<String, usize>,
) {
    let path = trace.path.display();
    let models: Vec<Model> = trace.states.iter().map(Model::new).collect();
    let cache = Arc::new(TrackCache::new());
    eprintln!("{path} init");
    let mut driver = Driver::new(&cache, &models[0], times_opens_out);
    driver.check(&models[0]);
    for (index, pair) in models.windows(2).enumerate() {
        let [before, after] = pair else {
            unreachable!("windows of two");
        };
        let action = action(&trace.states[index + 1]);
        eprintln!(
            "{path} step {}: {action} -> {:?} unsent={} {:?}",
            index + 1,
            after.task,
            after.unsent,
            after.control,
        );
        driver.step(action, before, after).await;
        driver.check(after);
        *replayed.entry(action.to_owned()).or_default() += 1;
        if outwaits_header && after.task == Task::Header {
            // The header write has no deadline. The trace ends here, as the
            // object's deadline has passed for the steps that follow.
            tokio::time::advance(DELIVERY_TIMEOUT * 2).await;
            driver.poll();
            driver.check(after);
            return;
        }
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_every_trace(async |trace, replayed| {
        replay(trace, trace.index % 2 == 1, trace.index % 10 == 0, replayed).await;
    });
}
