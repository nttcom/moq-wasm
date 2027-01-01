use bytes::Bytes;
use moqt::{
    TransportSendError,
    object::{
        DataStreamResetCode, DatagramDelivery, ForwardingPreference, Object, SubgroupPart,
        UnencodableObject,
    },
};
use std::{ops::Range, pin::pin, sync::Arc, time::Duration};

use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinSet,
    time::Instant,
};
use tracing::{Instrument, Span};

use crate::modules::{
    data_plane::cache::{
        cached_object::{CachedObject, object_memory_len},
        subgroup_key::SubgroupKey,
        track_cache::{
            GroupRunsToken, NextDatagram, NextObject, PartialEnd, PartialObject, TrackCache,
            TrackMalformed,
        },
    },
    domain::{
        delivery_control::{DeliveryControl, Resumes, starts_before},
        delivery_stats::DeliveryStats,
        object_cursor::ObjectCursor,
        publish_done_reason::PublishDoneReason,
        session_id::SessionId,
        session_peer::SessionPeer,
        single_preference::{SinglePreference, converted_datagram_subgroup},
        track_key::TrackKey,
    },
    session::data_sender::{
        DataSender, datagram_sender::DatagramSender, stream_sender_factory::StreamSenderFactory,
    },
};

#[cfg(test)]
use crate::modules::test_support::send_task_steps::{SendTaskStep, SendTaskSteps};

use super::{
    group_positions::{GroupPosition, GroupPositions},
    preemptible_streams::{PreemptibleStream, PreemptibleStreams},
    runner::Downstream,
    scheduler::{GroupSendTask, resolve_start_location},
    sending_bytes::{SendingBytes, SendingPermit},
};

const MAX_CONCURRENT_SEND_TASKS: usize = 256;
/// How long a group waits for stream credit. Past it:
/// - without a DELIVERY TIMEOUT, the subscription must deliver every object
///   (draft-14 §9.2.1.2), so it ends with TOO_FAR_BEHIND; the reset of its
///   open streams returns their credit to the session's other subscriptions.
/// - with a DELIVERY TIMEOUT, only the group drops.
const STREAM_CREDIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a send task to a relay whose subscription ended waits for the next
/// object of a group that only relays still send. It starts once the last object
/// is written, so it is also the time that object has to arrive before the reset
/// of its stream, which drops what the peer has not read.
const RELAY_QUIET_TIME: Duration = Duration::from_secs(1);

/// A piece of an arriving object, however short, keeps alive the buffer it was
/// read into: `moqt` reads streams into 64 KiB buffers.
const PIECE_BUFFER: usize = 64 * 1024;

type SharedStreamSenderFactory = Arc<dyn StreamSenderFactory>;

pub(crate) struct DeliverySignals {
    pub(crate) delivery_control_receiver: watch::Receiver<DeliveryControl>,
    pub(crate) upstream_end_receiver: watch::Receiver<bool>,
}

pub(crate) struct GroupSender {
    cache: Arc<TrackCache>,
    downstream: Downstream,
    receiver: mpsc::Receiver<GroupSendTask>,
    delivery_stats: Arc<DeliveryStats>,
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    upstream_end_receiver: watch::Receiver<bool>,
    group_positions: GroupPositions,
    schedule_over_sender: watch::Sender<bool>,
    /// A permit for each send task that may run, `MAX_CONCURRENT_SEND_TASKS`.
    send_slots: Arc<Semaphore>,
    unencodable: Unencodable,
}

#[derive(Clone)]
struct Unencodable {
    track_key: TrackKey,
    session_id: SessionId,
    request_id: u64,
    subscription_end_sender: mpsc::Sender<PublishDoneReason>,
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    Object,
    Stream,
    /// Only this object is skipped and the stream stays open.
    Nothing,
}

impl Unencodable {
    fn refuse(&self, field: UnencodableObject, group_id: u64, object_id: Option<u64>) -> Refusal {
        let (track_namespace, track_name) =
            (&self.track_key.track_namespace, &self.track_key.track_name);
        match field {
            UnencodableObject::ExtensionHeaders { .. }
            | UnencodableObject::ExtensionHeadersLength { .. } => {
                tracing::warn!(
                    session_id = %self.session_id, request_id = self.request_id,
                    %track_namespace, %track_name, group_id, object_id, error = %field,
                    "object skipped: the subscriber's draft cannot carry its extension headers"
                );
                Refusal::Object
            }
            UnencodableObject::DoesNotExistStatus => {
                tracing::warn!(
                    session_id = %self.session_id, request_id = self.request_id,
                    %track_namespace, %track_name, group_id, object_id, error = %field,
                    "object skipped: the subscriber's draft cannot carry its status"
                );
                Refusal::Nothing
            }
            UnencodableObject::SubgroupId { subgroup_id } => {
                tracing::warn!(
                    session_id = %self.session_id, request_id = self.request_id,
                    %track_namespace, %track_name, group_id, subgroup_id, error = %field,
                    "subgroup not sent: the subscriber's draft cannot carry its Subgroup ID"
                );
                Refusal::Stream
            }
            _ => {
                tracing::warn!(
                    session_id = %self.session_id, request_id = self.request_id,
                    %track_namespace, %track_name, group_id, object_id, error = %field,
                    "subscription ended: the subscriber's draft cannot carry an object's location"
                );
                let _ = self
                    .subscription_end_sender
                    .try_send(PublishDoneReason::unencodable_object());
                Refusal::Stream
            }
        }
    }

    async fn refuse_and_reset(
        &self,
        field: UnencodableObject,
        group_id: u64,
        object_id: Option<u64>,
        sender: Option<Box<dyn DataSender>>,
        delivery_stats: &DeliveryStats,
    ) -> Refusal {
        let refusal = self.refuse(field, group_id, object_id);
        GroupSender::reset(sender, delivery_stats, DataStreamResetCode::InternalError).await;
        refusal
    }
}

struct SubgroupSource {
    key: SubgroupKey,
    generation: usize,
    cache: Arc<TrackCache>,
    subscriber_peer: SessionPeer,
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    upstream_end_receiver: watch::Receiver<bool>,
    /// When to give up on the object at this cursor (`RELAY_QUIET_TIME`). Kept
    /// here because a read is restarted without anything new, for example when
    /// its group moves up.
    quiet_deadline: Option<(ObjectCursor, Instant)>,
    resumes: Resumes,
    restarts: u64,
    schedule_over_receiver: watch::Receiver<bool>,
    position: Option<Arc<GroupPosition>>,
    _group_runs: GroupRunsToken,
    send_slots: Arc<Semaphore>,
    /// The task's share of `send_slots`.
    send_slot: Option<OwnedSemaphorePermit>,
    #[cfg(test)]
    steps: Arc<SendTaskSteps>,
}

enum SubgroupNext {
    Cache(NextObject),
    Malformed,
    /// draft-14 §10.4.3: the group lies at or past the End Group, so an open
    /// stream is reset and the subgroup is not delivered any more.
    PastEnd,
    /// The group lies before the Start Location, or Forward is 0 or has been
    /// 0 since the task last delivered. An open stream is reset (draft-18
    /// §11.4.3), and the subgroup may continue on a new stream (see
    /// `SubgroupSource::held`).
    Held,
    Reprioritized,
    /// A Start Location moved back since the task last looked (draft-18
    /// §10.9.1); see `SubgroupSource::follow_restart`.
    Restarted,
    /// The object with this ID lies before the Start Location, so it is not
    /// sent.
    BelowStart(u64),
}

enum DatagramNext {
    Cache(NextDatagram),
    End,
    /// The group lies at or past the End Group.
    PastEnd,
    Held,
}

fn interruption(
    control: &DeliveryControl,
    group_id: u64,
    resumes: Resumes,
    stream_priority: Option<u8>,
) -> Option<SubgroupNext> {
    if control.is_past_end(group_id) {
        Some(SubgroupNext::PastEnd)
    } else if !control.contains_group(group_id) || !control.forward || control.resumes != resumes {
        Some(SubgroupNext::Held)
    } else {
        stream_priority
            .is_some_and(|priority| priority != control.subscriber_priority)
            .then_some(SubgroupNext::Reprioritized)
    }
}

async fn position_moved(
    position: Option<&GroupPosition>,
    priority: Option<moqt::object::StreamPriority>,
) {
    match (position, priority) {
        (Some(position), Some(priority)) => position.moved_from(priority.group_position).await,
        _ => std::future::pending().await,
    }
}

/// Owns clones of its receivers so it can be followed while the source is borrowed.
#[derive(Clone)]
struct LivePriority {
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    position: Option<Arc<GroupPosition>>,
    followed: moqt::object::StreamPriority,
}

impl LivePriority {
    fn current(&self) -> moqt::object::StreamPriority {
        moqt::object::StreamPriority {
            subscriber_priority: self.delivery_control_receiver.borrow().subscriber_priority,
            group_position: self.position.as_deref().map_or(0, GroupPosition::current),
            ..self.followed
        }
    }

    async fn changed(&mut self) {
        let from = self.followed;
        tokio::select! {
            Ok(_) = self
                .delivery_control_receiver
                .wait_for(|control| control.subscriber_priority != from.subscriber_priority) => {}
            () = position_moved(self.position.as_deref(), Some(from)) => {}
        }
        self.followed = self.current();
    }
}

/// Two relays that feed each other a group would each wait for the other to end
/// it, so once its subscription ended a relay waits only `RELAY_QUIET_TIME` for
/// what only relays still send.
async fn read_until_quiet<Read: Future>(
    subscriber_peer: SessionPeer,
    upstream_end_receiver: &mut watch::Receiver<bool>,
    quiet_deadline: &mut Option<(ObjectCursor, Instant)>,
    from: ObjectCursor,
    read: impl Fn(SessionPeer) -> Read,
) -> Read::Output {
    if subscriber_peer == SessionPeer::Relay {
        let quiet = async {
            if upstream_end_receiver
                .wait_for(|ended| *ended)
                .await
                .is_err()
            {
                std::future::pending::<()>().await;
            }
            let deadline = match *quiet_deadline {
                Some((cursor, deadline)) if cursor == from => deadline,
                _ => Instant::now() + RELAY_QUIET_TIME,
            };
            *quiet_deadline = Some((from, deadline));
            tokio::time::sleep_until(deadline).await;
        };
        tokio::select! {
            biased;
            read = read(SessionPeer::Client) => return read,
            () = quiet => {}
        }
    }
    read(subscriber_peer).await
}

/// What `read_until_quiet` returns while no update is being applied: nothing is
/// sent, skipped or ended on meanwhile, as what was read may be owed only under
/// the control the update is about to set. It is read again once that is
/// applied, as it may have expired or been evicted by then.
async fn once_applied<Read: Future>(
    mut control: watch::Receiver<DeliveryControl>,
    subscriber_peer: SessionPeer,
    upstream_end_receiver: &mut watch::Receiver<bool>,
    quiet_deadline: &mut Option<(ObjectCursor, Instant)>,
    from: ObjectCursor,
    read: impl Fn(SessionPeer) -> Read,
) -> Read::Output {
    loop {
        let value = read_until_quiet(
            subscriber_peer,
            upstream_end_receiver,
            quiet_deadline,
            from,
            &read,
        )
        .await;
        if !control.borrow().resuming {
            return value;
        }
        let _ = control.wait_for(|control| !control.resuming).await;
    }
}

impl SubgroupSource {
    /// The instant after which an object received at `received_at` is not sent
    /// (draft-14 §9.2.1.2); `None` without a DELIVERY TIMEOUT.
    fn delivery_deadline(&self, received_at: Instant) -> Option<Instant> {
        let timeout = self.delivery_control_receiver.borrow().delivery_timeout?;
        Some(received_at + timeout)
    }

    fn stream_priority(
        &self,
        publisher_priority: u8,
        subgroup_id: u64,
    ) -> moqt::object::StreamPriority {
        moqt::object::StreamPriority {
            subscriber_priority: self.delivery_control_receiver.borrow().subscriber_priority,
            publisher_priority,
            group_position: self.position.as_deref().map_or(0, GroupPosition::current),
            subgroup_id,
        }
    }

    fn live_priority(&self, publisher_priority: u8, subgroup_id: u64) -> LivePriority {
        LivePriority {
            delivery_control_receiver: self.delivery_control_receiver.clone(),
            position: self.position.clone(),
            followed: self.stream_priority(publisher_priority, subgroup_id),
        }
    }

    async fn next(
        &mut self,
        from: ObjectCursor,
        stream_priority: Option<moqt::object::StreamPriority>,
    ) -> SubgroupNext {
        let group_id = self.key.group_id();
        let resumes = self.resumes;
        let restarts = self.restarts;
        let moved = position_moved(self.position.as_deref(), stream_priority);
        let stream_priority = stream_priority.map(|priority| priority.subscriber_priority);
        let of = |control: &DeliveryControl| {
            interruption(control, group_id, resumes, stream_priority)
                .or_else(|| (control.restarts != restarts).then_some(SubgroupNext::Restarted))
        };
        let applied = self.delivery_control_receiver.clone();
        let receiver = &mut self.delivery_control_receiver;
        let interrupted = async {
            let interruption = receiver
                .wait_for(|control| of(control).is_some())
                .await
                .ok()
                .and_then(|control| of(&control));
            match interruption {
                Some(interruption) => interruption,
                None => std::future::pending().await,
            }
        };
        let (cache, key, generation) = (&self.cache, self.key, self.generation);
        let next = once_applied(
            applied,
            self.subscriber_peer,
            &mut self.upstream_end_receiver,
            &mut self.quiet_deadline,
            from,
            |peer| cache.next_subgroup_object_for(key, generation, from, peer),
        );
        tokio::select! {
            biased;
            interruption = interrupted => interruption,
            () = moved => SubgroupNext::Reprioritized,
            next = next => {
                match next {
                    Ok(next) => {
                        let control = self.delivery_control_receiver.borrow();
                        of(&control).unwrap_or_else(|| {
                            let location = match &next {
                                NextObject::Object(cached) => cached.object.location,
                                NextObject::Partial(partial) => partial.object.location,
                                _ => return SubgroupNext::Cache(next),
                            };
                            if control.start.is_some_and(|start| location < start) {
                                SubgroupNext::BelowStart(location.object_id)
                            } else {
                                SubgroupNext::Cache(next)
                            }
                        })
                    }
                    Err(TrackMalformed) => SubgroupNext::Malformed,
                }
            }
        }
    }

    /// Takes in the latest restart and returns where this group is served
    /// from since then: like a new subscription, past the Largest Object at
    /// that update.
    fn follow_restart(&mut self) -> Option<ObjectCursor> {
        let control = self.delivery_control_receiver.borrow();
        self.restarts = control.restarts;
        let start = resolve_start_location(control.start, &control.largest_at_restart)?;
        match self.key.group_id().cmp(&start.group_id) {
            std::cmp::Ordering::Less => None,
            std::cmp::Ordering::Equal => Some(ObjectCursor::At(start.object_id)),
            std::cmp::Ordering::Greater => Some(ObjectCursor::At(0)),
        }
    }

    async fn next_datagram(&mut self, from_seq: u64) -> DatagramNext {
        let group_id = self.key.group_id();
        let resumes = self.resumes;
        let applied = self.delivery_control_receiver.clone();
        let receiver = &mut self.delivery_control_receiver;
        let past_end = async {
            let waited = receiver.wait_for(|control| control.is_past_end(group_id));
            if waited.await.is_err() {
                std::future::pending().await
            }
        };
        let (cache, key, generation) = (&self.cache, self.key, self.generation);
        let next = once_applied(
            applied,
            self.subscriber_peer,
            &mut self.upstream_end_receiver,
            &mut self.quiet_deadline,
            ObjectCursor::At(from_seq),
            |peer| cache.next_datagram_for(key, generation, from_seq, peer),
        );
        tokio::select! {
            biased;
            () = past_end => DatagramNext::PastEnd,
            next = next => {
                match next {
                    Ok(next) => match interruption(
                        &self.delivery_control_receiver.borrow(),
                        group_id,
                        resumes,
                        None,
                    ) {
                        Some(SubgroupNext::PastEnd) => DatagramNext::PastEnd,
                        Some(SubgroupNext::Held) => DatagramNext::Held,
                        _ => DatagramNext::Cache(next),
                    },
                    Err(TrackMalformed) => DatagramNext::End,
                }
            }
        }
    }

    /// Whether an object of the subgroup was received in one of these Object ID
    /// gaps at or after the Start Location.
    fn gaps_received_object(&self, gaps: &[Range<u64>]) -> bool {
        if gaps.is_empty() {
            return false;
        }
        let group_id = self.key.group_id();
        let start = self
            .delivery_control_receiver
            .borrow()
            .start
            .filter(|start| start.group_id == group_id)
            .map_or(0, |start| start.object_id);
        let gaps = gaps.iter().map(|gap| gap.start.max(start)..gap.end);
        self.cache.received_object_in(self.key, gaps)
    }

    async fn released(&mut self, ended: impl Future<Output = ()>) -> Option<DeliveryControl> {
        let group_id = self.key.group_id();
        let releases = |control: &DeliveryControl| control.releases_held(group_id);
        let schedule_over = self.schedule_over_receiver.wait_for(|over| *over);
        let mut resuming_receiver = self.delivery_control_receiver.clone();
        let over = async {
            tokio::select! {
                () = ended => {}
                _ = schedule_over => {}
            }
            // What the task holds is still to send if delivery resumes.
            let _ = resuming_receiver
                .wait_for(|control| !control.resuming)
                .await;
        };
        let released = self.delivery_control_receiver.wait_for(releases);
        let released = tokio::select! {
            biased;
            released = released => Some(*released.ok()?),
            () = over => None,
        };
        let control =
            released.or_else(|| Some(*self.delivery_control_receiver.borrow()).filter(releases))?;
        // Past the End Group the task reads on, to be told `PastEnd`, and
        // follows the resume only once an update takes the group back.
        if !control.is_past_end(group_id) {
            self.resumes = control.resumes;
        }
        Some(control)
    }

    /// An update can take a group back in that an End Group left out before
    /// the scheduler saw that End Group, and the scheduler takes no run twice.
    /// Waits for such an update, or for the end of the schedule, which the End
    /// Group brings once the scheduler sees it, and returns whether the group
    /// is back.
    async fn back_within_end_group(&mut self) -> bool {
        #[cfg(test)]
        self.steps.before(SendTaskStep::LeftOut).await;
        // A waiting task gives its slot up: these tasks would otherwise stop
        // the next one, and with it the end of the schedule, from being taken.
        let had_slot = self.send_slot.take().is_some();
        let group_id = self.key.group_id();
        let within =
            move |control: &DeliveryControl| !control.resuming && !control.is_past_end(group_id);
        let mut back = tokio::select! {
            biased;
            control = self.delivery_control_receiver.wait_for(within) => control.is_ok(),
            _ = self.schedule_over_receiver.wait_for(|over| *over) => false,
        };
        if !back {
            // An update not yet applied may still take the group back.
            back = self
                .delivery_control_receiver
                .wait_for(|control| !control.resuming)
                .await
                .is_ok_and(|control| within(&control));
        }
        if back && had_slot {
            self.send_slot = self.send_slots.clone().acquire_owned().await.ok();
        }
        back
    }

    async fn held_datagram(&mut self) -> Option<Option<moqt::object::Location>> {
        let (key, generation, cache) = (self.key, self.generation, self.cache.clone());
        let run_ended = async move {
            let _ = cache.datagram_run_ended_or_wait(key, generation).await;
        };
        let control = self.released(run_ended).await?;
        Some(control.largest_at_restart)
    }

    async fn held(&mut self, unsent: ObjectCursor) -> Option<ObjectCursor> {
        let (key, generation, cache) = (self.key, self.generation, self.cache.clone());
        let subgroup_ended = async move {
            let mut cursor = unsent;
            loop {
                cursor = match cache
                    .next_subgroup_object_or_wait(key, generation, cursor)
                    .await
                {
                    Ok(NextObject::Object(object)) => {
                        ObjectCursor::after(object.object.location.object_id)
                    }
                    Ok(NextObject::Partial(partial)) => {
                        ObjectCursor::after(partial.object.location.object_id)
                    }
                    Ok(NextObject::Evicted { resume_from }) => resume_from,
                    _ => break,
                };
            }
        };
        let control = self.released(subgroup_ended).await?;
        let group_id = self.key.group_id();
        if control.is_past_end(group_id) {
            return Some(unsent);
        }
        control
            .resume_object_id(group_id, unsent)
            .map(ObjectCursor::At)
    }
}

struct ArrivingDatagrams {
    source: SubgroupSource,
    from_seq: u64,
    start: Option<moqt::object::Location>,
    resume_after: Option<moqt::object::Location>,
}

impl ArrivingDatagrams {
    fn new(source: SubgroupSource, object_id: ObjectCursor) -> Self {
        let group_id = source.key.group_id();
        Self {
            source,
            from_seq: 0,
            start: object_id
                .object_id()
                .map(|object_id| moqt::object::Location {
                    group_id,
                    object_id,
                }),
            resume_after: None,
        }
    }

    fn admitted(&mut self, location: moqt::object::Location) -> bool {
        let control = *self.source.delivery_control_receiver.borrow();
        if control.restarts != self.source.restarts {
            self.source.restarts = control.restarts;
            let restarted = resolve_start_location(control.start, &control.largest_at_restart);
            if starts_before(restarted, self.start) {
                self.start = restarted;
            }
        }
        self.start.is_some_and(|start| location >= start)
            && control.start.is_some_and(|start| location >= start)
            && self.resume_after.is_none_or(|after| location > after)
    }

    async fn next(&mut self) -> Option<Arc<CachedObject>> {
        loop {
            match self.source.next_datagram(self.from_seq).await {
                DatagramNext::Cache(NextDatagram::Object { seq, object }) => {
                    self.from_seq = seq.saturating_add(1);
                    if self.admitted(object.object.location) {
                        return Some(object);
                    }
                }
                DatagramNext::Cache(NextDatagram::Skipped { next_seq }) => {
                    self.from_seq = next_seq;
                }
                DatagramNext::Cache(NextDatagram::Finished | NextDatagram::Aborted)
                | DatagramNext::End => return None,
                DatagramNext::PastEnd => {
                    if !self.source.back_within_end_group().await {
                        return None;
                    }
                }
                DatagramNext::Held => match self.source.held_datagram().await {
                    Some(largest) => {
                        if let Some(largest) = largest {
                            let resumable = self
                                .source
                                .delivery_control_receiver
                                .borrow()
                                .resume_object_id(self.source.key.group_id(), ObjectCursor::At(0))
                                .is_some();
                            if !resumable {
                                return None;
                            }
                            self.resume_after = Some(
                                self.resume_after
                                    .map_or(largest, |after| after.max(largest)),
                            );
                        }
                    }
                    None => return None,
                },
            }
        }
    }
}

struct Preemptible {
    stream: PreemptibleStream,
    live: LivePriority,
}

/// What a subgroup holds for one downstream stream, dropped with it.
struct OpenStream {
    sender: Box<dyn DataSender>,
    priority: moqt::object::StreamPriority,
    preemptible: Option<Preemptible>,
    /// The delivery deadline of the last object written.
    last_deadline: Option<Instant>,
    /// The Object ID gaps the stream jumped over.
    gaps: Vec<Range<u64>>,
    first_object_id: Option<u64>,
    /// The Object ID the stream's header named as the subgroup's first.
    claimed_first: Option<u64>,
}

struct StreamSendTask {
    source: SubgroupSource,
    object_id: ObjectCursor,
    factory: SharedStreamSenderFactory,
    preemptible_streams: Arc<PreemptibleStreams>,
    sending_bytes: Arc<SendingBytes>,
    delivery_stats: Arc<DeliveryStats>,
    unencodable: Unencodable,
    /// The session then keeps the track on subgroups.
    keeps_one_preference: bool,
}

impl GroupSender {
    pub(crate) fn new(
        track_key: TrackKey,
        cache: Arc<TrackCache>,
        downstream: Downstream,
        receiver: mpsc::Receiver<GroupSendTask>,
        delivery_stats: Arc<DeliveryStats>,
        signals: DeliverySignals,
        subscription_end_sender: mpsc::Sender<PublishDoneReason>,
    ) -> Self {
        let DeliverySignals {
            delivery_control_receiver,
            upstream_end_receiver,
        } = signals;
        Self {
            group_positions: GroupPositions::new(downstream.subscription.group_order()),
            unencodable: Unencodable {
                track_key,
                session_id: downstream.session_id,
                request_id: downstream.subscription.request_id(),
                subscription_end_sender,
            },
            cache,
            downstream,
            receiver,
            delivery_stats,
            delivery_control_receiver,
            upstream_end_receiver,
            schedule_over_sender: watch::channel(false).0,
            send_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SEND_TASKS)),
        }
    }

    fn source(&self, task: &GroupSendTask, position: Option<Arc<GroupPosition>>) -> SubgroupSource {
        SubgroupSource {
            key: task.key,
            generation: task.generation,
            cache: self.cache.clone(),
            subscriber_peer: self.downstream.peer,
            delivery_control_receiver: self.delivery_control_receiver.clone(),
            upstream_end_receiver: self.upstream_end_receiver.clone(),
            quiet_deadline: None,
            resumes: task.resumes,
            restarts: task.restarts,
            schedule_over_receiver: self.schedule_over_sender.subscribe(),
            position,
            _group_runs: self.cache.hold_group_runs(task.key.group_id()),
            send_slots: self.send_slots.clone(),
            send_slot: None,
            #[cfg(test)]
            steps: Arc::default(),
        }
    }

    fn stream_factory(
        &self,
        stream_factory: &mut Option<SharedStreamSenderFactory>,
    ) -> SharedStreamSenderFactory {
        stream_factory
            .get_or_insert_with(|| {
                Arc::from(
                    self.downstream
                        .egress
                        .publisher
                        .new_stream_factory(&self.downstream.subscription),
                )
            })
            .clone()
    }

    pub(crate) async fn run(mut self) {
        let mut stream_factory: Option<SharedStreamSenderFactory> = None;
        let mut joinset = JoinSet::<()>::new();
        let track_alias = self.downstream.subscription.track_alias();
        // draft-14 §10 gives a track one forwarding preference; a draft-18
        // upstream may mix them (§11).
        let keeps_one_preference = !self
            .downstream
            .egress
            .publisher
            .mixes_forwarding_preferences();
        let mut single_preference: Option<SinglePreference> = None;
        let send_slots = self.send_slots.clone();

        loop {
            tokio::select! {
                task = async {
                    // Only once a task may start. The slot is not held while
                    // waiting, so that a task coming back within the End
                    // Group can take it.
                    drop(send_slots.acquire().await);
                    self.receiver.recv().await
                }, if !*self.schedule_over_sender.borrow() => {
                    let Some(task) = task else {
                        self.schedule_over_sender.send_replace(true);
                        continue;
                    };
                    let arrived_as_datagram = matches!(task.key, SubgroupKey::Datagram { .. });
                    let as_datagram = if keeps_one_preference {
                        let preference = *single_preference.get_or_insert_with(|| {
                            let first = if arrived_as_datagram {
                                SinglePreference::Datagrams
                            } else {
                                SinglePreference::Subgroups
                            };
                            self.cache
                                .fix_single_preference(self.downstream.session_id, first)
                        });
                        preference == SinglePreference::Datagrams
                    } else {
                        arrived_as_datagram
                    };
                    let send_slot = send_slots.clone().acquire_owned().await.ok();
                    if as_datagram {
                        let mut send = DatagramSendTask {
                            source: self.source(&task, None),
                            object_id: task.object_id,
                            egress: DatagramEgress {
                                track_alias,
                                sender: self
                                    .downstream
                                    .egress
                                    .publisher
                                    .new_datagram(&self.downstream.subscription),
                                delivery_stats: self.delivery_stats.clone(),
                                unencodable: self.unencodable.clone(),
                            },
                        };
                        send.source.send_slot = send_slot;
                        if arrived_as_datagram {
                            joinset.spawn(Self::send_arriving_datagrams(send));
                        } else {
                            joinset.spawn(Self::send_datagram_task(send));
                        }
                        continue;
                    }
                    let factory = self.stream_factory(&mut stream_factory);
                    let position = Arc::new(self.group_positions.enter(task.key.group_id()));
                    let mut send = StreamSendTask {
                        source: self.source(&task, Some(position)),
                        object_id: task.object_id,
                        factory,
                        preemptible_streams: self.downstream.egress.preemptible_streams.clone(),
                        sending_bytes: self.downstream.egress.sending_bytes.clone(),
                        delivery_stats: self.delivery_stats.clone(),
                        unencodable: self.unencodable.clone(),
                        keeps_one_preference,
                    };
                    send.source.send_slot = send_slot;
                    match task.key {
                        SubgroupKey::Stream { group_id, subgroup_id } => {
                            let span = tracing::debug_span!(
                                "relay.dataplane.egress.stream",
                                track_namespace = %self.unencodable.track_key.track_namespace, track_name = %self.unencodable.track_key.track_name,
                                track_alias = track_alias,
                                group_id = group_id,
                                subgroup_id = subgroup_id,
                                object_id = task.object_id.object_id(),
                                object_count = tracing::field::Empty,
                                end_reason = tracing::field::Empty,
                            );
                            // Also instrument with the track span, so the task stays inside it
                            // when the debug stream span is disabled.
                            joinset.spawn(
                                Self::send_stream_task(send, span.clone())
                                    .instrument(span)
                                    .instrument(Span::current()),
                            );
                        }
                        SubgroupKey::Datagram { .. } => {
                            joinset.spawn(Self::send_datagrams_on_streams(send));
                        }
                    }
                }
                Some(result) = joinset.join_next() => {
                    if let Err(e) = result {
                        tracing::error!(error = ?e, "egress send task panicked");
                    }
                }
                else => break,
            }
        }
    }

    async fn send_stream_task(task: StreamSendTask, span: Span) {
        let sent = Self::send_stream(task).await;
        span.record("object_count", sent.object_count);
        span.record("end_reason", sent.end_reason);
    }

    /// When an update resumes a held subgroup, it continues on a new
    /// stream past the Largest Object at that update: draft-18 §11.4.3 lets
    /// the publisher reopen a subgroup after Forward 0→1, and §10.9.1 serves
    /// a start moved back like a new subscription.
    async fn send_stream(mut task: StreamSendTask) -> SentSubgroup {
        let SubgroupKey::Stream {
            group_id,
            subgroup_id,
        } = task.source.key
        else {
            unreachable!("run() spawns send_stream_task only for SubgroupKey::Stream");
        };
        let mut sent = SentSubgroup {
            object_count: 0,
            end_reason: "no_objects",
            unsent: task.object_id,
        };
        let mut open: Option<OpenStream> = None;
        // Every object from the reader's start, or from where it last resumed,
        // up to here was sent.
        let mut given_until = task.object_id;
        // The bytes waited for, kept until the object is read from the cache again.
        let mut waited: Option<SendingPermit> = None;
        loop {
            #[cfg(test)]
            task.source.steps.before(SendTaskStep::Read).await;
            let next = {
                let priority = open.as_ref().map(|open| open.priority);
                let mut next = pin!(task.source.next(sent.unsent, priority));
                let next = std::future::poll_fn(|cx| {
                    let polled = next.as_mut().poll(cx);
                    // Nothing to send yet, so the bytes are not kept.
                    if polled.is_pending() {
                        waited = None;
                    }
                    polled
                });
                let preemptible = open.as_mut().and_then(|open| open.preemptible.as_mut());
                unless_preempted(preemptible, within(None, next)).await
            };
            let Some(next) = next else {
                sent.end_reason = Self::timed_out(open, &task).await;
                return sent;
            };
            let next = match next {
                // `given_until` stops at the first object the reader missed.
                SubgroupNext::Cache(NextObject::Aborted)
                    if given_until == sent.unsent
                        && task.source.cache.reached_fin(
                            task.source.key,
                            task.source.generation,
                            given_until,
                        ) =>
                {
                    SubgroupNext::Cache(NextObject::Finished)
                }
                next => next,
            };
            let (next, (object_id, publisher_priority), deadline) = match next {
                SubgroupNext::Cache(NextObject::Object(object)) => {
                    let first = &object.object;
                    let first = (first.location.object_id, first.publisher_priority);
                    let deadline = task.source.delivery_deadline(object.received_at);
                    (NextObject::Object(object), first, deadline)
                }
                SubgroupNext::Cache(NextObject::Partial(partial)) => {
                    let first = &partial.object;
                    let first = (first.location.object_id, first.publisher_priority);
                    let deadline = task.source.delivery_deadline(partial.received_at);
                    (NextObject::Partial(partial), first, deadline)
                }
                SubgroupNext::Cache(NextObject::Evicted { resume_from }) => {
                    Self::abandon_stream(&task, &mut open, DataStreamResetCode::InternalError)
                        .await;
                    sent.end_reason = "evicted";
                    sent.unsent = resume_from;
                    continue;
                }
                SubgroupNext::Cache(NextObject::Finished) => {
                    drop(waited.take());
                    if let Some(mut stream) = open {
                        // draft-14 §10.4.3, draft-18 §11.4.3: a FIN also claims
                        // an object that came after the stream passed its ID.
                        if task.source.gaps_received_object(&stream.gaps) {
                            sent.end_reason = "passed_late_object";
                            Self::reset(
                                Some(stream.sender),
                                &task.delivery_stats,
                                DataStreamResetCode::InternalError,
                            )
                            .await;
                            return sent;
                        }
                        if let Err(error) = stream.sender.close().await {
                            tracing::warn!(?error, "failed to close egress stream sender");
                        }
                        sent.end_reason = "cache_closed";
                        // A closed stream's data stays in the connection's shared send buffer until
                        // it is acknowledged, so the delivery timeout still covers it.
                        if !Self::drained(&mut stream, &task).await {
                            sent.end_reason = Self::timed_out(Some(stream), &task).await;
                        }
                    }
                    return sent;
                }
                SubgroupNext::Cache(NextObject::Aborted) => {
                    // draft-14 §10.4.3: a subgroup that ended upstream without a FIN
                    // may be missing objects, so the downstream stream is reset.
                    if open.is_some() {
                        sent.end_reason = "upstream_aborted";
                    }
                    Self::reset(
                        open.map(|open| open.sender),
                        &task.delivery_stats,
                        DataStreamResetCode::InternalError,
                    )
                    .await;
                    return sent;
                }
                // The runner terminates the subscription with PUBLISH_DONE; a FIN
                // here would claim the partial subgroup is complete.
                SubgroupNext::Malformed => {
                    sent.end_reason = "malformed_track";
                    return sent;
                }
                SubgroupNext::PastEnd => {
                    waited = None;
                    Self::abandon_stream(&task, &mut open, DataStreamResetCode::Cancelled).await;
                    if !task.source.back_within_end_group().await {
                        sent.end_reason = "left_range";
                        return sent;
                    }
                    continue;
                }
                SubgroupNext::Reprioritized => {
                    if let Some(stream) = open.as_mut() {
                        Self::reprioritize(&task, &mut stream.sender, &mut stream.priority).await;
                    }
                    continue;
                }
                SubgroupNext::Restarted => {
                    // A stream cannot go back to a lower Object ID, so only a
                    // task whose stream was given no object does. An arriving
                    // object goes out although the Largest Object told does
                    // not count it, so a stream can owe IDs below its first
                    // object: they are a gap of it, and it ends with a reset
                    // if one of them came.
                    if let Some(first) = task.source.follow_restart() {
                        match open
                            .as_mut()
                            .and_then(|open| Some((open.first_object_id?, &mut open.gaps)))
                        {
                            Some((given, gaps)) => gaps.extend(
                                first
                                    .object_id()
                                    .filter(|&owed| owed < given)
                                    .map(|owed| owed..given),
                            ),
                            None => {
                                sent.unsent = sent.unsent.min(first);
                                given_until = given_until.min(first);
                            }
                        }
                    }
                    continue;
                }
                SubgroupNext::BelowStart(object_id) => {
                    Self::abandon_stream(&task, &mut open, DataStreamResetCode::Cancelled).await;
                    sent.unsent = ObjectCursor::after(object_id);
                    // Left out on purpose, so not one the reader missed.
                    if given_until == ObjectCursor::At(object_id) {
                        given_until = sent.unsent;
                    }
                    continue;
                }
                SubgroupNext::Held => {
                    waited = None;
                    if open.is_some() {
                        tracing::debug!("subgroup held by an update; resetting egress stream");
                    }
                    Self::abandon_stream(&task, &mut open, DataStreamResetCode::Cancelled).await;
                    #[cfg(test)]
                    task.source.steps.before(SendTaskStep::Held).await;
                    match task.source.held(sent.unsent).await {
                        Some(object_id) => {
                            sent.unsent = object_id;
                            given_until = object_id;
                        }
                        None => {
                            sent.end_reason = "not_resumed";
                            return sent;
                        }
                    }
                    continue;
                }
            };
            if open.is_none() {
                // No object of a group precedes Object ID 0.
                let first_object = object_id == 0 || next.starts_subgroup();
                // Every object of a subgroup has this priority (draft-14 §10.4.2).
                drop(next);
                waited = None;
                if task.keeps_one_preference
                    && task
                        .source
                        .cache
                        .subgroup_id_for_subgroups_only_session(
                            moqt::object::Location {
                                group_id,
                                object_id,
                            },
                            ForwardingPreference::Subgroup { subgroup_id },
                        )
                        .is_none()
                {
                    let unencodable = &task.unencodable;
                    tracing::warn!(
                        session_id = %unencodable.session_id, request_id = unencodable.request_id,
                        track_namespace = %unencodable.track_key.track_namespace,
                        track_name = %unencodable.track_key.track_name, group_id, subgroup_id,
                        "subgroup skipped: its Subgroup ID is reserved for converted datagrams"
                    );
                    sent.end_reason = "reserved_subgroup_id";
                    return sent;
                }
                let start = moqt::object::SubgroupStart {
                    group_id,
                    subgroup_id,
                    publisher_priority,
                    ends_group: false,
                    first_object,
                };
                match Self::open_stream(&task, start, deadline).await {
                    Ok(Some((sender, priority))) => {
                        let preemptible = deadline.map(|_| {
                            let live = task.source.live_priority(publisher_priority, subgroup_id);
                            let listed = live.clone();
                            let stream = task
                                .preemptible_streams
                                .register(move || listed.current().transport_priority());
                            Preemptible { stream, live }
                        });
                        open = Some(OpenStream {
                            sender,
                            priority,
                            preemptible,
                            last_deadline: None,
                            gaps: Vec::new(),
                            first_object_id: None,
                            claimed_first: first_object.then_some(object_id),
                        });
                    }
                    // `source.next` reads the same control, and holds or ends the subgroup.
                    Ok(None) => {}
                    Err(end_reason) => {
                        sent.end_reason = end_reason;
                        return sent;
                    }
                }
                continue;
            }
            let Some(stream) = open.as_mut() else {
                unreachable!("the stream was opened above");
            };
            // The object was read again after the header was written and can be
            // another one: the header cannot be taken back, and its bit must not
            // name a later object (draft-18 §11.4.2).
            if stream.first_object_id.is_none()
                && stream.claimed_first.is_some_and(|first| first != object_id)
            {
                Self::abandon_stream(&task, &mut open, DataStreamResetCode::InternalError).await;
                continue;
            }
            let follows = match &next {
                NextObject::Object(object) => object.follows,
                NextObject::Partial(partial) => partial.follows,
                NextObject::Evicted { .. } | NextObject::Finished | NextObject::Aborted => {
                    unreachable!("only objects reach this point")
                }
            };
            // draft-14 §10.4.3, draft-18 §11.4.3: an object goes on a new
            // stream unless it is known to be the next one: an upstream stream
            // sent it right after what this one has, or no Object ID between
            // them is still unknown.
            if stream.first_object_id.is_some()
                && let Some(unsent) = sent.unsent.object_id().filter(|&unsent| unsent < object_id)
                && follows.is_none_or(|follows| follows >= unsent)
                && !task
                    .source
                    .cache
                    .positions_decided(group_id, unsent, object_id)
            {
                drop(next);
                waited = None;
                Self::abandon_stream(&task, &mut open, DataStreamResetCode::InternalError).await;
                continue;
            }
            let len = match &next {
                NextObject::Object(object) => object.loaded_memory_len(),
                NextObject::Partial(partial) => object_memory_len(&partial.object, 0),
                NextObject::Evicted { .. } | NextObject::Finished | NextObject::Aborted => {
                    unreachable!("only objects reach this point")
                }
            };
            let permit = waited
                .take()
                .filter(|permit| permit.len == len)
                .or_else(|| task.sending_bytes.try_hold(len));
            // Held until the write ends.
            let Some(permit) = permit else {
                drop(next);
                let room = task.sending_bytes.hold(len);
                let room = within(deadline, room);
                waited = unless_preempted(stream.preemptible.as_mut(), room).await;
                if waited.is_none() {
                    sent.end_reason = Self::timed_out(open, &task).await;
                    return sent;
                }
                continue;
            };
            if let Some(unsent) = sent.unsent.object_id().filter(|&unsent| unsent < object_id) {
                stream.gaps.push(unsent..object_id);
            }
            stream.first_object_id.get_or_insert(object_id);
            let (payload_len, received_at, written) = match next {
                NextObject::Object(object) => {
                    let written = match load(&object).await {
                        Ok(loaded) => {
                            tracing::debug!(object_id, "egress sending subgroup object");
                            let write = async {
                                stream
                                    .sender
                                    .send_object(SubgroupPart::Object(loaded))
                                    .await
                                    .map_err(ObjectSendFailure::SendFailed)
                            };
                            let write = within(deadline, write);
                            unless_preempted(stream.preemptible.as_mut(), write).await
                        }
                        Err(lost) => Some(Err(lost)),
                    };
                    (object.payload_len(), object.received_at, written)
                }
                NextObject::Partial(partial) => {
                    tracing::debug!(object_id, "egress forwarding an arriving subgroup object");
                    let (payload_len, received_at) = (partial.payload_len, partial.received_at);
                    let write = forward_partial(
                        stream.sender.as_mut(),
                        partial,
                        permit,
                        &task.source.cache,
                        &task.sending_bytes,
                    );
                    let write = within(deadline, write);
                    let written = unless_preempted(stream.preemptible.as_mut(), write).await;
                    (payload_len, received_at, written)
                }
                NextObject::Evicted { .. } | NextObject::Finished | NextObject::Aborted => {
                    unreachable!("only objects reach this point")
                }
            };
            match written {
                Some(Ok(())) => {
                    task.delivery_stats
                        .record_object_sent(payload_len, received_at);
                    sent.object_count += 1;
                    if given_until == ObjectCursor::At(object_id) {
                        given_until = ObjectCursor::after(object_id);
                    }
                }
                Some(Err(ObjectSendFailure::SendFailed(error))) => {
                    if let Some(end_reason) =
                        Self::object_send_failed(&task, &mut open, &error, object_id).await
                    {
                        sent.end_reason = end_reason;
                        return sent;
                    }
                    sent.unsent = ObjectCursor::after(object_id);
                    continue;
                }
                Some(Err(ObjectSendFailure::Lost)) => {
                    Self::abandon_stream(&task, &mut open, DataStreamResetCode::InternalError)
                        .await;
                    sent.end_reason = "object_lost";
                    sent.unsent = ObjectCursor::after(object_id);
                    continue;
                }
                // draft-14 §10.4.3: the upstream stream ended inside the
                // payload, so the downstream stream is reset. Another upstream
                // stream may still bring the object, which then goes on a new
                // stream (draft-18 §11.4.3).
                Some(Err(ObjectSendFailure::UpstreamAborted)) => {
                    Self::abandon_stream(&task, &mut open, DataStreamResetCode::InternalError)
                        .await;
                    sent.end_reason = "upstream_aborted";
                    continue;
                }
                None => {
                    sent.end_reason = Self::timed_out(open, &task).await;
                    return sent;
                }
            }
            stream.last_deadline = deadline;
            sent.unsent = ObjectCursor::after(object_id);
        }
    }

    /// draft-14 §10.4.3, draft-18 §11.4.3: an object after one that was lost or
    /// left out is not the next object of the stream, so it goes on a new one.
    async fn abandon_stream(
        task: &StreamSendTask,
        open: &mut Option<OpenStream>,
        code: DataStreamResetCode,
    ) {
        let sender = open.take().map(|open| open.sender);
        Self::reset(sender, &task.delivery_stats, code).await;
    }

    /// `None` when the subscriber's draft cannot carry only that object: an
    /// extension header resets the stream, so a later object of the subgroup
    /// goes on a new stream as it is no longer the next one of the reset stream
    /// (draft-14 §10.4.3); a `DoesNotExist` status skips the object on the same
    /// stream, as draft-18 allows the Object ID gap.
    async fn object_send_failed(
        task: &StreamSendTask,
        open: &mut Option<OpenStream>,
        error: &anyhow::Error,
        object_id: u64,
    ) -> Option<&'static str> {
        let Some(field) = UnencodableObject::in_chain(error) else {
            return Some(send_failure_reason(
                error,
                Some(object_id),
                "send_object_failed",
            ));
        };
        let group_id = task.source.key.group_id();
        let refusal = task.unencodable.refuse(field, group_id, Some(object_id));
        if refusal != Refusal::Nothing {
            Self::abandon_stream(task, open, DataStreamResetCode::InternalError).await;
        }
        match refusal {
            Refusal::Object | Refusal::Nothing => None,
            Refusal::Stream => Some("unencodable_object"),
        }
    }

    async fn drained(stream: &mut OpenStream, task: &StreamSendTask) -> bool {
        let mut live = task.source.live_priority(
            stream.priority.publisher_priority,
            stream.priority.subgroup_id,
        );
        // A change the stream has not taken yet fires at once.
        live.followed = stream.priority;
        loop {
            {
                tokio::select! {
                    biased;
                    () = stream.sender.acknowledged() => return true,
                    () = async {
                        match stream.last_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    } => return false,
                    () = preempted(stream.preemptible.as_mut()) => return false,
                    () = live.changed() => {}
                }
            }
            Self::reprioritize(task, &mut stream.sender, &mut stream.priority).await;
        }
    }

    async fn reprioritize(
        task: &StreamSendTask,
        sender: &mut Box<dyn DataSender>,
        priority: &mut moqt::object::StreamPriority,
    ) {
        *priority = task
            .source
            .stream_priority(priority.publisher_priority, priority.subgroup_id);
        tracing::debug!(
            group_position = priority.group_position,
            transport_priority = priority.transport_priority(),
            "stream priority changed; reprioritizing egress stream"
        );
        if let Err(error) = sender.set_priority(*priority).await {
            tracing::debug!(?error, "failed to reprioritize egress stream");
        }
    }

    /// Resets the stream of a subgroup whose object passed its delivery
    /// deadline (draft-14 §9.2.1.2) and returns the subgroup's end reason.
    async fn timed_out(open: Option<OpenStream>, task: &StreamSendTask) -> &'static str {
        Self::reset(
            open.map(|open| open.sender),
            &task.delivery_stats,
            DataStreamResetCode::DeliveryTimeout,
        )
        .await;
        "delivery_timeout"
    }

    /// `Ok(None)` when no stream was opened: while the open waited, the
    /// subscription was paused or the group fell outside it.
    async fn open_stream(
        task: &StreamSendTask,
        start: moqt::object::SubgroupStart,
        deadline: Option<Instant>,
    ) -> Result<Option<(Box<dyn DataSender>, moqt::object::StreamPriority)>, &'static str> {
        let moqt::object::SubgroupStart {
            group_id,
            subgroup_id,
            publisher_priority,
            ..
        } = start;
        let priority = task.source.stream_priority(publisher_priority, subgroup_id);
        tracing::debug!(
            group_position = priority.group_position,
            transport_priority = priority.transport_priority(),
            "opening egress uni stream"
        );
        let credit_deadline = Instant::now() + STREAM_CREDIT_TIMEOUT;
        let delivery_deadline = deadline.filter(|&deadline| deadline < credit_deadline);
        let open = task.factory.next(priority);
        let mut ranks_changed = task.preemptible_streams.ranks_changed();
        let mut live = task.source.live_priority(publisher_priority, subgroup_id);
        let preempting = async {
            loop {
                // An open also waits behind the opens ahead of it while there is credit.
                task.factory.out_of_credit().await;
                if task
                    .preemptible_streams
                    .preempt_below(live.current().transport_priority())
                {
                    break;
                }
                tokio::select! {
                    () = live.changed() => {}
                    _ = ranks_changed.changed() => {}
                }
            }
            tracing::debug!("preempting a lower-priority stream for its stream credit");
            std::future::pending().await
        };
        let mut delivery_control_receiver = task.source.delivery_control_receiver.clone();
        let resumes = task.source.resumes;
        let interrupted = async {
            let waited = delivery_control_receiver
                .wait_for(|control| interruption(control, group_id, resumes, None).is_some());
            if waited.await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let pending_open = task.delivery_stats.begin_open();
        let opened = within(Some(delivery_deadline.unwrap_or(credit_deadline)), async {
            tokio::select! {
                biased;
                // First, so that a pause wins over stream credit that came with
                // it, and before `preempting`, so that a paused subscription
                // resets no stream.
                () = interrupted => None,
                opened = open => Some(opened),
                opened = preempting => Some(opened),
            }
        })
        .await;
        // An interrupted open sent no header, so the Stream Count stays known.
        if opened.is_some() {
            pending_open.completed();
        }
        let mut sender = match opened {
            Some(Some(Ok(sender))) => sender,
            Some(None) => return Ok(None),
            Some(Some(Err(e))) => {
                tracing::error!(error = ?e, "failed to open stream sender");
                return Err("open_failed");
            }
            None if delivery_deadline.is_some() => {
                tracing::debug!("the first object passed its delivery timeout unopened");
                return Err("delivery_timeout");
            }
            None if deadline.is_none() => {
                let unencodable = &task.unencodable;
                tracing::warn!(
                    session_id = %unencodable.session_id, request_id = unencodable.request_id,
                    track_namespace = %unencodable.track_key.track_namespace,
                    track_name = %unencodable.track_key.track_name, group_id,
                    "subscription too far behind: no stream credit for a group"
                );
                let _ = unencodable
                    .subscription_end_sender
                    .try_send(PublishDoneReason::too_far_behind());
                return Err("too_far_behind");
            }
            None => {
                tracing::debug!("no stream credit from the subscriber; giving up on the group");
                return Err("no_stream_credit");
            }
        };
        task.delivery_stats.record_stream_opened();

        tracing::debug!("egress sending subgroup header");
        if let Err(error) = sender.send_object(SubgroupPart::Header(start)).await {
            let Some(field) = UnencodableObject::in_chain(&error) else {
                return Err(send_failure_reason(&error, None, "send_header_failed"));
            };
            task.unencodable
                .refuse_and_reset(field, group_id, None, Some(sender), &task.delivery_stats)
                .await;
            return Err("unencodable_object");
        }
        Ok(Some((sender, priority)))
    }

    async fn reset(
        sender: Option<Box<dyn DataSender>>,
        delivery_stats: &DeliveryStats,
        code: DataStreamResetCode,
    ) {
        let Some(mut sender) = sender else {
            return;
        };
        delivery_stats.record_stream_reset();
        if let Err(error) = sender.reset(code).await {
            tracing::warn!(?error, "failed to reset egress stream sender");
        }
    }

    async fn send_datagrams_on_streams(task: StreamSendTask) {
        let StreamSendTask {
            source,
            object_id,
            factory,
            sending_bytes,
            delivery_stats,
            unencodable,
            ..
        } = task;
        let group_id = source.key.group_id();
        let mut datagrams = ArrivingDatagrams::new(source, object_id);
        while let Some(object) = datagrams.next().await {
            let object_id = object.object.location.object_id;
            let Some(subgroup_id) = datagrams
                .source
                .cache
                .subgroup_id_for_subgroups_only_session(
                    object.object.location,
                    ForwardingPreference::Datagram,
                )
            else {
                if converted_datagram_subgroup(object_id).is_none() {
                    tracing::debug!(
                        object_id,
                        "dropping a datagram past the converted subgroups"
                    );
                } else {
                    tracing::warn!(
                        session_id = %unencodable.session_id, request_id = unencodable.request_id,
                        track_namespace = %unencodable.track_key.track_namespace,
                        track_name = %unencodable.track_key.track_name, group_id, object_id,
                        "datagram skipped: no Subgroup ID is free to send it on"
                    );
                }
                continue;
            };
            let at = object.object.location;
            let (payload_len, received_at) = (object.payload_len(), object.received_at);
            let start = moqt::object::SubgroupStart {
                group_id,
                subgroup_id,
                publisher_priority: object.object.publisher_priority,
                ends_group: object.object.ends_group,
                first_object: object_id == 0,
            };
            let priority = datagrams
                .source
                .stream_priority(start.publisher_priority, subgroup_id);
            // Neither the open nor the wait for room keeps the object.
            drop(object);
            let pending_open = delivery_stats.begin_open();
            let opened = factory.next(priority).await;
            pending_open.completed();
            let mut sender = match opened {
                Ok(sender) => sender,
                Err(error) => {
                    tracing::error!(?error, "failed to open stream sender");
                    return;
                }
            };
            delivery_stats.record_stream_opened();
            tracing::debug!(
                group_id,
                object_id,
                "egress sending datagram object on a stream"
            );
            let cache = &datagrams.source.cache;
            // `false` when the object can no longer be read.
            let sent = async {
                sender.send_object(SubgroupPart::Header(start)).await?;
                let held = match cache.planned_object(at) {
                    Some(object) => sending_bytes.hold_object(cache, object).await,
                    None => None,
                };
                let Some((_permit, object)) = held else {
                    tracing::debug!(object_id, "datagram object left the cache; not sent");
                    return anyhow::Ok(false);
                };
                let mut loaded = match object.load().await {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        tracing::debug!(object_id, ?error, "skipping unloadable object");
                        return Ok(false);
                    }
                };
                loaded.forwarding = ForwardingPreference::Subgroup { subgroup_id };
                loaded.ends_group = false;
                sender.send_object(SubgroupPart::Object(loaded)).await?;
                sender.close().await?;
                Ok(true)
            }
            .await;
            match sent {
                Ok(true) => {}
                Ok(false) => {
                    Self::reset(
                        Some(sender),
                        &delivery_stats,
                        DataStreamResetCode::InternalError,
                    )
                    .await;
                    continue;
                }
                Err(error) => {
                    let Some(field) = UnencodableObject::in_chain(&error) else {
                        tracing::error!(
                            ?error,
                            object_id,
                            "failed to send datagram object on a stream"
                        );
                        return;
                    };
                    let refusal = unencodable
                        .refuse_and_reset(
                            field,
                            group_id,
                            Some(object_id),
                            Some(sender),
                            &delivery_stats,
                        )
                        .await;
                    if refusal == Refusal::Stream {
                        return;
                    }
                    continue;
                }
            }
            delivery_stats.record_object_sent(payload_len, received_at);
        }
    }

    async fn send_datagram_task(task: DatagramSendTask) {
        let DatagramSendTask {
            mut source,
            object_id,
            mut egress,
        } = task;
        let mut cursor = object_id;
        loop {
            let object = match source.next(cursor, None).await {
                SubgroupNext::Cache(NextObject::Object(object)) => object,
                SubgroupNext::Cache(NextObject::Evicted { resume_from }) => {
                    cursor = resume_from;
                    continue;
                }
                SubgroupNext::BelowStart(object_id) => {
                    cursor = ObjectCursor::after(object_id);
                    continue;
                }
                SubgroupNext::PastEnd => {
                    if source.back_within_end_group().await {
                        continue;
                    }
                    return;
                }
                SubgroupNext::Held => match source.held(cursor).await {
                    Some(object_id) => {
                        cursor = object_id;
                        continue;
                    }
                    None => return,
                },
                // `Restarted` cannot happen: only draft-14 sends a subgroup as
                // datagrams, and its update that moves a start back closes the
                // session.
                _ => return,
            };
            let object_id = object.object.location.object_id;
            cursor = ObjectCursor::after(object_id);
            if !egress.send(object).await {
                return;
            }
        }
    }

    async fn send_arriving_datagrams(task: DatagramSendTask) {
        let DatagramSendTask {
            source,
            object_id,
            mut egress,
        } = task;
        let mut datagrams = ArrivingDatagrams::new(source, object_id);
        while let Some(object) = datagrams.next().await {
            if !egress.send(object).await {
                return;
            }
        }
    }
}

struct DatagramSendTask {
    source: SubgroupSource,
    object_id: ObjectCursor,
    egress: DatagramEgress,
}

struct DatagramEgress {
    track_alias: u64,
    sender: Box<dyn DatagramSender>,
    delivery_stats: Arc<DeliveryStats>,
    unencodable: Unencodable,
}

impl DatagramEgress {
    /// Returns whether the task may send its next object.
    async fn send(&mut self, object: Arc<CachedObject>) -> bool {
        let object_id = object.object.location.object_id;
        let group_id = object.object.location.group_id;
        let mut loaded = match object.load().await {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::debug!(object_id, ?error, "skipping unloadable object");
                return true;
            }
        };
        loaded.forwarding = ForwardingPreference::Datagram;
        tracing::debug!(
            track_alias = self.track_alias,
            group_id,
            object_id,
            "egress sending datagram object"
        );
        match self.sender.send(loaded).await {
            Ok(DatagramDelivery::TooLarge) => {
                self.delivery_stats.record_datagram_dropped();
                true
            }
            Ok(_) => {
                self.delivery_stats
                    .record_object_sent(object.payload_len(), object.received_at);
                true
            }
            Err(error) => {
                let Some(field) = UnencodableObject::in_chain(&error) else {
                    send_failure_reason(&error, Some(object_id), "send_datagram_failed");
                    return false;
                };
                self.unencodable.refuse(field, group_id, Some(object_id)) != Refusal::Stream
            }
        }
    }
}

struct SentSubgroup {
    object_count: u64,
    end_reason: &'static str,
    unsent: ObjectCursor,
}

pub(super) fn subscriber_left_reason(error: &anyhow::Error) -> Option<&'static str> {
    match TransportSendError::in_chain(error)? {
        TransportSendError::Stopped { .. } => Some("peer_stopped"),
        error if error.is_connection_lost() => Some("connection_lost"),
        _ => None,
    }
}

fn send_failure_reason(
    error: &anyhow::Error,
    object_id: Option<u64>,
    fault_reason: &'static str,
) -> &'static str {
    match subscriber_left_reason(error) {
        Some(reason) => {
            tracing::debug!(?object_id, %error, "subscriber left during egress");
            reason
        }
        None => {
            tracing::error!(
                ?object_id,
                %error,
                error_reason = fault_reason,
                "failed to send on an egress stream"
            );
            fault_reason
        }
    }
}

enum ObjectSendFailure {
    UpstreamAborted,
    /// The object left the cache, or its payload cannot be read from disk.
    Lost,
    SendFailed(anyhow::Error),
}

async fn unless_preempted<T>(
    preemptible: Option<&mut Preemptible>,
    work: impl Future<Output = Option<T>>,
) -> Option<T> {
    tokio::select! {
        biased;
        output = work => output,
        () = preempted(preemptible) => None,
    }
}

async fn preempted(preemptible: Option<&mut Preemptible>) {
    let Some(Preemptible { stream, live }) = preemptible else {
        std::future::pending().await
    };
    loop {
        tokio::select! {
            biased;
            () = stream.preempted() => {
                tracing::debug!("a higher-priority open preempted the egress stream");
                return;
            }
            () = live.changed() => {
                stream.set_priority(live.followed.transport_priority());
            }
        }
    }
}

/// The output of `work`, or `None` when `deadline` passes first. A deadline already
/// passed gives `None` without polling `work`, so an expired object is never
/// handed to the transport (draft-18 §8 OBJECT_DELIVERY_TIMEOUT).
async fn within<T>(deadline: Option<Instant>, work: impl Future<Output = T>) -> Option<T> {
    match deadline {
        None => Some(work.await),
        Some(deadline) if deadline <= Instant::now() => None,
        Some(deadline) => tokio::time::timeout_at(deadline, work).await.ok(),
    }
}

async fn load(object: &CachedObject) -> Result<Object, ObjectSendFailure> {
    object.load().await.map_err(|error| {
        tracing::debug!(
            object_id = object.object.location.object_id,
            ?error,
            "unloadable object lost; resetting egress stream"
        );
        ObjectSendFailure::Lost
    })
}

/// Forwards an object while it arrives. The publisher decides when the next
/// piece comes, so the subscriber's bytes are held only during a write, never
/// while waiting for a piece: `permit` is for the headers alone. The rest of an
/// object that completes meanwhile is sent from the cache.
async fn forward_partial(
    sender: &mut dyn DataSender,
    partial: Arc<PartialObject>,
    permit: SendingPermit,
    cache: &TrackCache,
    sending_bytes: &SendingBytes,
) -> Result<(), ObjectSendFailure> {
    let (at, payload_len) = (partial.object.location, partial.payload_len);
    let mut progress_receiver = partial.subscribe();
    let start = SubgroupPart::ObjectStart {
        object: partial.object.clone(),
        payload_len,
    };
    drop(partial);
    sender
        .send_object(start)
        .await
        .map_err(ObjectSendFailure::SendFailed)?;
    drop(permit);
    let (mut sent_pieces, mut sent_bytes) = (0, 0);
    loop {
        let piece_memory = {
            let progress = progress_receiver
                .wait_for(|progress| progress.pieces.len() > sent_pieces || progress.end.is_some())
                .await
                .map_err(|_| ObjectSendFailure::UpstreamAborted)?;
            match progress.end {
                Some(PartialEnd::Aborted) => return Err(ObjectSendFailure::UpstreamAborted),
                Some(PartialEnd::Complete) => break,
                None => progress.pieces[sent_pieces].len().max(PIECE_BUFFER),
            }
        };
        let _permit = sending_bytes.hold(piece_memory).await;
        // `None` when the object ended during the wait.
        let piece = progress_receiver.borrow().pieces.get(sent_pieces).cloned();
        let Some(data) = piece else {
            continue;
        };
        sent_pieces += 1;
        sent_bytes += data.len();
        let last = sent_bytes == payload_len;
        sender
            .send_object(SubgroupPart::Payload { data, last })
            .await
            .map_err(ObjectSendFailure::SendFailed)?;
    }
    if sent_bytes == payload_len {
        return Ok(());
    }
    // Another object can be there after an eviction.
    let arrived = || {
        cache
            .begun_object(at)
            .filter(|object| object.payload_len() == payload_len)
            .ok_or(ObjectSendFailure::Lost)
    };
    let object_memory = arrived()?.loaded_memory_len();
    let _permit = sending_bytes.hold(object_memory).await;
    let payload = load(&*arrived()?).await?.payload;
    // A transport that copies what it writes then copies one piece at a time.
    while sent_bytes < payload_len {
        let end = payload_len.min(sent_bytes + PIECE_BUFFER);
        // Once its write returns, only the transport counts a piece, by what is
        // unacknowledged from it on. A shared piece near the end would keep the
        // whole payload for a small part of its length.
        let data = if payload_len > PIECE_BUFFER && 4 * (payload_len - sent_bytes) < payload_len {
            Bytes::copy_from_slice(&payload[sent_bytes..end])
        } else {
            payload.slice(sent_bytes..end)
        };
        let last = end == payload_len;
        sender
            .send_object(SubgroupPart::Payload { data, last })
            .await
            .map_err(ObjectSendFailure::SendFailed)?;
        sent_bytes = end;
    }
    Ok(())
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use anyhow::Context;
    use bytes::Bytes;
    use futures::FutureExt;
    use moqt::{
        TransportSendError,
        object::{ExtensionHeaders, GroupOrder, KeyValuePair, ObjectStatus, VariantType},
        subscribe::FilterType,
    };
    use tokio::sync::{Semaphore, mpsc, watch};

    use super::{
        DeliverySignals, Downstream, GroupPositions, GroupSendTask, GroupSender,
        MAX_CONCURRENT_SEND_TASKS, NextObject, PIECE_BUFFER, PreemptibleStreams, RELAY_QUIET_TIME,
        STREAM_CREDIT_TIMEOUT, SendingBytes, SessionPeer, SharedStreamSenderFactory,
        SinglePreference, StreamSendTask, send_failure_reason,
    };
    use crate::modules::session::session_repository::SessionEgress;
    use crate::modules::test_support::ns;
    use crate::modules::{
        data_plane::cache::{
            cached_object::{CacheStamp, CachedObject, OBJECT_OVERHEAD_BYTES},
            disk_cache::DiskCacheTask,
            store::TrackCacheStore,
            subgroup_key::SubgroupKey,
            track_cache::TrackCache,
        },
        domain::{
            delivery_control::{DeliveryControl, Resumes, ResumingDelivery},
            object_cursor::ObjectCursor,
            publish_done_reason::PublishDoneReason,
            session_id::SessionId,
            track_key::TrackKey,
        },
        test_support::{
            directory_fixtures::delivery_control,
            mock_session::wait_until,
            relay_harness::{
                DRAFT14_VARINT_LIMIT, MockPublisher, MockPublisherObservers, Sent, SubscriberDraft,
                fixtures::{
                    cached_object::{
                        MIB, MIB_OBJECT_MEMORY, arriving_object, counted_payload, datagram_object,
                        insert_aborted_group, insert_closed_group, next_subgroup_object,
                        open_group, status_object, stream_key, stream_object,
                        stream_object_with_payload, subgroup_key,
                    },
                    disk_cache::{TempDir, wait_until_stored},
                    location,
                    subscription::make_subscription,
                },
            },
            settle, within,
        },
    };

    fn expiring_after(object: CachedObject, duration: Duration) -> CachedObject {
        CacheStamp {
            max_cache_duration: Some(duration),
            ..CacheStamp::default()
        }
        .apply(object)
    }

    async fn next_events(sent: &mut mpsc::UnboundedReceiver<Sent>, count: usize) -> Vec<String> {
        let mut events = Vec::new();
        while events.len() < count {
            events.push(match within(sent.recv()).await {
                Some(Sent::Object(moqt::object::SubgroupPart::Header(start))) => {
                    format!("header {}", start.group_id)
                }
                Some(Sent::Object(moqt::object::SubgroupPart::Object(object))) => {
                    format!("{}/{}", object.location.group_id, object.location.object_id)
                }
                Some(Sent::Closed) => "fin".to_string(),
                Some(Sent::Reset(code)) => format!("reset {code:?}"),
                other => panic!("unexpected downstream event: {other:?}"),
            });
        }
        events
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscriber_that_stops_reading_keeps_no_more_evicted_objects_than_its_budget() {
        // Arrange: 100 groups of one 1 MiB object each
        let cache = Arc::new(TrackCache::new());
        let alive = Arc::new(AtomicUsize::new(0));
        for group_id in 0..100 {
            let open = cache.open_subgroup(stream_key(group_id));
            let object = stream_object_with_payload(group_id, 0, counted_payload(&alive));
            open.insert(object).unwrap();
            open.finish();
        }
        let (publisher, _observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher.stalling_writes());
        for group_id in 0..100 {
            task_sender.send(send_task(group_id)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Act: the cache evicts everything
        cache.evict(Duration::ZERO);
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Assert: a client session holds at most 64 MiB
        let alive = alive.load(Ordering::Relaxed);
        assert!((1..=64).contains(&alive), "{alive} MiB alive");
    }

    /// Runs a sender whose session may hold `objects` objects of 1 MiB while it
    /// writes them.
    fn run_group_sender_holding(
        cache: &Arc<TrackCache>,
        publisher: MockPublisher,
        objects: u32,
    ) -> mpsc::Sender<GroupSendTask> {
        let sending_bytes = Arc::new(SendingBytes::with_limit(objects * MIB_OBJECT_MEMORY));
        run_group_sender_within(cache, publisher, sending_bytes, delivery_control(true))
    }

    fn run_group_sender_within(
        cache: &Arc<TrackCache>,
        publisher: MockPublisher,
        sending_bytes: Arc<SendingBytes>,
        control: DeliveryControl,
    ) -> mpsc::Sender<GroupSendTask> {
        let (task_sender, task_receiver) = mpsc::channel(1);
        let (control_sender, control_receiver) = watch::channel(control);
        let mut group_sender = group_sender(
            cache,
            publisher,
            task_receiver,
            control_receiver,
            mpsc::channel(1).0,
            Arc::default(),
        );
        group_sender.downstream.egress.sending_bytes = sending_bytes;
        tokio::spawn(async move {
            let _control_sender = control_sender;
            group_sender.run().await;
        });
        task_sender
    }

    fn insert_counted_group(
        cache: &TrackCache,
        group_id: u64,
        objects: u64,
        alive: &Arc<AtomicUsize>,
    ) {
        let open = cache.open_subgroup(stream_key(group_id));
        for object_id in 0..objects {
            let object = stream_object_with_payload(group_id, object_id, counted_payload(alive));
            open.insert(object).unwrap();
        }
        open.finish();
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscriber_reading_again_gets_every_cached_object_in_order() {
        // Arrange: 4 groups of 3 objects that eviction removes, then 4 that stay
        let cache = Arc::new(TrackCache::new());
        let alive = Arc::new(AtomicUsize::new(0));
        for group_id in 0..4 {
            insert_counted_group(&cache, group_id, 3, &alive);
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        for group_id in 4..8 {
            insert_counted_group(&cache, group_id, 3, &alive);
        }
        let credit = Arc::new(Semaphore::new(0));
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender =
            run_group_sender_holding(&cache, publisher.writing_on_credit(credit.clone()), 2);
        for group_id in 0..8 {
            task_sender.send(send_task(group_id)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.evict(Duration::from_secs(5));
        let alive_while_stalled = alive.load(Ordering::Relaxed);

        // Act
        credit.add_permits(100);
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Assert: the 12 cached objects and at most the 2 held ones arrive
        assert!(alive_while_stalled <= 12 + 2, "{alive_while_stalled} MiB");
        let mut arrived = BTreeMap::<u64, Vec<u64>>::new();
        while let Ok(sent) = observers.sent.try_recv() {
            if let Sent::Object(moqt::object::SubgroupPart::Object(object)) = sent {
                let at = object.location;
                arrived.entry(at.group_id).or_default().push(at.object_id);
            }
        }
        for group_id in 4..8 {
            assert_eq!(arrived.remove(&group_id), Some(vec![0, 1, 2]));
        }
        assert!(
            arrived.len() <= 2 && arrived.values().all(|objects| *objects == [0]),
            "{arrived:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_extension_headers_of_an_object_count_against_the_budget() {
        // Arrange: 8 objects with 1 MiB of decoded headers and no payload
        let cache = Arc::new(TrackCache::new());
        let pair = KeyValuePair {
            key: 2,
            value: VariantType::Even(0),
        };
        let pairs = MIB.div_ceil(size_of::<KeyValuePair>());
        let mut objects = Vec::new();
        for group_id in 0..8 {
            let mut object = stream_object(group_id, 0);
            object.object.payload = Bytes::new();
            object.object.extension_headers = ExtensionHeaders::new(vec![pair.clone(); pairs]);
            let open = cache.open_subgroup(stream_key(group_id));
            open.insert(object).unwrap();
            open.finish();
            let cached = cache.planned_object(location(group_id, 0)).unwrap();
            objects.push(Arc::downgrade(&cached));
        }
        let (publisher, _observers) = MockPublisher::channel();
        let task_sender = run_group_sender_holding(&cache, publisher.stalling_writes(), 3);
        for group_id in 0..8 {
            task_sender.send(send_task(group_id)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Act
        cache.evict(Duration::ZERO);

        // Assert
        let alive = objects.iter().filter(|object| object.strong_count() > 0);
        assert_eq!(alive.count(), 2);
    }

    #[tokio::test]
    async fn an_object_longer_than_the_whole_budget_is_sent() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        for object_id in 0..2 {
            let payload = Bytes::from(vec![0; 3 * MIB]);
            let object = stream_object_with_payload(0, object_id, payload);
            open.insert(object).unwrap();
        }
        open.finish();
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender_holding(&cache, publisher, 1);

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        let steps = next_events(&mut observers.sent, 4).await;

        // Assert
        assert_eq!(steps, ["header 0", "0/0", "0/1", "fin"]);
    }

    #[tokio::test]
    async fn an_arriving_object_with_room_is_forwarded_before_it_is_complete() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let writer = open.begin_object(arriving_object(0, 0), 2 * MIB);
        writer.append(Bytes::from(vec![0; MIB]));
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender_holding(&cache, publisher, 2);

        // Act
        task_sender.send(send_task(0)).await.unwrap();

        // Assert
        for _ in 0..3 {
            let sent = within(observers.sent.recv()).await;
            assert!(matches!(sent, Some(Sent::Object(_))), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn an_object_arriving_slowly_leaves_the_budget_to_other_subgroups() {
        // Arrange: {0,0} would fill the budget; its first byte is sent
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let writer = open.begin_object(arriving_object(0, 0), MIB);
        writer.append(Bytes::from_static(b"k"));
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender_holding(&cache, publisher, 1);
        task_sender.send(send_task(0)).await.unwrap();
        for _ in 0..3 {
            within(observers.sent.recv()).await;
        }

        // Act
        insert_counted_group(&cache, 1, 1, &Arc::default());
        task_sender.send(send_task(1)).await.unwrap();

        // Assert
        let steps = next_events(&mut observers.sent, 3).await;
        assert_eq!(steps, ["header 1", "1/0", "fin"]);
    }

    /// {0,0} completes in the cache, and its cache duration passes, while the
    /// write of its first piece waits for `credit`.
    async fn complete_behind_a_blocked_piece(
        cache: &Arc<TrackCache>,
        (first, rest): (Bytes, Bytes),
    ) -> (
        MockPublisherObservers,
        Arc<Semaphore>,
        mpsc::Sender<GroupSendTask>,
    ) {
        tokio::time::pause();
        let open = cache.open_subgroup(stream_key(0));
        let payload_len = first.len() + rest.len();
        let writer = open.begin_object(arriving_object(0, 0), payload_len);
        writer.append(first);
        let credit = Arc::new(Semaphore::new(1));
        let (publisher, observers) = MockPublisher::channel();
        let task_sender =
            run_group_sender_holding(cache, publisher.writing_on_credit(credit.clone()), 1);
        task_sender.send(send_task(0)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        writer.append(rest);
        let object = CachedObject::from_object(writer.assemble());
        open.insert(expiring_after(object, Duration::ZERO)).unwrap();
        writer.finish();
        open.insert(stream_object(0, 1)).unwrap();
        open.finish();
        tokio::time::sleep(Duration::from_secs(1)).await;
        (observers, credit, task_sender)
    }

    async fn next_payload(sent: &mut mpsc::UnboundedReceiver<Sent>) -> (Bytes, bool) {
        loop {
            match within(sent.recv()).await {
                Some(Sent::Object(moqt::object::SubgroupPart::Payload { data, last })) => {
                    return (data, last);
                }
                Some(Sent::Object(_)) => {}
                other => panic!("unexpected downstream event: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn the_rest_of_an_object_that_completed_behind_a_blocked_write_comes_from_the_cache() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let rest: Vec<u8> = (0..100_000).map(|at| (at % 251) as u8).collect();
        let pieces = (Bytes::from_static(b"key"), Bytes::from(rest.clone()));
        let (mut observers, credit, _task_sender) =
            complete_behind_a_blocked_piece(&cache, pieces).await;

        // Act
        credit.add_permits(10);

        // Assert
        for (data, last) in [
            (&b"key"[..], false),
            (&rest[..PIECE_BUFFER], false),
            (&rest[PIECE_BUFFER..], true),
        ] {
            let sent = next_payload(&mut observers.sent).await;
            assert!(sent == (Bytes::copy_from_slice(data), last), "{}", sent.1);
        }
        assert_eq!(next_events(&mut observers.sent, 2).await, ["0/1", "fin"]);
    }

    #[tokio::test]
    async fn the_last_quarter_of_a_completed_object_does_not_share_its_payload() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let rest = Bytes::from(vec![1; 16 * PIECE_BUFFER]);
        let pieces = (Bytes::from_static(b"key"), rest);
        let (mut observers, credit, _task_sender) =
            complete_behind_a_blocked_piece(&cache, pieces).await;
        let payload = cache.begun_object(location(0, 0)).unwrap();
        let payload = payload.object.payload.as_ptr_range();

        // Act
        credit.add_permits(20);

        // Assert: the first piece is the one that was blocked
        next_payload(&mut observers.sent).await;
        let mut shared = Vec::new();
        loop {
            let (data, last) = next_payload(&mut observers.sent).await;
            shared.push(payload.contains(&data.as_ptr()));
            if last {
                break;
            }
        }
        assert_eq!(shared, [[true; 12].as_slice(), &[false; 4]].concat());
    }

    #[tokio::test]
    async fn an_object_evicted_behind_a_blocked_write_resets_its_stream() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let pieces = (Bytes::from_static(b"key"), Bytes::from_static(b"frame"));
        let (mut observers, credit, _task_sender) =
            complete_behind_a_blocked_piece(&cache, pieces).await;
        cache.evict(Duration::ZERO);

        // Act
        credit.add_permits(10);

        // Assert
        assert_eq!(
            next_payload(&mut observers.sent).await,
            ("key".into(), false)
        );
        assert_eq!(
            next_events(&mut observers.sent, 1).await,
            ["reset InternalError"]
        );
    }

    #[tokio::test]
    async fn an_object_replaced_by_a_shorter_one_behind_a_blocked_write_resets_its_stream() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let pieces = (Bytes::from_static(b"key"), Bytes::from_static(b"frame"));
        let (mut observers, credit, _task_sender) =
            complete_behind_a_blocked_piece(&cache, pieces).await;
        cache.evict(Duration::ZERO);
        let shorter = stream_object_with_payload(0, 0, Bytes::from_static(b"k"));
        cache.insert(shorter).unwrap();

        // Act
        credit.add_permits(10);

        // Assert
        assert_eq!(
            next_payload(&mut observers.sent).await,
            ("key".into(), false)
        );
        assert_eq!(
            next_events(&mut observers.sent, 1).await,
            ["reset InternalError"]
        );
    }

    #[tokio::test]
    async fn a_piece_of_a_completed_object_counts_against_the_budget_while_its_write_blocks() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let alive = Arc::new(AtomicUsize::new(0));
        let pieces = (counted_payload(&alive), counted_payload(&alive));
        let (_observers, _credit, task_sender) =
            complete_behind_a_blocked_piece(&cache, pieces).await;
        for group_id in 1..4 {
            insert_counted_group(&cache, group_id, 1, &alive);
            task_sender.send(send_task(group_id)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Act
        cache.evict(Duration::ZERO);

        // Assert: only the piece in the blocked write
        assert_eq!(alive.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn the_rest_of_a_completed_object_counts_against_the_budget_while_its_write_blocks() {
        // Arrange: the first piece is written, the rest blocks
        let cache = Arc::new(TrackCache::new());
        let pieces = (Bytes::from_static(b"k"), Bytes::from(vec![0; MIB]));
        let (mut observers, credit, task_sender) =
            complete_behind_a_blocked_piece(&cache, pieces).await;
        credit.add_permits(1);
        next_payload(&mut observers.sent).await;
        let alive = Arc::new(AtomicUsize::new(0));
        for group_id in 1..4 {
            insert_counted_group(&cache, group_id, 1, &alive);
            task_sender.send(send_task(group_id)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Act
        cache.evict(Duration::ZERO);

        // Assert: no other object found room
        assert_eq!(alive.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_piece_counts_as_the_buffer_it_keeps_alive() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let writer = open.begin_object(arriving_object(0, 0), 2);
        writer.append(Bytes::from_static(b"k"));
        let sending_bytes = Arc::new(SendingBytes::with_limit(PIECE_BUFFER as u32));
        let (publisher, _observers) = MockPublisher::channel();
        let task_sender = run_group_sender_within(
            &cache,
            publisher.writing_on_credit(Arc::new(Semaphore::new(1))),
            sending_bytes.clone(),
            delivery_control(true),
        );

        // Act: the write of the piece blocks
        task_sender.send(send_task(0)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Assert
        assert!(sending_bytes.try_hold(1).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn an_object_evicted_while_it_waits_for_room_gives_the_room_back() {
        // Arrange: the subgroup of {0,0} stays open without another object
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        open.insert(stream_object(0, 0)).unwrap();
        let sending_bytes = Arc::new(SendingBytes::with_limit(100));
        let held = sending_bytes.hold(100).await;
        let (publisher, _observers) = MockPublisher::channel();
        let task_sender = run_group_sender_within(
            &cache,
            publisher,
            sending_bytes.clone(),
            delivery_control(true),
        );
        task_sender.send(send_task(0)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.evict(Duration::ZERO);

        // Act
        drop(held);
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Assert
        assert!(sending_bytes.try_hold(100).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn an_object_that_waits_for_room_until_its_delivery_timeout_resets_its_stream() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        open_group(&cache, 0, &[0]).finish();
        let sending_bytes = Arc::new(SendingBytes::with_limit(100));
        let _held = sending_bytes.hold(100).await;
        let (publisher, mut observers) = MockPublisher::channel();
        let control = delivery_control_with_timeout();
        let task_sender = run_group_sender_within(&cache, publisher, sending_bytes, control);

        // Act
        task_sender.send(send_task(0)).await.unwrap();

        // Assert
        let steps = next_events(&mut observers.sent, 2).await;
        assert_eq!(steps, ["header 0", "reset DeliveryTimeout"]);
    }

    #[tokio::test(start_paused = true)]
    async fn datagrams_sent_on_streams_to_a_stalled_subscriber_stay_within_the_budget() {
        // Arrange: a subscription kept on subgroups gets 1 MiB datagram objects
        let cache = Arc::new(TrackCache::new());
        let alive = Arc::new(AtomicUsize::new(0));
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        let mut tasks = Vec::new();
        for group_id in 1..6 {
            let key = SubgroupKey::Datagram { group_id };
            let open = cache.open_subgroup(key);
            let generation = subgroup_opened_receiver.try_recv().unwrap().generation;
            tasks.push(GroupSendTask {
                key,
                ..send_task_in_generation(group_id, generation)
            });
            let mut object = datagram_object(group_id, 0);
            object.object.payload = counted_payload(&alive);
            open.insert(object).unwrap();
            open.finish();
        }
        let (publisher, _observers) = MockPublisher::channel_mixing(false);
        let task_sender = run_group_sender_holding(&cache, publisher.stalling_writes(), 3);
        insert_closed_group(&cache, 0, &[0]);
        task_sender.send(send_task(0)).await.unwrap();
        for task in tasks {
            task_sender.send(task).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Act
        cache.evict(Duration::ZERO);

        // Assert: the small {0,0} holds part of the room for the third
        assert_eq!(alive.load(Ordering::Relaxed), 2);
    }

    fn run_group_sender(
        cache: &Arc<TrackCache>,
        publisher: MockPublisher,
    ) -> mpsc::Sender<GroupSendTask> {
        run_group_sender_under(cache, publisher, delivery_control(true))
    }

    fn run_group_sender_under(
        cache: &Arc<TrackCache>,
        publisher: MockPublisher,
        control: DeliveryControl,
    ) -> mpsc::Sender<GroupSendTask> {
        run_group_sender_on(
            cache,
            publisher,
            control,
            mpsc::channel(1).0,
            Arc::default(),
        )
    }

    fn run_group_sender_on(
        cache: &Arc<TrackCache>,
        publisher: MockPublisher,
        control: DeliveryControl,
        subscription_end_sender: mpsc::Sender<PublishDoneReason>,
        preemptible_streams: Arc<PreemptibleStreams>,
    ) -> mpsc::Sender<GroupSendTask> {
        run_group_sender_controlled(
            cache,
            publisher,
            control,
            subscription_end_sender,
            preemptible_streams,
        )
        .0
    }

    fn run_group_sender_with_priority(
        cache: &Arc<TrackCache>,
        subscriber_priority: u8,
        delivery_timeout: Option<Duration>,
        publisher: MockPublisher,
        preemptible_streams: Arc<PreemptibleStreams>,
    ) -> mpsc::Sender<GroupSendTask> {
        let mut control = delivery_control(true).with_delivery_timeout(delivery_timeout);
        control.subscriber_priority = subscriber_priority;
        run_group_sender_on(
            cache,
            publisher,
            control,
            mpsc::channel(1).0,
            preemptible_streams,
        )
    }

    fn run_group_sender_controlled(
        cache: &Arc<TrackCache>,
        publisher: MockPublisher,
        control: DeliveryControl,
        subscription_end_sender: mpsc::Sender<PublishDoneReason>,
        preemptible_streams: Arc<PreemptibleStreams>,
    ) -> (mpsc::Sender<GroupSendTask>, watch::Sender<DeliveryControl>) {
        let (task_sender, task_receiver) = mpsc::channel(1);
        let (control_sender, control_receiver) = watch::channel(control);
        let group_sender = group_sender(
            cache,
            publisher,
            task_receiver,
            control_receiver,
            subscription_end_sender,
            preemptible_streams,
        );
        tokio::spawn(group_sender.run());
        (task_sender, control_sender)
    }

    pub(super) fn group_sender(
        cache: &Arc<TrackCache>,
        publisher: MockPublisher,
        task_receiver: mpsc::Receiver<GroupSendTask>,
        control_receiver: watch::Receiver<DeliveryControl>,
        subscription_end_sender: mpsc::Sender<PublishDoneReason>,
        preemptible_streams: Arc<PreemptibleStreams>,
    ) -> GroupSender {
        GroupSender::new(
            TrackKey::new(ns("ns"), "track"),
            cache.clone(),
            Downstream {
                session_id: SessionId::new(2),
                peer: SessionPeer::Client,
                egress: SessionEgress {
                    publisher: Arc::new(publisher),
                    preemptible_streams,
                    sending_bytes: Arc::default(),
                },
                subscription: make_subscription(moqt::subscribe::FilterType::LargestObject),
            },
            task_receiver,
            Arc::default(),
            DeliverySignals {
                delivery_control_receiver: control_receiver,
                upstream_end_receiver: watch::channel(false).1,
            },
            subscription_end_sender,
        )
    }

    async fn send_stream_of_group_0(
        cache: &Arc<TrackCache>,
        control_receiver: watch::Receiver<DeliveryControl>,
    ) -> (u64, &'static str) {
        let (publisher, _observers) = MockPublisher::channel();
        let group_sender = group_sender(
            cache,
            publisher,
            mpsc::channel(1).1,
            control_receiver,
            mpsc::channel(1).0,
            Arc::default(),
        );
        let task = send_task(0);
        let factory = group_sender.stream_factory(&mut None);
        let task = stream_send_task(&group_sender, &task, factory);
        let sent = within(GroupSender::send_stream(task)).await;
        (sent.object_count, sent.end_reason)
    }

    /// The task `run` would spawn for `task`, but for its group position.
    pub(super) fn stream_send_task(
        group_sender: &GroupSender,
        task: &GroupSendTask,
        factory: SharedStreamSenderFactory,
    ) -> StreamSendTask {
        StreamSendTask {
            source: group_sender.source(task, None),
            object_id: task.object_id,
            factory,
            preemptible_streams: Arc::default(),
            sending_bytes: Arc::default(),
            delivery_stats: Arc::default(),
            unencodable: group_sender.unencodable.clone(),
            keeps_one_preference: false,
        }
    }

    pub(super) fn send_task(group_id: u64) -> GroupSendTask {
        send_task_in_generation(group_id, 0)
    }

    fn send_task_in_generation(group_id: u64, generation: usize) -> GroupSendTask {
        GroupSendTask {
            key: stream_key(group_id),
            generation,
            object_id: ObjectCursor::At(0),
            resumes: Resumes::ZERO,
            restarts: 0,
        }
    }

    #[tokio::test]
    async fn a_stream_waiting_for_stream_credit_does_not_hold_its_first_object() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, MockPublisherObservers { mut priorities, .. }) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher.stalling_stream_opens());

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), priorities.recv())
            .await
            .expect("the task should start opening its stream")
            .expect("the publisher should stay alive");

        // Assert: only the cache and this lookup hold the object
        let first = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Arc::strong_count(&first), 2);
    }

    #[tokio::test]
    async fn a_group_waiting_for_stream_credit_does_not_hold_back_the_next_group() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _first = open_group(&cache, 0, &[0]);
        let _second = open_group(&cache, 1, &[0]);
        let (publisher, MockPublisherObservers { mut priorities, .. }) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher.stalling_stream_opens());
        task_sender.send(send_task(0)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), priorities.recv())
            .await
            .expect("the task should start opening its stream")
            .expect("the publisher should stay alive");

        // Act
        task_sender.send(send_task(1)).await.unwrap();

        // Assert: group 1 waits for credit too, where the session ranks it against group 0
        tokio::time::timeout(Duration::from_secs(3), priorities.recv())
            .await
            .expect("group 1 should start opening its stream")
            .expect("the publisher should stay alive");
    }

    #[tokio::test]
    async fn a_group_without_a_delivery_timeout_and_stream_credit_ends_the_subscription_too_far_behind()
     {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, MockPublisherObservers { mut priorities, .. }) = MockPublisher::channel();
        let (end_sender, mut end_receiver) = mpsc::channel(1);
        let task_sender = run_group_sender_on(
            &cache,
            publisher.stalling_stream_opens(),
            delivery_control(true),
            end_sender,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        within(priorities.recv())
            .await
            .expect("the task should start opening its stream");
        tokio::time::pause();

        // Act
        tokio::time::advance(STREAM_CREDIT_TIMEOUT).await;

        // Assert
        let reason = within(end_receiver.recv()).await;
        assert_eq!(reason, Some(PublishDoneReason::too_far_behind()));
    }

    #[tokio::test]
    async fn a_group_with_a_long_delivery_timeout_and_no_stream_credit_is_dropped_alone() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, MockPublisherObservers { mut priorities, .. }) = MockPublisher::channel();
        let (end_sender, mut end_receiver) = mpsc::channel(1);
        let long_timeout =
            delivery_control(true).with_delivery_timeout(Some(2 * STREAM_CREDIT_TIMEOUT));
        let task_sender = run_group_sender_on(
            &cache,
            publisher.stalling_stream_opens(),
            long_timeout,
            end_sender,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        within(priorities.recv())
            .await
            .expect("the task should start opening its stream");
        tokio::time::pause();

        // Act
        tokio::time::advance(STREAM_CREDIT_TIMEOUT).await;
        drop(task_sender);

        // Assert: the group sender ends with every task, and nothing ended the subscription
        assert_eq!(within(end_receiver.recv()).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_subscription_waiting_for_stream_credit_is_not_too_far_behind() {
        // Arrange: the subscriber grants no stream credit
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let (subscription_end_sender, mut subscription_end_receiver) = mpsc::channel(1);
        let (task_sender, control_sender) = run_group_sender_controlled(
            &cache,
            publisher.stalling_stream_opens(),
            delivery_control(true),
            subscription_end_sender,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        within(observers.priorities.recv())
            .await
            .expect("the stream is being opened");

        // Act: Forward turns off while the open waits
        control_sender.send_modify(|control| {
            control.apply_update(control.requested(128, false, None, None));
        });
        tokio::time::sleep(STREAM_CREDIT_TIMEOUT + Duration::from_secs(1)).await;

        // Assert: nothing is owed to a paused subscription
        assert_eq!(
            subscription_end_receiver
                .try_recv()
                .ok()
                .map(|end| end.status_code),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_an_update_takes_back_within_the_end_group_goes_on_a_new_stream() {
        // Arrange: object 0 of the group went out
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let (task_sender, control_sender) = run_group_sender_controlled(
            &cache,
            publisher,
            delivery_control(true),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        assert_eq!(
            next_events(&mut observers.sent, 2).await,
            ["header 0", "0/0"]
        );

        // Act: the End Group moves before the group, which only the send task
        // sees, and back
        control_sender.send_modify(|control| control.end_group_exclusive = Some(0));
        assert_eq!(
            next_events(&mut observers.sent, 1).await,
            ["reset Cancelled"]
        );
        control_sender.send_modify(|control| control.end_group_exclusive = None);
        open.insert(stream_object(0, 1)).unwrap();
        open.finish();

        // Assert
        assert_eq!(
            next_events(&mut observers.sent, 3).await,
            ["header 0", "0/1", "fin"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn datagrams_an_update_takes_back_within_the_end_group_are_sent() {
        // Both sources of datagrams: arriving ones, and a subgroup sent as them.
        for arrives_as_datagrams in [true, false] {
            // Arrange: object 0 of the group went out
            let cache = Arc::new(TrackCache::new());
            let (publisher, mut observers) = MockPublisher::channel_mixing(false);
            let (key, object): (_, fn(u64, u64) -> CachedObject) = if arrives_as_datagrams {
                (SubgroupKey::Datagram { group_id: 0 }, datagram_object)
            } else {
                cache.fix_single_preference(SessionId::new(2), SinglePreference::Datagrams);
                (stream_key(0), stream_object)
            };
            let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
            let open = cache.open_subgroup(key);
            let generation = subgroup_opened_receiver.try_recv().unwrap().generation;
            open.insert(object(0, 0)).unwrap();
            let (task_sender, control_sender) = run_group_sender_controlled(
                &cache,
                publisher,
                delivery_control(true),
                mpsc::channel(1).0,
                Arc::default(),
            );
            task_sender
                .send(GroupSendTask {
                    key,
                    ..send_task_in_generation(0, generation)
                })
                .await
                .unwrap();
            within(observers.sent.recv()).await;

            // Act: the End Group moves before the group, which only the send
            // task sees, and back
            control_sender.send_modify(|control| control.end_group_exclusive = Some(0));
            settle().await;
            control_sender.send_modify(|control| control.end_group_exclusive = None);
            settle().await;
            open.insert(object(0, 1)).unwrap();

            // Assert
            let sent = within(observers.sent.recv()).await;
            assert!(
                matches!(&sent, Some(Sent::Datagram(object)) if object.location.object_id == 1),
                "arrives as datagrams: {arrives_as_datagrams}, {sent:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_that_comes_with_stream_credit_sends_nothing() {
        // Arrange: the open waits for stream credit
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let credit = Arc::new(Semaphore::new(0));
        let (task_sender, control_sender) = run_group_sender_controlled(
            &cache,
            publisher.opening_on_credit(credit.clone()),
            delivery_control(true),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        within(observers.priorities.recv())
            .await
            .expect("the stream is being opened");

        // Act: Forward turns off and credit arrives before the task runs
        control_sender.send_modify(|control| {
            control.apply_update(control.requested(128, false, None, None));
        });
        credit.add_permits(1);
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Assert
        let sent = observers.sent.try_recv();
        assert!(sent.is_err(), "sent while paused: {sent:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_object_lost_before_it_is_written_leaves_the_next_unclaimed() {
        // Arrange: object 0 is arriving and the open waits for stream credit
        let cache = Arc::new(TrackCache::new());
        let source = cache.open_subgroup(stream_key(0));
        let partial = source.begin_object(arriving_object(0, 0), 7);
        let (publisher, mut observers) = MockPublisher::channel();
        let credit = Arc::new(Semaphore::new(0));
        let task_sender = run_group_sender(&cache, publisher.opening_on_credit(credit.clone()));
        task_sender.send(send_task(0)).await.unwrap();
        within(observers.priorities.recv())
            .await
            .expect("the stream is being opened");

        // Act: object 0 is lost, and another publisher brings object 2
        let other = open_group(&cache, 0, &[2]);
        drop(partial);
        drop(source);
        other.finish();
        credit.add_permits(2);
        let mut events = Vec::new();
        while events.last().is_none_or(|event| event != "fin") {
            events.push(match within(observers.sent.recv()).await {
                Some(Sent::Object(moqt::object::SubgroupPart::Header(start))) => {
                    format!("header first_object={}", start.first_object)
                }
                Some(Sent::Object(moqt::object::SubgroupPart::Object(object))) => {
                    format!("object {}", object.location.object_id)
                }
                Some(Sent::Reset(code)) => format!("reset {code:?}"),
                Some(Sent::Closed) => "fin".to_string(),
                other => panic!("unexpected downstream event: {other:?}"),
            });
        }

        // Assert: draft-18 §11.4.2, no stream claims object 2 starts the subgroup
        assert_eq!(
            events,
            [
                "header first_object=true",
                "reset InternalError",
                "header first_object=false",
                "object 2",
                "fin"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_that_passes_the_end_group_waiting_for_stream_credit_ends_its_send_task() {
        // Arrange: the subscriber grants no stream credit
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let (end_sender, mut end_receiver) = mpsc::channel(1);
        let (task_sender, control_sender) = run_group_sender_controlled(
            &cache,
            publisher.stalling_stream_opens(),
            delivery_control(true),
            end_sender,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        within(observers.priorities.recv())
            .await
            .expect("the stream is being opened");

        // Act: the End Group moves before group 0 while the open waits
        control_sender.send_modify(|control| control.end_group_exclusive = Some(0));
        drop(task_sender);

        // Assert: the group sender ends with every task, and nothing ended the subscription
        assert_eq!(within(end_receiver.recv()).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscription_resumed_after_a_pause_opens_a_new_stream_for_a_waiting_group() {
        // Arrange: the open of group 0 waits for stream credit
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let credit = Arc::new(Semaphore::new(0));
        let (task_sender, task_receiver) = mpsc::channel(1);
        let (control_sender, control_receiver) = watch::channel(delivery_control(true));
        let group_sender = group_sender(
            &cache,
            publisher.opening_on_credit(credit.clone()),
            task_receiver,
            control_receiver,
            mpsc::channel(1).0,
            Arc::default(),
        );
        let delivery_stats = group_sender.delivery_stats.clone();
        tokio::spawn(group_sender.run());
        task_sender.send(send_task(0)).await.unwrap();
        within(observers.priorities.recv())
            .await
            .expect("the stream is being opened");

        // Act: Forward turns off and on again, then one stream is granted
        for forward in [false, true] {
            control_sender.send_modify(|control| {
                control.apply_update(control.requested(128, forward, None, None));
            });
        }
        within(observers.priorities.recv())
            .await
            .expect("a stream is opened after the resume");
        credit.add_permits(1);

        // Assert: the open the pause ended leaves the Stream Count known
        assert_eq!(
            next_events(&mut observers.sent, 2).await,
            ["header 0", "0/0"]
        );
        assert_eq!(delivery_stats.stream_count(), 1);
    }

    /// How the stream behind `sent` ends once a stream of subscriber priority 64
    /// waits for stream credit.
    /// An open that has asked for a stream and waits for credit while the second value lives.
    async fn waiting_open(
        cache: &Arc<TrackCache>,
        subscriber_priority: u8,
        preemptible_streams: Arc<PreemptibleStreams>,
    ) -> (watch::Sender<DeliveryControl>, impl Sized) {
        let (publisher, mut observers) = MockPublisher::channel();
        let group = open_group(cache, 0, &[0]);
        let mut control = delivery_control(true);
        control.subscriber_priority = subscriber_priority;
        let (tasks, control_sender) = run_group_sender_controlled(
            cache,
            publisher.stalling_stream_opens(),
            control,
            mpsc::channel(1).0,
            preemptible_streams,
        );
        tasks.send(send_task(0)).await.unwrap();
        within(observers.priorities.recv())
            .await
            .expect("the subscription should start opening its stream");
        (control_sender, (tasks, group, observers))
    }

    async fn end_after_an_open_without_stream_credit(
        preemptible_streams: Arc<PreemptibleStreams>,
        sent: &mut mpsc::UnboundedReceiver<Sent>,
    ) -> Sent {
        let cache = Arc::new(TrackCache::new());
        let _open = waiting_open(&cache, 64, preemptible_streams).await;
        within(next_end(sent)).await
    }

    #[tokio::test]
    async fn a_higher_priority_open_without_stream_credit_resets_a_lower_priority_stream() {
        // Arrange: a low-priority subscription with a DELIVERY TIMEOUT holds a stream it cannot write
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let (low_publisher, mut low_observers) = MockPublisher::channel();
        let low_cache = Arc::new(TrackCache::new());
        let _low_group = open_group(&low_cache, 0, &[0, 1]);
        let low_tasks = run_group_sender_with_priority(
            &low_cache,
            200,
            Some(Duration::from_millis(60_000)),
            low_publisher.stalling_writes(),
            preemptible_streams.clone(),
        );
        low_tasks.send(send_task(0)).await.unwrap();
        let header = within(low_observers.sent.recv()).await;
        assert!(matches!(
            header,
            Some(Sent::Object(moqt::object::SubgroupPart::Header(_)))
        ));

        // Act
        let reset =
            end_after_an_open_without_stream_credit(preemptible_streams, &mut low_observers.sent)
                .await;

        // Assert
        assert!(matches!(
            reset,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    #[tokio::test]
    async fn a_higher_priority_open_without_stream_credit_resets_an_idle_lower_priority_stream() {
        // Arrange: a low-priority subscription with a DELIVERY TIMEOUT sent its only object and
        // waits on its open stream for the next one
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let (low_publisher, mut low_observers) = MockPublisher::channel();
        let low_cache = Arc::new(TrackCache::new());
        let _low_group = open_group(&low_cache, 0, &[0]);
        let low_tasks = run_group_sender_with_priority(
            &low_cache,
            200,
            Some(Duration::from_millis(60_000)),
            low_publisher,
            preemptible_streams.clone(),
        );
        low_tasks.send(send_task(0)).await.unwrap();
        assert_eq!(
            next_events(&mut low_observers.sent, 2).await,
            ["header 0", "0/0"]
        );

        // Act
        let reset =
            end_after_an_open_without_stream_credit(preemptible_streams, &mut low_observers.sent)
                .await;

        // Assert
        assert!(matches!(
            reset,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    #[tokio::test]
    async fn a_stream_reset_over_a_skipped_object_is_not_the_one_preempted() {
        // Arrange: the lowest-priority subscriber cannot carry an object's extension header, so
        // its stream is reset and its subgroup stays open; a second one holds a stream
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let skipped_cache = Arc::new(TrackCache::new());
        let skipped_group = open_group(&skipped_cache, 0, &[]);
        let mut unencodable = stream_object(0, 0);
        unencodable
            .object
            .extension_headers
            .push_prior_group_id_gap(DRAFT14_VARINT_LIMIT);
        let _ = skipped_group.insert(unencodable);
        let (skipped_publisher, mut skipped_observers) = MockPublisher::channel();
        let mut skipped_control =
            delivery_control(true).with_delivery_timeout(Some(Duration::from_millis(60_000)));
        skipped_control.subscriber_priority = 255;
        let skipped_tasks = run_group_sender_on(
            &skipped_cache,
            skipped_publisher.encoding_as(SubscriberDraft::Draft14),
            skipped_control,
            mpsc::channel(1).0,
            preemptible_streams.clone(),
        );
        skipped_tasks.send(send_task(0)).await.unwrap();
        assert_eq!(
            next_events(&mut skipped_observers.sent, 2).await,
            ["header 0", "reset InternalError"]
        );
        let (low_publisher, mut low_observers) = MockPublisher::channel();
        let low_cache = Arc::new(TrackCache::new());
        let _low_group = open_group(&low_cache, 0, &[0]);
        let low_tasks = run_group_sender_with_priority(
            &low_cache,
            200,
            Some(Duration::from_millis(60_000)),
            low_publisher.stalling_writes(),
            preemptible_streams.clone(),
        );
        low_tasks.send(send_task(0)).await.unwrap();
        within(low_observers.sent.recv()).await;

        // Act
        let reset =
            end_after_an_open_without_stream_credit(preemptible_streams, &mut low_observers.sent)
                .await;

        // Assert
        assert!(matches!(
            reset,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    /// A stream with a DELIVERY TIMEOUT that sent `sent`, whose group ends if that ends in `fin`.
    async fn preemptible_stream(
        cache: &Arc<TrackCache>,
        subscriber_priority: u8,
        configure: fn(MockPublisher) -> MockPublisher,
        sent: &[&str],
        preemptible_streams: Arc<PreemptibleStreams>,
    ) -> (
        watch::Sender<DeliveryControl>,
        mpsc::UnboundedReceiver<Sent>,
        impl Sized,
    ) {
        let (publisher, mut observers) = MockPublisher::channel();
        let mut group = Some(open_group(cache, 0, &[0]));
        if sent.ends_with(&["fin"]) {
            group.take().unwrap().finish();
        }
        let mut control =
            delivery_control(true).with_delivery_timeout(Some(Duration::from_millis(60_000)));
        control.subscriber_priority = subscriber_priority;
        let (tasks, control_sender) = run_group_sender_controlled(
            cache,
            configure(publisher),
            control,
            mpsc::channel(1).0,
            preemptible_streams,
        );
        tasks.send(send_task(0)).await.unwrap();
        assert_eq!(next_events(&mut observers.sent, sent.len()).await, sent);
        (control_sender, observers.sent, (tasks, group))
    }

    /// A stream raised 255 → 10 is not preempted by an open at 64; a stream at 200 is.
    async fn a_raised_stream_is_not_preempted_before_a_lower_one(
        configure: fn(MockPublisher) -> MockPublisher,
        sent: &[&str],
    ) {
        // Arrange
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let [raised_cache, low_cache] = [(); 2].map(|()| Arc::new(TrackCache::new()));
        let (raised_control_sender, mut raised_sent, _raised) = preemptible_stream(
            &raised_cache,
            255,
            configure,
            sent,
            preemptible_streams.clone(),
        )
        .await;
        raised_control_sender.send_modify(|control| control.subscriber_priority = 10);
        let (_low_control_sender, mut low_sent, _low) = preemptible_stream(
            &low_cache,
            200,
            MockPublisher::stalling_writes,
            &["header 0"],
            preemptible_streams.clone(),
        )
        .await;

        // Act
        let reset =
            end_after_an_open_without_stream_credit(preemptible_streams, &mut low_sent).await;

        // Assert
        assert!(matches!(
            reset,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
        while let Ok(event) = raised_sent.try_recv() {
            assert!(matches!(event, Sent::Reprioritized(_)), "{event:?}");
        }
    }

    #[tokio::test]
    async fn a_stream_raised_by_an_update_is_not_the_one_preempted() {
        // Arrange / Act / Assert
        a_raised_stream_is_not_preempted_before_a_lower_one(|idle| idle, &["header 0", "0/0"])
            .await;
    }

    #[tokio::test]
    async fn a_write_blocked_stream_raised_by_an_update_is_not_the_one_preempted() {
        // Arrange / Act / Assert
        a_raised_stream_is_not_preempted_before_a_lower_one(
            MockPublisher::stalling_writes,
            &["header 0"],
        )
        .await;
    }

    #[tokio::test]
    async fn a_closed_stream_raised_by_an_update_is_not_the_one_preempted() {
        // Arrange / Act / Assert
        a_raised_stream_is_not_preempted_before_a_lower_one(
            MockPublisher::withholding_acknowledgements,
            &["header 0", "0/0", "fin"],
        )
        .await;
    }

    /// A stream at 10 lowered to 200 after an open at 64 began waiting is reset by that open.
    async fn a_stream_lowered_while_a_higher_open_waits_is_reset(
        configure: fn(MockPublisher) -> MockPublisher,
        sent: &[&str],
    ) {
        // Arrange
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let [cache, open_cache] = [(); 2].map(|()| Arc::new(TrackCache::new()));
        let (control_sender, mut lowered_sent, _lowered) =
            preemptible_stream(&cache, 10, configure, sent, preemptible_streams.clone()).await;
        let _open = waiting_open(&open_cache, 64, preemptible_streams).await;

        // Act
        control_sender.send_modify(|control| control.subscriber_priority = 200);

        // Assert
        let reset = loop {
            match next_end(&mut lowered_sent).await {
                Sent::Reset(code) => break code,
                Sent::Reprioritized(_) => {}
                other => panic!("unexpected downstream event: {other:?}"),
            }
        };
        assert_eq!(reset, moqt::object::DataStreamResetCode::DeliveryTimeout);
    }

    #[tokio::test]
    async fn an_idle_stream_lowered_after_a_higher_open_began_waiting_is_reset() {
        // Arrange / Act / Assert
        a_stream_lowered_while_a_higher_open_waits_is_reset(|idle| idle, &["header 0", "0/0"])
            .await;
    }

    #[tokio::test]
    async fn a_write_blocked_stream_lowered_after_a_higher_open_began_waiting_is_reset() {
        // Arrange / Act / Assert
        a_stream_lowered_while_a_higher_open_waits_is_reset(
            MockPublisher::stalling_writes,
            &["header 0"],
        )
        .await;
    }

    #[tokio::test]
    async fn a_closed_stream_lowered_after_a_higher_open_began_waiting_is_reset() {
        // Arrange / Act / Assert
        a_stream_lowered_while_a_higher_open_waits_is_reset(
            MockPublisher::withholding_acknowledgements,
            &["header 0", "0/0", "fin"],
        )
        .await;
    }

    #[tokio::test]
    async fn a_lower_stream_that_opens_while_an_open_waits_is_reset() {
        // Arrange
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let [cache, open_cache] = [(); 2].map(|()| Arc::new(TrackCache::new()));
        let _open = waiting_open(&open_cache, 64, preemptible_streams.clone()).await;

        // Act
        let (_control_sender, mut sent, _stream) = preemptible_stream(
            &cache,
            200,
            MockPublisher::stalling_writes,
            &["header 0"],
            preemptible_streams,
        )
        .await;

        // Assert
        assert!(matches!(
            next_end(&mut sent).await,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_open_resets_only_one_stream() {
        // Arrange
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let [first_cache, second_cache, open_cache] = [(); 3].map(|()| Arc::new(TrackCache::new()));
        let mut streams = Vec::new();
        for cache in [&first_cache, &second_cache] {
            streams.push(
                preemptible_stream(
                    cache,
                    200,
                    MockPublisher::stalling_writes,
                    &["header 0"],
                    preemptible_streams.clone(),
                )
                .await,
            );
        }
        let _open = waiting_open(&open_cache, 64, preemptible_streams).await;

        // Act
        for (control_sender, ..) in &streams {
            control_sender.send_modify(|control| control.subscriber_priority = 201);
        }
        tokio::time::sleep(Duration::from_millis(1)).await;

        // Assert
        let resets = streams
            .iter_mut()
            .flat_map(|(_, sent, _)| std::iter::from_fn(|| sent.try_recv().ok()))
            .filter(|event| matches!(event, Sent::Reset(_)))
            .count();
        assert_eq!(resets, 1);
    }

    #[tokio::test]
    async fn a_waiting_open_raised_above_a_stream_resets_it() {
        // Arrange
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let [cache, open_cache] = [(); 2].map(|()| Arc::new(TrackCache::new()));
        let (_control_sender, mut sent, _stream) = preemptible_stream(
            &cache,
            64,
            |idle| idle,
            &["header 0", "0/0"],
            preemptible_streams.clone(),
        )
        .await;
        let (open_control_sender, _open) =
            waiting_open(&open_cache, 200, preemptible_streams).await;

        // Act
        open_control_sender.send_modify(|control| control.subscriber_priority = 10);

        // Assert
        assert!(matches!(
            next_end(&mut sent).await,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn an_update_of_a_subscription_does_not_reset_its_first_group_for_its_next() {
        // `select!` polls in random order, so one round does not prove it
        for (from, to) in [(10, 200), (200, 10)].repeat(32) {
            // Arrange: group 0 holds a stream and group 1, second in line, waits for one
            let preemptible_streams = Arc::new(PreemptibleStreams::default());
            let cache = Arc::new(TrackCache::new());
            let _groups = [open_group(&cache, 0, &[0]), open_group(&cache, 1, &[0])];
            let mut control =
                delivery_control(true).with_delivery_timeout(Some(Duration::from_millis(60_000)));
            control.subscriber_priority = from;
            let (control_sender, control_receiver) = watch::channel(control);
            let (publisher, mut observers) = MockPublisher::channel();
            let (opening_publisher, mut opening_observers) = MockPublisher::channel();
            let [tasks, opening_tasks] = [publisher, opening_publisher.stalling_stream_opens()]
                .map(|publisher| {
                    let (tasks, task_receiver) = mpsc::channel(1);
                    let mut sender = group_sender(
                        &cache,
                        publisher,
                        task_receiver,
                        control_receiver.clone(),
                        mpsc::channel(1).0,
                        preemptible_streams.clone(),
                    );
                    sender.group_positions = GroupPositions::new(GroupOrder::Ascending);
                    let first = sender.group_positions.enter(0);
                    tokio::spawn(async move {
                        let _first = first;
                        sender.run().await
                    });
                    tasks
                });
            tasks.send(send_task(0)).await.unwrap();
            assert_eq!(
                next_events(&mut observers.sent, 2).await,
                ["header 0", "0/0"]
            );
            opening_tasks.send(send_task(1)).await.unwrap();
            within(opening_observers.priorities.recv()).await;

            // Act
            control_sender.send_modify(|control| control.subscriber_priority = to);
            tokio::time::sleep(Duration::from_millis(1)).await;

            // Assert
            while let Ok(event) = observers.sent.try_recv() {
                assert!(matches!(event, Sent::Reprioritized(_)), "{event:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_blocked_group_that_a_newer_one_moved_back_is_preempted_by_an_equal_subscription() {
        // Arrange: in descending order group 1 puts group 0, blocked in a write, second
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let cache = Arc::new(TrackCache::new());
        let _older_group = open_group(&cache, 0, &[0]);
        let _newer_group = open_group(&cache, 1, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let (tasks, task_receiver) = mpsc::channel(1);
        let mut control =
            delivery_control(true).with_delivery_timeout(Some(Duration::from_millis(60_000)));
        control.subscriber_priority = 64;
        let (_control_sender, control_receiver) = watch::channel(control);
        let mut sender = group_sender(
            &cache,
            publisher.stalling_writes(),
            task_receiver,
            control_receiver,
            mpsc::channel(1).0,
            preemptible_streams.clone(),
        );
        sender.group_positions = GroupPositions::new(GroupOrder::Descending);
        tokio::spawn(sender.run());
        for (group_id, header) in [(0, "header 0"), (1, "header 1")] {
            tasks.send(send_task(group_id)).await.unwrap();
            assert_eq!(next_events(&mut observers.sent, 1).await, [header]);
        }

        // Act
        let reset =
            end_after_an_open_without_stream_credit(preemptible_streams, &mut observers.sent).await;

        // Assert
        assert!(matches!(
            reset,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    #[tokio::test]
    async fn a_stream_without_a_delivery_timeout_is_not_preempted() {
        // Arrange
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let low_cache = Arc::new(TrackCache::new());
        let _low_group = open_group(&low_cache, 0, &[0, 1]);
        let (low_publisher, mut low_observers) = MockPublisher::channel();
        let mut low_control = delivery_control(true);
        low_control.subscriber_priority = 200;
        let low_tasks = run_group_sender_on(
            &low_cache,
            low_publisher.stalling_writes(),
            low_control,
            mpsc::channel(1).0,
            preemptible_streams.clone(),
        );
        low_tasks.send(send_task(0)).await.unwrap();
        within(low_observers.sent.recv()).await;
        let high_cache = Arc::new(TrackCache::new());
        let _high_group = open_group(&high_cache, 0, &[0]);
        let (high_publisher, mut high_observers) = MockPublisher::channel();
        let mut high_control = delivery_control(true);
        high_control.subscriber_priority = 64;
        let high_tasks = run_group_sender_on(
            &high_cache,
            high_publisher.stalling_stream_opens(),
            high_control,
            mpsc::channel(1).0,
            preemptible_streams.clone(),
        );

        // Act
        high_tasks.send(send_task(0)).await.unwrap();
        within(high_observers.priorities.recv()).await;

        // Assert: nothing listed, so nothing to preempt
        assert!(!preemptible_streams.preempt_below(i32::MAX));
        assert!(low_observers.sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_open_that_waits_behind_another_open_preempts_no_stream() {
        // Arrange: the subscriber's credit is not used up
        let streams = Arc::new(PreemptibleStreams::default());
        let mut lower = streams.register(|| i32::MIN);
        let cache = Arc::new(TrackCache::new());
        let _group = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender_on(
            &cache,
            publisher.queueing_stream_opens(),
            delivery_control(true),
            mpsc::channel(1).0,
            streams.clone(),
        );

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        within(observers.priorities.recv()).await.unwrap();
        settle().await;

        // Assert
        assert!(lower.preempted().now_or_never().is_none());
    }

    const DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);

    fn delivery_control_with_timeout() -> DeliveryControl {
        delivery_control(true).with_delivery_timeout(Some(DELIVERY_TIMEOUT))
    }

    async fn next_end(sent: &mut mpsc::UnboundedReceiver<Sent>) -> Sent {
        loop {
            let next = within(sent.recv())
                .await
                .expect("the publisher should stay alive");
            match next {
                Sent::Object(_) => {}
                end => return end,
            }
        }
    }

    #[tokio::test]
    async fn a_group_that_passes_its_delivery_timeout_waiting_for_stream_credit_is_not_sent() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _first = open_group(&cache, 0, &[0]);
        let _second = open_group(&cache, 1, &[0]);
        let (publisher, MockPublisherObservers { mut priorities, .. }) = MockPublisher::channel();
        let task_sender = run_group_sender_under(
            &cache,
            publisher.stalling_stream_opens(),
            delivery_control_with_timeout(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        priorities
            .recv()
            .await
            .expect("group 0 should start opening its stream");

        // Act: group 1's task starts after its object's delivery timeout, before the stream credit timeout
        tokio::time::pause();
        tokio::time::advance(DELIVERY_TIMEOUT).await;
        task_sender.send(send_task(1)).await.unwrap();

        // Assert: group 1's task ends at once, expired, so only group 0 ever asked for a stream
        assert!(DELIVERY_TIMEOUT < STREAM_CREDIT_TIMEOUT);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(priorities.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_reopened_after_a_pause_does_not_inherit_the_previous_delivery_timeout() {
        // Arrange: object 0 is sent on a stream the subscriber does not acknowledge
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let (task_sender, control) = run_group_sender_controlled(
            &cache,
            publisher
                .withholding_acknowledgements()
                .encoding_as(SubscriberDraft::Draft18),
            delivery_control_with_timeout(),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        assert_eq!(
            next_events(&mut observers.sent, 2).await,
            ["header 0", "0/0"]
        );
        let update = |forward| {
            control.send_modify(|control| {
                let requested = control.requested(128, forward, None, Some(location(0, 0)));
                control.apply_update(requested);
            });
        };
        update(false);
        assert_eq!(
            next_events(&mut observers.sent, 1).await,
            ["reset Cancelled"]
        );

        // Act: past that object's timeout the subscription resumes, and the new
        // stream ends with no object written, as the subscriber's draft cannot
        // carry the only one
        tokio::time::advance(DELIVERY_TIMEOUT).await;
        update(true);
        open.insert(status_object(0, 1, ObjectStatus::DoesNotExist))
            .unwrap();
        open.finish();
        let reopened = next_events(&mut observers.sent, 2).await;
        settle().await;

        // Assert: the FIN is not replaced by a reset
        assert_eq!(reopened, ["header 0", "fin"]);
        assert!(observers.sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_eviction_while_the_last_object_is_being_sent_still_finishes_a_finished_subgroup() {
        // Arrange: finished subgroup 0, 1; object 1 is already being sent
        let cache = Arc::new(TrackCache::new());
        open_group(&cache, 0, &[0, 1]).finish();
        let (publisher, mut observers) = MockPublisher::channel();
        let (publisher, gate) = publisher.gating_write_at(location(0, 1));
        let task_sender = run_group_sender(&cache, publisher);
        task_sender.send(send_task(0)).await.unwrap();
        let before = next_events(&mut observers.sent, 2).await;
        gate.wait_until_entered().await;

        // Act: every cached object leaves while object 1 is inside send_object
        tokio::time::sleep(Duration::from_millis(1)).await;
        cache.evict(Duration::ZERO);
        gate.release();
        let after = next_events(&mut observers.sent, 2).await;

        // Assert: the subgroup finished, so object 1 is followed by a FIN
        assert_eq!(before, vec!["header 0", "0/0"]);
        assert_eq!(after, vec!["0/1", "fin"]);
    }

    #[tokio::test]
    async fn an_eviction_while_the_last_object_is_being_sent_still_resets_an_aborted_subgroup() {
        // Arrange: aborted subgroup 0, 1; object 1 is already being sent
        let cache = Arc::new(TrackCache::new());
        drop(open_group(&cache, 0, &[0, 1]));
        let (publisher, mut observers) = MockPublisher::channel();
        let (publisher, gate) = publisher.gating_write_at(location(0, 1));
        let task_sender = run_group_sender(&cache, publisher);
        task_sender.send(send_task(0)).await.unwrap();
        let before = next_events(&mut observers.sent, 2).await;
        gate.wait_until_entered().await;

        // Act: every cached object leaves while object 1 is inside send_object
        tokio::time::sleep(Duration::from_millis(1)).await;
        cache.evict(Duration::ZERO);
        gate.release();
        let after = next_events(&mut observers.sent, 2).await;

        // Assert: the subgroup ended without a FIN, so the stream resets
        assert_eq!(before, vec!["header 0", "0/0"]);
        assert_eq!(after, vec!["0/1", "reset InternalError"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slowly_taken_object_has_the_quiet_time_to_arrive_before_the_reset() {
        // Arrange: only a relay still sends group 0 to a relay whose subscription ended
        let cache = Arc::new(TrackCache::new());
        let _open = cache.open_subgroup_from(stream_key(0), SessionPeer::Relay);
        cache
            .insert(stream_object(0, 0))
            .expect("the first object is not malformed");
        let (publisher, mut observers) = MockPublisher::channel();
        let (publisher, gate) = publisher.gating_write_at(location(0, 0));
        let (task_sender, task_receiver) = mpsc::channel(1);
        let mut group_sender = group_sender(
            &cache,
            publisher,
            task_receiver,
            watch::channel(delivery_control(true)).1,
            mpsc::channel(1).0,
            Arc::default(),
        );
        group_sender.downstream.peer = SessionPeer::Relay;
        let (_upstream_end_sender, upstream_end_receiver) = watch::channel(true);
        group_sender.upstream_end_receiver = upstream_end_receiver;
        tokio::spawn(group_sender.run());
        task_sender.send(send_task(0)).await.unwrap();
        gate.wait_until_entered().await;

        // Act: the peer takes the object after more than the quiet time
        tokio::time::advance(RELAY_QUIET_TIME * 2).await;
        gate.release();
        let written = next_events(&mut observers.sent, 2).await;
        let written_at = tokio::time::Instant::now();
        let ended = next_events(&mut observers.sent, 1).await;

        // Assert
        assert_eq!(written, ["header 0", "0/0"]);
        assert_eq!(ended, ["reset InternalError"]);
        assert!(written_at.elapsed() >= RELAY_QUIET_TIME);
    }

    #[tokio::test(start_paused = true)]
    async fn an_object_that_expires_while_an_update_is_applied_is_not_sent() {
        // Arrange: the reader got object 0
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let (task_sender, control) = run_group_sender_controlled(
            &cache,
            publisher,
            delivery_control(true),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        assert_eq!(
            next_events(&mut observers.sent, 2).await,
            ["header 0", "0/0"]
        );

        // Act: object 1 arrives and expires while an update is applied
        let applying = ResumingDelivery::mark(control.clone());
        let object = expiring_after(stream_object(0, 1), Duration::from_millis(1));
        open.insert(object).unwrap();
        settle().await;
        tokio::time::advance(Duration::from_millis(2)).await;
        drop(applying);

        // Assert
        assert_eq!(
            next_events(&mut observers.sent, 1).await,
            ["reset InternalError"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_datagram_that_expires_while_an_update_is_applied_is_not_sent() {
        // Arrange: the reader got datagram 0
        let cache = Arc::new(TrackCache::new());
        let key = SubgroupKey::Datagram { group_id: 0 };
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        let open = cache.open_subgroup(key);
        let generation = subgroup_opened_receiver.try_recv().unwrap().generation;
        open.insert(datagram_object(0, 0)).unwrap();
        let (publisher, mut observers) = MockPublisher::channel();
        let (task_sender, control) = run_group_sender_controlled(
            &cache,
            publisher,
            delivery_control(true),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender
            .send(GroupSendTask {
                key,
                ..send_task_in_generation(0, generation)
            })
            .await
            .unwrap();
        within(observers.sent.recv()).await;

        // Act: datagram 1 arrives and expires while an update is applied
        let applying = ResumingDelivery::mark(control.clone());
        let object = expiring_after(datagram_object(0, 1), Duration::from_millis(1));
        open.insert(object).unwrap();
        settle().await;
        tokio::time::advance(Duration::from_millis(2)).await;
        drop(applying);
        open.insert(datagram_object(0, 2)).unwrap();

        // Assert
        let sent = within(observers.sent.recv()).await;
        assert!(
            matches!(&sent, Some(Sent::Datagram(object)) if object.location.object_id == 2),
            "{sent:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_moved_back_while_a_stream_waits_to_open_sends_what_it_now_owes() {
        // Arrange: a subscription from object 2 whose stream waits for credit
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0, 2]);
        let (publisher, mut observers) = MockPublisher::channel();
        let credit = Arc::new(Semaphore::new(0));
        let from = |object_id| FilterType::AbsoluteStart {
            location: location(0, object_id),
        };
        let (task_sender, control) = run_group_sender_controlled(
            &cache,
            publisher.opening_on_credit(credit.clone()),
            DeliveryControl::new(128, true, &from(2), None),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender
            .send(GroupSendTask {
                object_id: ObjectCursor::At(2),
                ..send_task(0)
            })
            .await
            .unwrap();
        within(observers.priorities.recv()).await.unwrap();

        // Act: the start moves back to 0 when object 0 is the Largest Object,
        // and object 1 arrives, before the credit
        control.send_modify(|control| {
            let requested = control.requested(128, true, Some(from(0)), Some(location(0, 0)));
            control.apply_update(requested);
        });
        open.insert(stream_object(0, 1)).unwrap();
        open.finish();
        credit.add_permits(1);

        // Assert
        assert_eq!(
            next_events(&mut observers.sent, 4).await,
            ["header 0", "0/1", "0/2", "fin"]
        );
    }

    #[tokio::test]
    async fn a_reader_held_by_forward_zero_keeps_its_group_runs() {
        // Arrange: subgroup 0, 1 is open and a Forward 0 subscription parks its reader
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0, 1]);
        let (publisher, _observers) = MockPublisher::channel();
        let (task_sender, _control) = run_group_sender_controlled(
            &cache,
            publisher,
            delivery_control(false),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;

        // Act: the subgroup finishes and every object leaves before the parked
        // task is polled again
        open.finish();
        cache.evict(Duration::ZERO);
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;

        // Assert: the held reader's token kept the finished run's eviction record
        assert!(
            matches!(
                next,
                Ok(NextObject::Evicted { resume_from })
                    if resume_from == ObjectCursor::after(1)
            ),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn a_stream_reports_how_many_objects_it_sent_and_how_it_ended() {
        // Arrange
        let finished = Arc::new(TrackCache::new());
        insert_closed_group(&finished, 0, &[0, 1]);
        let aborted = Arc::new(TrackCache::new());
        insert_aborted_group(&aborted, 0, &[0]);
        let aborted_before_an_object = Arc::new(TrackCache::new());
        insert_aborted_group(&aborted_before_an_object, 0, &[]);
        let (_control_sender, control_receiver) = watch::channel(delivery_control(true));

        // Act
        let mut sent = Vec::new();
        for cache in [&finished, &aborted, &aborted_before_an_object] {
            sent.push(send_stream_of_group_0(cache, control_receiver.clone()).await);
        }

        // Assert
        assert_eq!(
            sent,
            vec![
                (2, "cache_closed"),
                (1, "upstream_aborted"),
                (0, "no_objects")
            ]
        );
    }

    #[tokio::test]
    async fn a_held_stream_ends_when_its_subgroup_has_ended() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 0, &[0]);
        let (_control_sender, control_receiver) = watch::channel(delivery_control(false));

        // Act
        let sent = send_stream_of_group_0(&cache, control_receiver).await;

        // Assert
        assert_eq!(sent, (0, "not_resumed"));
    }

    #[tokio::test]
    async fn a_held_stream_whose_group_leaves_the_range_ends_as_left_range() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (control_sender, control_receiver) = watch::channel(delivery_control(false));

        // Act: the update comes once the stream is held
        let (sent, ()) = tokio::join!(send_stream_of_group_0(&cache, control_receiver), async {
            tokio::task::yield_now().await;
            control_sender.send_modify(|control| control.end_group_exclusive = Some(0));
            drop(control_sender);
        });

        // Assert
        assert_eq!(sent, (0, "left_range"));
    }

    #[tokio::test]
    async fn datagrams_go_on_after_the_last_subscribe_update() {
        // Arrange: the sender of the updates is gone
        let cache = Arc::new(TrackCache::new());
        let key = SubgroupKey::Datagram { group_id: 0 };
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        let datagrams = cache.open_subgroup(key);
        let generation = subgroup_opened_receiver.try_recv().unwrap().generation;
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher);
        task_sender
            .send(GroupSendTask {
                key,
                ..send_task_in_generation(0, generation)
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;

        // Act
        let _ = datagrams.insert(datagram_object(0, 0));
        let sent = within(observers.sent.recv()).await;

        // Assert
        assert!(matches!(sent, Some(Sent::Datagram(_))), "{sent:?}");
    }

    #[tokio::test]
    async fn a_reopened_run_does_not_inherit_the_evictions_of_its_previous_run() {
        // Arrange: subgroup 1 keeps the group live; run 0 writes 0, 1, 2,
        // aborts and is evicted; run 1 starts with object 0
        let cache = Arc::new(TrackCache::new());
        let _other_subgroup = cache.open_subgroup(subgroup_key(0, 1));
        let aborted = cache.open_subgroup(stream_key(0));
        for object_id in 0..=2 {
            let _ = aborted.insert(stream_object(0, object_id));
        }
        drop(aborted);
        tokio::time::sleep(Duration::from_millis(1)).await;
        cache.evict(Duration::ZERO);
        let reopened = cache.open_subgroup(stream_key(0));
        let _ = reopened.insert(stream_object(0, 0));
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher);

        // Act
        task_sender
            .send(send_task_in_generation(0, 1))
            .await
            .unwrap();
        let first = next_events(&mut observers.sent, 2).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        for object_id in 1..=3 {
            let _ = reopened.insert(stream_object(0, object_id));
        }
        let later = next_events(&mut observers.sent, 3).await;
        reopened.finish();
        let end = next_events(&mut observers.sent, 1).await;

        // Assert: objects 1, 2, 3 follow object 0 on the same stream
        assert_eq!(first, vec!["header 0", "0/0"]);
        assert_eq!(later, vec!["0/1", "0/2", "0/3"]);
        assert_eq!(end, vec!["fin"]);
    }

    #[tokio::test]
    async fn an_evicted_tail_resets_the_stream_and_ends_without_a_fin() {
        // Arrange: closed subgroup 0, 1, 2; only object 2 expired and was evicted
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(stream_object(0, 0));
        let _ = open.insert(stream_object(0, 1));
        let _ = open.insert(expiring_after(
            stream_object(0, 2),
            Duration::from_millis(1),
        ));
        open.finish();
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache.evict(Duration::from_secs(10));
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher);

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        let steps = next_events(&mut observers.sent, 4).await;
        let no_more = tokio::time::timeout(Duration::from_millis(50), observers.sent.recv()).await;

        // Assert: the tail loss resets the stream and sends no FIN
        assert_eq!(steps, vec!["header 0", "0/0", "0/1", "reset InternalError"]);
        assert!(no_more.is_err(), "no FIN may follow the reset: {no_more:?}");
    }

    #[tokio::test]
    async fn an_evicted_middle_object_resets_the_stream_and_later_objects_use_a_new_one() {
        // Arrange: open subgroup 0, 1, 2; object 1 expired and was evicted
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(stream_object(0, 0));
        let _ = open.insert(expiring_after(
            stream_object(0, 1),
            Duration::from_millis(1),
        ));
        let _ = open.insert(stream_object(0, 2));
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache.evict(Duration::from_secs(10));
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher);

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        let first = next_events(&mut observers.sent, 5).await;
        let _ = open.insert(stream_object(0, 3));
        let later = next_events(&mut observers.sent, 1).await;
        open.finish();
        let end = next_events(&mut observers.sent, 1).await;

        // Assert: object 2 and the later live object 3 arrive on the new stream
        assert_eq!(
            first,
            vec!["header 0", "0/0", "reset InternalError", "header 0", "0/2"]
        );
        assert_eq!(later, vec!["0/3"]);
        assert_eq!(end, vec!["fin"]);
    }

    #[tokio::test]
    async fn an_unloadable_payload_resets_the_stream_and_later_objects_use_a_new_one() {
        // Arrange: object 1 is the oldest, spills to disk and its segment disappears
        let dir = TempDir::new("group-sender-unloadable");
        let disk = DiskCacheTask::run(dir.config(u64::MAX));
        let payload_len = stream_object(0, 0).object.payload.len() as u64;
        // Room for all three objects once one payload is on disk only
        let cap = 3 * OBJECT_OVERHEAD_BYTES + 2 * payload_len;
        let store = TrackCacheStore::with_disk(Some(disk.handle()), cap);
        let cache = store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let stamp = CacheStamp {
            max_cache_duration: None,
            persist: true,
            status_may_change: false,
        };
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(stamp.apply(stream_object_with_payload(
            0,
            1,
            Bytes::from_static(b"stored!"),
        )));
        tokio::time::sleep(Duration::from_millis(2)).await;
        let _ = open.insert(stream_object(0, 0));
        let _ = open.insert(stream_object(0, 2));
        open.finish();
        wait_until_stored(&cache, location(0, 1)).await;
        store.evict(Duration::from_secs(3600));
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher);

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        let steps = next_events(&mut observers.sent, 6).await;

        // Assert
        assert_eq!(
            steps,
            vec![
                "header 0",
                "0/0",
                "reset InternalError",
                "header 0",
                "0/2",
                "fin"
            ]
        );
    }

    #[tokio::test]
    async fn a_write_still_pending_at_the_delivery_timeout_resets_the_stream() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _open = open_group(&cache, 0, &[0]);
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender_under(
            &cache,
            publisher.stalling_writes(),
            delivery_control_with_timeout(),
        );

        task_sender.send(send_task(0)).await.unwrap();
        let header = observers.sent.recv().await;

        // Act: the delivery timeout passes while the object's write is pending
        tokio::time::pause();
        tokio::time::advance(DELIVERY_TIMEOUT).await;

        // Assert
        assert!(matches!(header, Some(Sent::Object(_))));
        assert!(matches!(
            next_end(&mut observers.sent).await,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    #[tokio::test]
    async fn a_closed_stream_unacknowledged_at_the_delivery_timeout_is_reset() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        open_group(&cache, 0, &[0]).finish();
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender_under(
            &cache,
            publisher.withholding_acknowledgements(),
            delivery_control_with_timeout(),
        );

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        let closed = next_end(&mut observers.sent).await;
        tokio::time::pause();
        tokio::time::advance(DELIVERY_TIMEOUT).await;

        // Assert
        assert!(matches!(closed, Sent::Closed));
        assert!(matches!(
            next_end(&mut observers.sent).await,
            Sent::Reset(moqt::object::DataStreamResetCode::DeliveryTimeout)
        ));
    }

    #[tokio::test]
    async fn a_closed_stream_without_a_delivery_timeout_still_moves_with_its_group() {
        // Arrange: group 0 is open; group 1 is closed but unacknowledged behind it
        let cache = Arc::new(TrackCache::new());
        let first_group = open_group(&cache, 0, &[0]);
        open_group(&cache, 1, &[0]).finish();
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher.withholding_acknowledgements());
        task_sender.send(send_task(0)).await.unwrap();
        task_sender.send(send_task(1)).await.unwrap();
        assert!(matches!(next_end(&mut observers.sent).await, Sent::Closed));

        // Act: group 0 ends upstream without a FIN
        drop(first_group);

        // Assert
        let reprioritized = loop {
            if let Sent::Reprioritized(priority) = next_end(&mut observers.sent).await {
                break priority;
            }
        };
        assert_eq!(reprioritized.group_position, 0);
    }

    #[tokio::test]
    async fn a_closed_stream_still_takes_a_new_subscriber_priority() {
        // Arrange: group 0 is closed but unacknowledged
        let cache = Arc::new(TrackCache::new());
        open_group(&cache, 0, &[0]).finish();
        let (publisher, mut observers) = MockPublisher::channel();
        let (task_sender, control) = run_group_sender_controlled(
            &cache,
            publisher.withholding_acknowledgements(),
            delivery_control(true),
            mpsc::channel(1).0,
            Arc::default(),
        );
        task_sender.send(send_task(0)).await.unwrap();
        assert!(matches!(next_end(&mut observers.sent).await, Sent::Closed));

        // Act
        control.send_modify(|control| control.subscriber_priority = 10);

        // Assert
        let reprioritized = next_end(&mut observers.sent).await;
        assert!(
            matches!(reprioritized, Sent::Reprioritized(priority) if priority.subscriber_priority == 10),
            "{reprioritized:?}"
        );
    }

    #[tokio::test]
    async fn an_acknowledged_stream_is_not_reset_at_the_delivery_timeout() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        open_group(&cache, 0, &[0]).finish();
        let (publisher, mut observers) = MockPublisher::channel();
        let task_sender =
            run_group_sender_under(&cache, publisher, delivery_control_with_timeout());

        // Act
        task_sender.send(send_task(0)).await.unwrap();
        let closed = next_end(&mut observers.sent).await;
        tokio::time::pause();
        tokio::time::advance(DELIVERY_TIMEOUT * 2).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Assert
        assert!(matches!(closed, Sent::Closed));
        assert!(observers.sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn send_tasks_beyond_the_cap_wait_until_one_ends() {
        // Arrange: every subgroup is open and empty, so each task waits for its first object
        let cache = Arc::new(TrackCache::new());
        let task_count = MAX_CONCURRENT_SEND_TASKS as u64 + 1;
        let mut opens: Vec<_> = (0..task_count)
            .map(|group_id| open_group(&cache, group_id, &[]))
            .collect();
        let (publisher, _observers) = MockPublisher::channel();
        let task_sender = run_group_sender(&cache, publisher);

        // Act
        for group_id in 0..task_count {
            task_sender.send(send_task(group_id)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Assert: the task past the cap stays in the channel
        assert_eq!(task_sender.capacity(), 0);

        // Act
        opens.remove(0).finish();

        // Assert: the ended task frees a slot for the waiting one
        wait_until(|| task_sender.capacity() == 1)
            .await
            .expect("the group sender should take the waiting task");
    }

    fn send_error(error: TransportSendError) -> anyhow::Error {
        Err::<(), _>(error)
            .context("send subgroup object")
            .unwrap_err()
    }

    #[test]
    fn subscriber_leaving_ends_the_stream_as_routine() {
        // Arrange
        let stopped = send_error(TransportSendError::Stopped { code: Some(0) });
        let lost = send_error(TransportSendError::ConnectionLost {
            reason: "timed out".into(),
        });

        // Act / Assert
        assert_eq!(
            send_failure_reason(&stopped, Some(3), "send_object_failed"),
            "peer_stopped"
        );
        assert_eq!(
            send_failure_reason(&lost, Some(3), "send_object_failed"),
            "connection_lost"
        );
    }

    #[test]
    fn other_send_failures_keep_the_fault_reason() {
        // Arrange
        let error = anyhow::anyhow!("Header not set for StreamSender");

        // Act
        let reason = send_failure_reason(&error, None, "send_header_failed");

        // Assert
        assert_eq!(reason, "send_header_failed");
    }
}
