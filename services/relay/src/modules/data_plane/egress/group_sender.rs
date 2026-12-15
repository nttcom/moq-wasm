use moqt::{
    TransportSendError,
    object::{
        DataStreamResetCode, DatagramDelivery, ForwardingPreference, SubgroupPart,
        UnencodableObject,
    },
};
use std::{sync::Arc, time::Duration};

use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::Instant,
};
use tracing::{Instrument, Span};

use crate::modules::{
    data_plane::cache::{
        subgroup_key::SubgroupKey,
        track_cache::{NextObject, PartialEnd, PartialObject, TrackCache, TrackMalformed},
    },
    domain::{
        delivery_control::DeliveryControl,
        delivery_stats::DeliveryStats,
        object_cursor::ObjectCursor,
        publish_done_reason::PublishDoneReason,
        session_id::SessionId,
        single_preference::{SinglePreference, converted_datagram_subgroup},
        track_key::TrackKey,
    },
    session::{
        data_sender::{
            DataSender, datagram_sender::DatagramSender, stream_sender_factory::StreamSenderFactory,
        },
        session_closed::is_session_closed,
    },
};

use super::{
    group_positions::{GroupPosition, GroupPositions},
    preemptible_streams::{PreemptibleStream, PreemptibleStreams},
    runner::Downstream,
    scheduler::GroupSendTask,
};

/// Per subscription. Only a subscriber that stopped reading reaches it,
/// since a live track keeps a few subgroups open; the scheduler then blocks
/// on the task channel, and its lag scan schedules the missed groups that are
/// still cached.
const MAX_CONCURRENT_SEND_TASKS: usize = 256;
/// How long a group waits for stream credit. Past it:
/// - without a DELIVERY TIMEOUT, the subscription must deliver every object
///   (draft-14 §9.2.1.2), so it ends with TOO_FAR_BEHIND; the reset of its
///   open streams returns their credit to the session's other subscriptions.
/// - with a DELIVERY TIMEOUT, only the group drops.
const STREAM_CREDIT_TIMEOUT: Duration = Duration::from_secs(10);

type SharedStreamSenderFactory = Arc<dyn StreamSenderFactory>;

pub(crate) struct GroupSender {
    track_key: TrackKey,
    cache: Arc<TrackCache>,
    downstream: Downstream,
    receiver: mpsc::Receiver<GroupSendTask>,
    delivery_stats: Arc<DeliveryStats>,
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    group_positions: GroupPositions,
    /// Set once the scheduler has scheduled its last task.
    schedule_over_sender: watch::Sender<bool>,
    unencodable: Unencodable,
}

/// Refuses an object the subscriber's draft cannot carry.
#[derive(Clone)]
struct Unencodable {
    track_key: TrackKey,
    session_id: SessionId,
    request_id: u64,
    subscription_end_sender: mpsc::Sender<PublishDoneReason>,
}

/// What a send task loses to an object its subscriber's draft cannot carry.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// Only the object: the next one of the subgroup can be sent.
    Object,
    /// The rest of its stream: the subgroup, or the whole subscription.
    Stream,
}

impl Unencodable {
    /// Logs the refusal; for a Group ID or Object ID, also asks the runner to
    /// end the subscription with PUBLISH_DONE INTERNAL_ERROR.
    fn refuse(&self, field: UnencodableObject, group_id: u64, object_id: Option<u64>) -> Refusal {
        let (track_namespace, track_name) =
            (&self.track_key.track_namespace, &self.track_key.track_name);
        match field {
            UnencodableObject::ExtensionHeaders { .. } => {
                tracing::warn!(
                    session_id = %self.session_id, request_id = self.request_id,
                    %track_namespace, %track_name, group_id, object_id, error = %field,
                    "object skipped: the subscriber's draft cannot carry its extension headers"
                );
                Refusal::Object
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
                // A failed send means an earlier refusal already queued the end, or the runner is gone.
                let _ = self
                    .subscription_end_sender
                    .try_send(PublishDoneReason::unencodable_object());
                Refusal::Stream
            }
        }
    }

    /// `refuse`, then resets `sender` with INTERNAL_ERROR.
    async fn refuse_and_reset(
        &self,
        field: UnencodableObject,
        group_id: u64,
        object_id: Option<u64>,
        sender: Option<Box<dyn DataSender>>,
        delivery_stats: &DeliveryStats,
    ) -> Refusal {
        let refusal = self.refuse(field, group_id, object_id);
        if let Some(sender) = sender {
            GroupSender::reset(sender, delivery_stats, DataStreamResetCode::InternalError).await;
        }
        refusal
    }
}

/// Where a send task reads its subgroup from: the cache, while the
/// subscription forwards and its range holds the group.
struct SubgroupSource {
    key: SubgroupKey,
    generation: usize,
    cache: Arc<TrackCache>,
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    /// `DeliveryControl::resumes` the task last delivered under.
    resumes: u64,
    schedule_over_receiver: watch::Receiver<bool>,
    /// `None` for a datagram task, which opens no stream.
    position: Option<GroupPosition>,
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
    /// The Subscriber Priority (draft-14 §7.1) or the group's position in the
    /// subscription changed while the subgroup's stream is open.
    Reprioritized,
}

/// What `control` does to a subgroup of `group_id` whose task last delivered
/// under `resumes` and has a stream open with `stream_priority`.
fn interruption(
    control: &DeliveryControl,
    group_id: u64,
    resumes: u64,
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

/// Never resolves when either argument is `None`.
async fn position_moved(
    position: Option<&mut GroupPosition>,
    priority: Option<moqt::object::StreamPriority>,
) {
    match (position, priority) {
        (Some(position), Some(priority)) => position.moved_from(priority.group_position).await,
        _ => std::future::pending().await,
    }
}

impl SubgroupSource {
    /// The instant after which an object received at `received_at` is not sent
    /// (draft-14 §9.2.1.2); `None` without a DELIVERY TIMEOUT.
    fn delivery_deadline(&self, received_at: Instant) -> Option<Instant> {
        let timeout = self.delivery_control_receiver.borrow().delivery_timeout?;
        Some(received_at + timeout)
    }

    /// `stream_priority` is `None` while the task has no stream open for the
    /// subgroup.
    async fn next(
        &mut self,
        from: ObjectCursor,
        stream_priority: Option<moqt::object::StreamPriority>,
    ) -> SubgroupNext {
        let group_id = self.key.group_id();
        let resumes = self.resumes;
        let moved = position_moved(self.position.as_mut(), stream_priority);
        let stream_priority = stream_priority.map(|priority| priority.subscriber_priority);
        let receiver = &mut self.delivery_control_receiver;
        let interrupted = async {
            let of = |control: &DeliveryControl| {
                interruption(control, group_id, resumes, stream_priority)
            };
            let interruption = receiver
                .wait_for(|control| of(control).is_some())
                .await
                .ok()
                .and_then(|control| of(&control));
            match interruption {
                Some(interruption) => interruption,
                // Without its registration neither the range nor the priority can change.
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            interruption = interrupted => interruption,
            () = moved => SubgroupNext::Reprioritized,
            next = self.cache.next_subgroup_object_or_wait(self.key, self.generation, from) => {
                match next {
                    // `interrupted` read the control before this branch found the
                    // object, so an update made in between still applies to it.
                    Ok(next) => interruption(
                        &self.delivery_control_receiver.borrow(),
                        group_id,
                        resumes,
                        stream_priority,
                    )
                    .unwrap_or(SubgroupNext::Cache(next)),
                    Err(TrackMalformed) => SubgroupNext::Malformed,
                }
            }
        }
    }

    /// Waits until an update releases the subgroup and returns where to
    /// continue: `unsent`, or past the Largest Object at that update if
    /// later (`DeliveryControl::resume_object_id`). `None` when nothing is
    /// left to send: the subgroup ended while held, `unsent` is past the
    /// group, its group lies past the End Group or at or before that Largest
    /// Object, the registration is gone, or the scheduler has returned (no
    /// update can release it then, and the runner sends PUBLISH_DONE only
    /// after every task ends).
    async fn held(&mut self, unsent: ObjectCursor) -> Option<ObjectCursor> {
        let group_id = self.key.group_id();
        let releases = |control: &DeliveryControl| {
            control.is_past_end(group_id) || (control.forward && control.contains_group(group_id))
        };
        let (key, generation, cache) = (self.key, self.generation, self.cache.clone());
        let subgroup_ended = async move {
            let mut cursor = unsent;
            loop {
                let object_id = match cache
                    .next_subgroup_object_or_wait(key, generation, cursor)
                    .await
                {
                    Ok(NextObject::Object(object)) => object.object.location.object_id,
                    Ok(NextObject::Partial(partial)) => partial.object.location.object_id,
                    _ => break,
                };
                cursor = ObjectCursor::after(object_id);
            }
        };
        let schedule_over = self.schedule_over_receiver.wait_for(|over| *over);
        let released = self.delivery_control_receiver.wait_for(releases);
        let released = tokio::select! {
            biased;
            released = released => Some(*released.ok()?),
            () = subgroup_ended => None,
            _ = schedule_over => None,
        };
        // `released` read the control before the branch that ended the wait, so
        // an update made in between still releases the subgroup.
        let control =
            released.or_else(|| Some(*self.delivery_control_receiver.borrow()).filter(releases))?;
        if control.is_past_end(group_id) {
            return None;
        }
        self.resumes = control.resumes;
        control
            .resume_object_id(group_id, unsent)
            .map(ObjectCursor::At)
    }
}

struct StreamSendTask {
    source: SubgroupSource,
    object_id: ObjectCursor,
    factory: SharedStreamSenderFactory,
    preemptible_streams: Arc<PreemptibleStreams>,
    /// `Some` while a stream is open and its subscription has a DELIVERY TIMEOUT.
    preemptible: Option<PreemptibleStream>,
    delivery_stats: Arc<DeliveryStats>,
    unencodable: Unencodable,
}

impl StreamSendTask {
    /// The priority of a stream opened now, with the subscription's current
    /// Subscriber Priority and the group's current position.
    fn stream_priority(
        &self,
        publisher_priority: u8,
        subgroup_id: u64,
    ) -> moqt::object::StreamPriority {
        moqt::object::StreamPriority {
            subscriber_priority: self
                .source
                .delivery_control_receiver
                .borrow()
                .subscriber_priority,
            publisher_priority,
            group_position: self
                .source
                .position
                .as_ref()
                .map_or(0, GroupPosition::current),
            subgroup_id,
        }
    }
}

impl GroupSender {
    pub(crate) fn new(
        track_key: TrackKey,
        cache: Arc<TrackCache>,
        downstream: Downstream,
        receiver: mpsc::Receiver<GroupSendTask>,
        delivery_stats: Arc<DeliveryStats>,
        delivery_control_receiver: watch::Receiver<DeliveryControl>,
        subscription_end_sender: mpsc::Sender<PublishDoneReason>,
    ) -> Self {
        Self {
            group_positions: GroupPositions::new(downstream.subscription.group_order()),
            unencodable: Unencodable {
                track_key: track_key.clone(),
                session_id: downstream.session_id,
                request_id: downstream.subscription.request_id(),
                subscription_end_sender,
            },
            track_key,
            cache,
            downstream,
            receiver,
            delivery_stats,
            delivery_control_receiver,
            schedule_over_sender: watch::channel(false).0,
        }
    }

    fn source(&self, task: &GroupSendTask, position: Option<GroupPosition>) -> SubgroupSource {
        SubgroupSource {
            key: task.key,
            generation: task.generation,
            cache: self.cache.clone(),
            delivery_control_receiver: self.delivery_control_receiver.clone(),
            resumes: task.resumes,
            schedule_over_receiver: self.schedule_over_sender.subscribe(),
            position,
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
        let keeps_one_preference = !self.downstream.publisher.mixes_forwarding_preferences();
        let mut single_preference: Option<SinglePreference> = None;

        loop {
            tokio::select! {
                task = self.receiver.recv(),
                    if !*self.schedule_over_sender.borrow() && joinset.len() < MAX_CONCURRENT_SEND_TASKS => {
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
                    match (task.key, as_datagram) {
                        (SubgroupKey::Stream { group_id, subgroup_id }, false) => {
                            let factory = self.stream_factory(&mut stream_factory);
                            let position = self.group_positions.enter(group_id);
                            let span = tracing::debug_span!(
                                "relay.dataplane.egress.stream",
                                track_namespace = %self.track_key.track_namespace, track_name = %self.track_key.track_name,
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
                                Self::send_stream_task(
                                    StreamSendTask {
                                        source: self.source(&task, Some(position)),
                                        object_id: task.object_id,
                                        factory,
                                        preemptible_streams: self
                                            .downstream
                                            .preemptible_streams
                                            .clone(),
                                        preemptible: None,
                                        delivery_stats: self.delivery_stats.clone(),
                                        unencodable: self.unencodable.clone(),
                                    },
                                    span.clone(),
                                )
                                .instrument(span)
                                .instrument(Span::current()),
                            );
                        }
                        (SubgroupKey::Datagram { group_id }, false) => {
                            let factory = self.stream_factory(&mut stream_factory);
                            let position = self.group_positions.enter(group_id);
                            joinset.spawn(Self::send_datagrams_on_streams(StreamSendTask {
                                source: self.source(&task, Some(position)),
                                object_id: task.object_id,
                                factory,
                                preemptible_streams: self.downstream.preemptible_streams.clone(),
                                preemptible: None,
                                delivery_stats: self.delivery_stats.clone(),
                                unencodable: self.unencodable.clone(),
                            }));
                        }
                        (_, true) => {
                            let sender = self
                                .downstream
                                .publisher
                                .new_datagram(&self.downstream.subscription);
                            joinset.spawn(Self::send_datagram_task(
                                DatagramSendTask {
                                    track_alias,
                                    source: self.source(&task, None),
                                    object_id: task.object_id,
                                    sender,
                                    delivery_stats: self.delivery_stats.clone(),
                                    unencodable: self.unencodable.clone(),
                                },
                            ));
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

    /// Sends the subgroup on a stream opened at its first object to send,
    /// with the Subscriber Priority of that moment; an update that changes
    /// the priority reaches the open stream before its next object. An
    /// update that holds the subgroup (Forward 0, or the start moved past
    /// its group) resets the stream. Once a later update releases it, the
    /// subgroup continues on a new stream past the Largest Object at that
    /// update: draft-18 §11.4.3 lets the publisher reopen a subgroup after
    /// Forward 0→1, and §10.9.1 serves a start moved back like a new
    /// subscription.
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
        let mut sender: Option<Box<dyn DataSender>> = None;
        let mut stream_priority: Option<moqt::object::StreamPriority> = None;
        let mut last_deadline: Option<Instant> = None;
        loop {
            let next = task.source.next(sent.unsent, stream_priority).await;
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
                SubgroupNext::Cache(NextObject::Finished) => {
                    if let Some(mut sender) = sender {
                        if let Err(error) = sender.close().await {
                            tracing::warn!(?error, "failed to close egress stream sender");
                        }
                        sent.end_reason = "cache_closed";
                        // A closed stream's data stays in the connection's shared send buffer until
                        // it is acknowledged, so the delivery timeout still covers it.
                        if !Self::drained(&mut sender, &mut task, stream_priority, last_deadline)
                            .await
                        {
                            sent.end_reason = Self::timed_out(Some(sender), &task).await;
                        }
                    }
                    return sent;
                }
                SubgroupNext::Cache(NextObject::Aborted) => {
                    // draft-14 §10.4.3: a subgroup that ended upstream without a FIN
                    // may be missing objects, so the downstream stream is reset.
                    if let Some(sender) = sender {
                        Self::reset(
                            sender,
                            &task.delivery_stats,
                            DataStreamResetCode::InternalError,
                        )
                        .await;
                        sent.end_reason = "upstream_aborted";
                    }
                    return sent;
                }
                // The runner terminates the subscription with PUBLISH_DONE; a FIN
                // here would claim the partial subgroup is complete.
                SubgroupNext::Malformed => {
                    sent.end_reason = "malformed_track";
                    return sent;
                }
                SubgroupNext::PastEnd => {
                    if let Some(sender) = sender {
                        Self::reset(sender, &task.delivery_stats, DataStreamResetCode::Cancelled)
                            .await;
                    }
                    sent.end_reason = "left_range";
                    return sent;
                }
                SubgroupNext::Reprioritized => {
                    if let (Some(sender), Some(priority)) =
                        (sender.as_mut(), stream_priority.as_mut())
                    {
                        // A stream that did not take it fails at its next send.
                        Self::reprioritize(&task, sender, priority).await;
                    }
                    continue;
                }
                SubgroupNext::Held => {
                    stream_priority = None;
                    task.preemptible = None;
                    if let Some(sender) = sender.take() {
                        tracing::debug!("subgroup held by an update; resetting egress stream");
                        Self::reset(sender, &task.delivery_stats, DataStreamResetCode::Cancelled)
                            .await;
                    }
                    match task.source.held(sent.unsent).await {
                        Some(object_id) => sent.unsent = object_id,
                        None => {
                            sent.end_reason = "not_resumed";
                            return sent;
                        }
                    }
                    continue;
                }
            };
            if sender.is_none() {
                // The open waits for the subscriber's stream credit, so only the
                // priority is kept across it and the object is read again once the
                // stream is open: holding the object would keep it alive past its
                // cache expiry. Every object of a subgroup has this priority
                // (draft-14 §10.4.2).
                drop(next);
                match Self::open_stream(&task, group_id, subgroup_id, publisher_priority, deadline)
                    .await
                {
                    Ok((opened, priority)) => {
                        sender = Some(opened);
                        stream_priority = Some(priority);
                        task.preemptible = deadline.map(|_| {
                            task.preemptible_streams
                                .register(priority.transport_priority())
                        });
                    }
                    Err(end_reason) => {
                        sent.end_reason = end_reason;
                        return sent;
                    }
                }
                continue;
            }
            let Some(open) = sender.as_mut() else {
                unreachable!("the stream was opened above");
            };
            match next {
                NextObject::Object(object) => match object.load().await {
                    Ok(loaded) => {
                        tracing::debug!(object_id, "egress sending subgroup object");
                        let written = unless_preempted(
                            &mut task.preemptible,
                            within(deadline, open.send_object(SubgroupPart::Object(loaded))),
                        )
                        .await;
                        match written {
                            Some(Ok(())) => {}
                            Some(Err(error)) => {
                                match Self::object_send_failed(
                                    &task,
                                    &mut sender,
                                    &error,
                                    object_id,
                                )
                                .await
                                {
                                    Some(end_reason) => {
                                        sent.end_reason = end_reason;
                                        return sent;
                                    }
                                    None => {
                                        stream_priority = None;
                                        sent.unsent = ObjectCursor::after(object_id);
                                        continue;
                                    }
                                }
                            }
                            None => {
                                sent.end_reason = Self::timed_out(sender, &task).await;
                                return sent;
                            }
                        }
                        task.delivery_stats
                            .record_object_sent(object.payload_len(), object.received_at);
                        sent.object_count += 1;
                    }
                    // Its payload could not be read: skipped, as an expired object is.
                    Err(error) => {
                        tracing::debug!(object_id, ?error, "skipping unloadable object")
                    }
                },
                NextObject::Partial(partial) => {
                    tracing::debug!(object_id, "egress forwarding an arriving subgroup object");
                    let Some(forwarded) = unless_preempted(
                        &mut task.preemptible,
                        within(deadline, forward_partial(open.as_mut(), &partial)),
                    )
                    .await
                    else {
                        sent.end_reason = Self::timed_out(sender, &task).await;
                        return sent;
                    };
                    match forwarded {
                        Ok(()) => {
                            task.delivery_stats
                                .record_object_sent(partial.payload_len, partial.received_at);
                            sent.object_count += 1;
                        }
                        // draft-14 §10.4.3: the upstream stream ended inside the
                        // payload, so the downstream stream is reset.
                        Err(PartialForwardFailure::Aborted) => {
                            if let Some(sender) = sender {
                                Self::reset(
                                    sender,
                                    &task.delivery_stats,
                                    DataStreamResetCode::InternalError,
                                )
                                .await;
                            }
                            sent.end_reason = "upstream_aborted";
                            return sent;
                        }
                        Err(PartialForwardFailure::SendFailed(error)) => {
                            match Self::object_send_failed(&task, &mut sender, &error, object_id)
                                .await
                            {
                                Some(end_reason) => {
                                    sent.end_reason = end_reason;
                                    return sent;
                                }
                                None => {
                                    stream_priority = None;
                                    sent.unsent = ObjectCursor::after(object_id);
                                    continue;
                                }
                            }
                        }
                    }
                }
                NextObject::Finished | NextObject::Aborted => {
                    unreachable!("only objects reach this point")
                }
            }
            last_deadline = deadline;
            sent.unsent = ObjectCursor::after(object_id);
        }
    }

    /// The end reason of the subgroup after sending `object_id` failed, or
    /// `None` when the subscriber's draft cannot carry only that object: the
    /// stream is then reset and gone, and the rest of the subgroup goes on a
    /// new one (draft-14 §10.4.2 forbids skipping an object on the same stream).
    async fn object_send_failed(
        task: &StreamSendTask,
        sender: &mut Option<Box<dyn DataSender>>,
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
        match task
            .unencodable
            .refuse_and_reset(
                field,
                group_id,
                Some(object_id),
                sender.take(),
                &task.delivery_stats,
            )
            .await
        {
            Refusal::Object => None,
            Refusal::Stream => Some("unencodable_object"),
        }
    }

    /// Waits until the transport acknowledges every byte of the closed stream,
    /// re-ranking it as its group's position moves, since its unacknowledged data
    /// still competes for sending. False if `deadline` passes first.
    async fn drained(
        sender: &mut Box<dyn DataSender>,
        task: &mut StreamSendTask,
        mut priority: Option<moqt::object::StreamPriority>,
        deadline: Option<Instant>,
    ) -> bool {
        loop {
            {
                let moved = position_moved(task.source.position.as_mut(), priority);
                tokio::select! {
                    biased;
                    () = sender.acknowledged() => return true,
                    () = async {
                        match deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    } => return false,
                    () = preempted(task.preemptible.as_mut()) => return false,
                    () = moved => {}
                }
            }
            if let Some(priority) = priority.as_mut() {
                Self::reprioritize(task, sender, priority).await;
            }
        }
    }

    async fn reprioritize(
        task: &StreamSendTask,
        sender: &mut Box<dyn DataSender>,
        priority: &mut moqt::object::StreamPriority,
    ) {
        *priority = task.stream_priority(priority.publisher_priority, priority.subgroup_id);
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
    async fn timed_out(sender: Option<Box<dyn DataSender>>, task: &StreamSendTask) -> &'static str {
        if let Some(sender) = sender {
            Self::reset(
                sender,
                &task.delivery_stats,
                DataStreamResetCode::DeliveryTimeout,
            )
            .await;
        }
        "delivery_timeout"
    }

    /// Opens the downstream stream and sends the SUBGROUP_HEADER of its first
    /// object, which carries `publisher_priority`. Fails with the end reason
    /// of the subgroup.
    async fn open_stream(
        task: &StreamSendTask,
        group_id: u64,
        subgroup_id: u64,
        publisher_priority: u8,
        deadline: Option<Instant>,
    ) -> Result<(Box<dyn DataSender>, moqt::object::StreamPriority), &'static str> {
        let priority = task.stream_priority(publisher_priority, subgroup_id);
        tracing::debug!(
            group_position = priority.group_position,
            transport_priority = priority.transport_priority(),
            "opening egress uni stream"
        );
        let credit_deadline = Instant::now() + STREAM_CREDIT_TIMEOUT;
        let delivery_deadline = deadline.filter(|&deadline| deadline < credit_deadline);
        let mut open = std::pin::pin!(task.factory.next(priority));
        let mut first_poll = true;
        // An open that cannot complete at once waits for stream credit, which
        // the lowest-priority preemptible stream below it gives up.
        let open = std::future::poll_fn(|cx| {
            let polled = open.as_mut().poll(cx);
            if polled.is_pending()
                && std::mem::take(&mut first_poll)
                && task
                    .preemptible_streams
                    .preempt_below(priority.transport_priority())
            {
                tracing::debug!("preempting a lower-priority stream for its stream credit");
            }
            polled
        });
        let pending_open = task.delivery_stats.begin_open();
        let opened = within(Some(delivery_deadline.unwrap_or(credit_deadline)), open).await;
        if opened.is_some() {
            pending_open.completed();
        }
        let mut sender = match opened {
            Some(Ok(sender)) => sender,
            Some(Err(e)) => {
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
                // A failed send means an earlier end is queued, or the runner is gone.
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

        let start = moqt::object::SubgroupStart {
            group_id,
            subgroup_id,
            publisher_priority,
            ends_group: false,
        };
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
        Ok((sender, priority))
    }

    async fn reset(
        mut sender: Box<dyn DataSender>,
        delivery_stats: &DeliveryStats,
        code: DataStreamResetCode,
    ) {
        delivery_stats.record_stream_reset();
        if let Err(error) = sender.reset(code).await {
            tracing::warn!(?error, "failed to reset egress stream sender");
        }
    }

    /// Sends each object of a datagram group alone on a subgroup stream in
    /// the range reserved for converted datagrams, apart from every real
    /// subgroup of the group (see `CONVERTED_DATAGRAM_SUBGROUPS`). An Object
    /// ID past the range is dropped.
    async fn send_datagrams_on_streams(mut task: StreamSendTask) {
        let group_id = task.source.key.group_id();
        let mut cursor = task.object_id;
        loop {
            let object = match task.source.next(cursor, None).await {
                SubgroupNext::Cache(NextObject::Object(object)) => object,
                // Each object's stream is closed once it is sent, so a hold
                // has no stream to reset.
                SubgroupNext::Held => match task.source.held(cursor).await {
                    Some(object_id) => {
                        cursor = object_id;
                        continue;
                    }
                    None => return,
                },
                _ => return,
            };
            let object_id = object.object.location.object_id;
            cursor = ObjectCursor::after(object_id);
            let Some(subgroup_id) = converted_datagram_subgroup(object_id) else {
                tracing::debug!(
                    object_id,
                    "dropping a datagram past the converted subgroups"
                );
                continue;
            };
            let mut loaded = match object.load().await {
                Ok(loaded) => loaded,
                Err(error) => {
                    tracing::debug!(object_id, ?error, "skipping unloadable object");
                    continue;
                }
            };
            loaded.forwarding = ForwardingPreference::Subgroup { subgroup_id };
            let priority = task.stream_priority(loaded.publisher_priority, subgroup_id);
            let pending_open = task.delivery_stats.begin_open();
            let opened = task.factory.next(priority).await;
            pending_open.completed();
            let mut sender = match opened {
                Ok(sender) => sender,
                Err(error) => {
                    tracing::error!(?error, "failed to open stream sender");
                    return;
                }
            };
            task.delivery_stats.record_stream_opened();
            let start = moqt::object::SubgroupStart {
                group_id,
                subgroup_id,
                publisher_priority: loaded.publisher_priority,
                ends_group: loaded.ends_group,
            };
            loaded.ends_group = false;
            tracing::debug!(
                group_id,
                object_id,
                "egress sending datagram object on a stream"
            );
            let sent = async {
                sender.send_object(SubgroupPart::Header(start)).await?;
                sender.send_object(SubgroupPart::Object(loaded)).await?;
                sender.close().await
            };
            if let Err(error) = sent.await {
                let Some(field) = UnencodableObject::in_chain(&error) else {
                    tracing::error!(
                        ?error,
                        object_id,
                        "failed to send datagram object on a stream"
                    );
                    return;
                };
                let refusal = task
                    .unencodable
                    .refuse_and_reset(
                        field,
                        group_id,
                        Some(object_id),
                        Some(sender),
                        &task.delivery_stats,
                    )
                    .await;
                if refusal == Refusal::Stream {
                    return;
                }
            }
            task.delivery_stats
                .record_object_sent(object.payload_len(), object.received_at);
        }
    }

    async fn send_datagram_task(task: DatagramSendTask) {
        let DatagramSendTask {
            track_alias,
            mut source,
            object_id,
            mut sender,
            delivery_stats,
            unencodable,
        } = task;
        let mut cursor = object_id;
        loop {
            let object = match source.next(cursor, None).await {
                SubgroupNext::Cache(NextObject::Object(object)) => object,
                SubgroupNext::Held => match source.held(cursor).await {
                    Some(object_id) => {
                        cursor = object_id;
                        continue;
                    }
                    None => return,
                },
                _ => return,
            };
            let object_id = object.object.location.object_id;
            cursor = ObjectCursor::after(object_id);
            let mut loaded = match object.load().await {
                Ok(loaded) => loaded,
                Err(error) => {
                    tracing::debug!(object_id, ?error, "skipping unloadable object");
                    continue;
                }
            };
            loaded.forwarding = ForwardingPreference::Datagram;
            tracing::debug!(
                track_alias,
                group_id = source.key.group_id(),
                object_id,
                "egress sending datagram object"
            );
            match sender.send(loaded).await {
                Ok(DatagramDelivery::TooLarge) => delivery_stats.record_datagram_dropped(),
                Ok(_) => {
                    delivery_stats.record_object_sent(object.payload_len(), object.received_at)
                }
                Err(error) => {
                    let Some(field) = UnencodableObject::in_chain(&error) else {
                        send_failure_reason(&error, Some(object_id), "send_datagram_failed");
                        return;
                    };
                    let group_id = source.key.group_id();
                    if unencodable.refuse(field, group_id, Some(object_id)) == Refusal::Stream {
                        return;
                    }
                }
            }
        }
    }
}

struct DatagramSendTask {
    track_alias: u64,
    source: SubgroupSource,
    object_id: ObjectCursor,
    sender: Box<dyn DatagramSender>,
    delivery_stats: Arc<DeliveryStats>,
    unencodable: Unencodable,
}

/// What a stream task sent, and why it ended.
struct SentSubgroup {
    object_count: u64,
    end_reason: &'static str,
    unsent: ObjectCursor,
}

pub(super) fn subscriber_left_reason(error: &anyhow::Error) -> Option<&'static str> {
    match TransportSendError::in_chain(error)? {
        TransportSendError::Stopped { .. } => Some("peer_stopped"),
        error if is_session_closed(error) => Some("connection_lost"),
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

enum PartialForwardFailure {
    /// The upstream stream ended inside the payload.
    Aborted,
    SendFailed(anyhow::Error),
}

/// The output of `work`, or `None` when a higher-priority open preempts the
/// stream first; a preempted stream is reset as one past its delivery timeout.
async fn unless_preempted<T>(
    preemptible: &mut Option<PreemptibleStream>,
    work: impl Future<Output = Option<T>>,
) -> Option<T> {
    tokio::select! {
        biased;
        output = work => output,
        () = preempted(preemptible.as_mut()) => None,
    }
}

async fn preempted(preemptible: Option<&mut PreemptibleStream>) {
    match preemptible {
        Some(preemptible) => {
            preemptible.preempted().await;
            tracing::debug!("a higher-priority open preempted the egress stream");
        }
        None => std::future::pending().await,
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

/// Sends `partial` up to its payload, then each payload piece as it arrives.
async fn forward_partial(
    sender: &mut dyn DataSender,
    partial: &PartialObject,
) -> Result<(), PartialForwardFailure> {
    sender
        .send_object(SubgroupPart::ObjectStart {
            object: partial.object.clone(),
            payload_len: partial.payload_len,
        })
        .await
        .map_err(PartialForwardFailure::SendFailed)?;
    let mut progress_receiver = partial.subscribe();
    let (mut sent_pieces, mut sent_bytes) = (0, 0);
    loop {
        // The writer sets `end` after its last piece, so one borrow sees
        // every piece of an ended object.
        let (pieces, end) = {
            let progress = progress_receiver
                .wait_for(|progress| progress.pieces.len() > sent_pieces || progress.end.is_some())
                .await
                .map_err(|_| PartialForwardFailure::Aborted)?;
            (progress.pieces[sent_pieces..].to_vec(), progress.end)
        };
        for data in pieces {
            sent_pieces += 1;
            sent_bytes += data.len();
            let last = sent_bytes == partial.payload_len;
            sender
                .send_object(SubgroupPart::Payload { data, last })
                .await
                .map_err(PartialForwardFailure::SendFailed)?;
        }
        match end {
            None => {}
            Some(PartialEnd::Complete) => return Ok(()),
            Some(PartialEnd::Aborted) => return Err(PartialForwardFailure::Aborted),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use anyhow::Context;
    use moqt::TransportSendError;
    use tokio::sync::{mpsc, watch};

    use super::{
        Downstream, GroupSendTask, GroupSender, MAX_CONCURRENT_SEND_TASKS, PreemptibleStreams,
        STREAM_CREDIT_TIMEOUT, send_failure_reason,
    };
    use crate::modules::test_support::ns;
    use crate::modules::{
        data_plane::cache::track_cache::TrackCache,
        domain::{
            delivery_control::DeliveryControl, object_cursor::ObjectCursor,
            publish_done_reason::PublishDoneReason, track_key::TrackKey,
        },
        test_support::{
            directory_fixtures::delivery_control,
            mock_session::wait_until,
            relay_harness::{
                MockPublisher, MockPublisherObservers, Sent,
                fixtures::{
                    cached_object::{next_subgroup_object, open_group, stream_key},
                    subscription::make_subscription,
                },
            },
            within,
        },
    };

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
        let (task_sender, task_receiver) = mpsc::channel(1);
        let group_sender = GroupSender::new(
            TrackKey::new(ns("ns"), "track"),
            cache.clone(),
            Downstream {
                session_id: 2,
                publisher: Arc::new(publisher),
                preemptible_streams,
                subscription: make_subscription(moqt::subscribe::FilterType::LargestObject),
            },
            task_receiver,
            Arc::default(),
            watch::channel(control).1,
            subscription_end_sender,
        );
        tokio::spawn(group_sender.run());
        task_sender
    }

    fn send_task(group_id: u64) -> GroupSendTask {
        GroupSendTask {
            key: stream_key(group_id),
            generation: 0,
            object_id: ObjectCursor::At(0),
            resumes: 0,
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
        let long_timeout = delivery_control(true)
            .with_delivery_timeout(Some(2 * STREAM_CREDIT_TIMEOUT.as_millis() as u64));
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

    #[tokio::test]
    async fn a_higher_priority_open_without_stream_credit_resets_a_lower_priority_stream() {
        // Arrange: a low-priority subscription with a DELIVERY TIMEOUT holds a stream it cannot write
        let preemptible_streams = Arc::new(PreemptibleStreams::default());
        let low_cache = Arc::new(TrackCache::new());
        let _low_group = open_group(&low_cache, 0, &[0, 1]);
        let (low_publisher, mut low_observers) = MockPublisher::channel();
        let mut low_control = delivery_control(true).with_delivery_timeout(Some(60_000));
        low_control.subscriber_priority = 200;
        let low_tasks = run_group_sender_on(
            &low_cache,
            low_publisher.stalling_writes(),
            low_control,
            mpsc::channel(1).0,
            preemptible_streams.clone(),
        );
        low_tasks.send(send_task(0)).await.unwrap();
        let header = within(low_observers.sent.recv()).await;
        assert!(matches!(
            header,
            Some(Sent::Object(moqt::object::SubgroupPart::Header(_)))
        ));
        let high_cache = Arc::new(TrackCache::new());
        let _high_group = open_group(&high_cache, 0, &[0]);
        let (high_publisher, _high_observers) = MockPublisher::channel();
        let mut high_control = delivery_control(true);
        high_control.subscriber_priority = 64;
        let high_tasks = run_group_sender_on(
            &high_cache,
            high_publisher.stalling_stream_opens(),
            high_control,
            mpsc::channel(1).0,
            preemptible_streams,
        );

        // Act
        high_tasks.send(send_task(0)).await.unwrap();

        // Assert
        let reset = within(next_end(&mut low_observers.sent)).await;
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

    const DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);

    fn delivery_control_with_timeout() -> DeliveryControl {
        delivery_control(true).with_delivery_timeout(Some(DELIVERY_TIMEOUT.as_millis() as u64))
    }

    /// The next close or reset of the subscriber's streams, skipping the header
    /// and objects sent before it.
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
        let stopped = send_error(TransportSendError::Stopped { code: 0 });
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
