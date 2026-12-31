use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::sync::{mpsc, watch};

use crate::modules::extensions::mutex::lock_ignoring_poison;
#[cfg(test)]
use crate::modules::test_support::pending_fetch_steps::PendingFetchSteps;
use crate::{
    RequestFailure, SessionEvent, TrackNamespace,
    modules::{
        executor,
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::parameters::location::Location,
            },
            data_plane::stream::{
                fetch_data_receiver::FetchDataReceiver, open_subgroups::OpenSubgroups,
                stream_open_queue::StreamOpenQueue, unacknowledged_streams::UnacknowledgedStreams,
            },
            domains::{group_cutover::GroupCutover, session_events::SessionEventSender},
            runtime::{
                dispatch::incoming_object::{
                    IncomingObject, IncomingObjectSendError, IncomingObjectSender,
                },
                tasks::publish_done_expiry_task::PublishDoneExpiry,
            },
            version::{ControlChannel, OutgoingRequest, PendingResponse, RequestIdReservation},
        },
        transport::transport_connection::{
            BoxedConnection, BoxedReceiveStream, BoxedSendStream, TransportClose,
        },
    },
};

/// draft-14 §10.3, §10.4.2: the objects of an unknown track alias are
/// buffered for a brief period, until SUBSCRIBE_OK or an accepted PUBLISH
/// establishes the alias. §10.1: a cancelled subscription's alias discards
/// late objects for the same period; after it, they are buffered as unknown.
const UNKNOWN_TRACK_ALIAS_PERIOD: Duration = Duration::from_secs(10);
const MAX_PENDING_OBJECTS_PER_TRACK_ALIAS: usize = 256;
const MAX_PENDING_OBJECTS: usize = 1024;
const TRANSPORT_CLOSE_WAIT: Duration = Duration::from_secs(1);
const STREAM_LIMIT_WARNING_DELAY: Duration = Duration::from_secs(1);
mod logical_ids;

use logical_ids::ConnectionIds;
pub(crate) use logical_ids::{
    Lineage, LogicalRequestId, LogicalTrackAlias, RequestRef, WireRequestId, WireTrackAlias,
};

/// One transport connection of a session and the state draft-14 scopes to
/// it: the control stream and its request ids (§9.1) with their logical ids,
/// whether the peer sent GOAWAY (§9.4), the objects arriving per track alias
/// and the FETCH streams arriving per request id.
pub(crate) struct Connection {
    pub(crate) transport: BoxedConnection,
    pub(crate) control: ControlChannel,
    pub(crate) generation: u64,
    pub(crate) event_sender: SessionEventSender,
    is_server: bool,
    go_away_received: AtomicBool,
    closed_locally: AtomicBool,
    /// Read by `DisconnectWatchTask`, which reports the violation.
    pub(crate) closed_for_violation: AtomicBool,
    /// Its wire request ids and track aliases as the session's logical ids.
    ids: std::sync::Mutex<ConnectionIds>,
    /// The requests the peer sent here that this side is serving, by logical
    /// id and kind. A session that follows GOAWAY keeps a previous connection
    /// open while it serves a SUBSCRIBE or FETCH or writes an outgoing
    /// PUBLISH_DONE; an accepted incoming PUBLISH is kept only to report it
    /// when the connection ends. A failed attempt or retired connection
    /// reports the remaining ones as ended.
    served: std::sync::Mutex<Served>,
    /// The wire ids of this side's subscriptions here that ended: the peer
    /// sent PUBLISH_DONE or this side sent UNSUBSCRIBE. Kept for the
    /// connection's lifetime.
    ended_subscriptions: watch::Sender<HashSet<WireRequestId>>,
    /// The namespaces announced to the application on this connection and not
    /// since withdrawn through it.
    announced_namespaces: std::sync::Mutex<HashSet<TrackNamespace>>,
    pub(crate) object_sinks: tokio::sync::Mutex<ObjectSinks>,
    pub(crate) fetch_notification_map:
        std::sync::Mutex<HashMap<WireRequestId, mpsc::UnboundedSender<FetchDataReceiver>>>,
    /// `fetch_notifier::notify` reaches no session, so its stop is here.
    #[cfg(test)]
    pub(crate) pending_fetch_steps: PendingFetchSteps,
    pub(crate) unacknowledged_streams: UnacknowledgedStreams,
    stream_opens: StreamOpenQueue<anyhow::Result<BoxedSendStream>>,
}

enum ObjectSink {
    Buffer {
        objects: VecDeque<IncomingObject>,
        created_at: Duration,
    },
    Receiver(SinkReceiver),
    Cancelled {
        created_at: Duration,
    },
}

/// A request the peer sent here that this side is serving or accepted; its
/// kind selects the terminal event a failed attempt or retired connection
/// reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServedRequest {
    Subscribe,
    Publish,
    Fetch,
    /// This side's own PUBLISH whose PUBLISH_DONE is being written.
    OutgoingPublish,
}

#[derive(Default)]
struct Served {
    requests: HashMap<LogicalRequestId, ServedRequest>,
    done_before_served: HashSet<LogicalRequestId>,
}

pub(crate) struct SinkReceiver {
    pub(crate) request_id: WireRequestId,
    pub(crate) sender: IncomingObjectSender,
    /// The track alias the application knows; set on every stream it gets.
    pub(crate) logical_alias: LogicalTrackAlias,
    /// The newest group handed to the application, where a cutover starts.
    pub(crate) newest_group: Option<u64>,
    pub(crate) cutover: Option<SinkCutover>,
    pub(crate) open_subgroups: OpenSubgroups,
    pub(crate) default_publisher_priority: u8,
    pub(crate) arrived_streams: watch::Sender<u64>,
}

pub(crate) struct CutoverStart {
    /// The track alias the application knows.
    pub(crate) logical_alias: LogicalTrackAlias,
    pub(crate) sender: IncomingObjectSender,
    pub(crate) shared: Arc<std::sync::Mutex<GroupCutover>>,
}

pub(crate) struct SinkCutover {
    pub(crate) shared: Arc<std::sync::Mutex<GroupCutover>>,
    pub(crate) previous: bool,
}

fn group_of(object: &IncomingObject) -> u64 {
    match object {
        IncomingObject::Subgroup(receiver) => receiver.group_id(),
        IncomingObject::Datagram(datagram) => datagram.object.location.group_id,
    }
}

impl SinkCutover {
    fn takes(&self, group_id: u64) -> bool {
        let mut cutover = lock_ignoring_poison(&self.shared);
        if self.previous {
            return cutover.take_previous(group_id);
        }
        cutover.take_current(group_id)
    }
}

impl SinkReceiver {
    /// A sink no object has reached, with the default priority of `request_id`
    /// on `connection`.
    pub(crate) fn new(
        connection: &Connection,
        request_id: WireRequestId,
        sender: IncomingObjectSender,
        logical_alias: LogicalTrackAlias,
        cutover: Option<SinkCutover>,
    ) -> Self {
        Self {
            request_id,
            sender,
            logical_alias,
            newest_group: None,
            cutover,
            open_subgroups: OpenSubgroups::new(),
            default_publisher_priority: connection.control.default_publisher_priority(request_id),
            arrived_streams: watch::Sender::new(0),
        }
    }

    fn deliver(&mut self, mut object: IncomingObject) -> IncomingObjectNotification {
        if let IncomingObject::Subgroup(_) = object {
            self.arrived_streams.send_modify(|count| *count += 1);
        }
        let group_id = group_of(&object);
        if self
            .cutover
            .as_ref()
            .is_some_and(|cutover| !cutover.takes(group_id))
        {
            return IncomingObjectNotification::Discarded;
        }
        self.newest_group = Some(
            self.newest_group
                .map_or(group_id, |newest| newest.max(group_id)),
        );
        if let IncomingObject::Subgroup(receiver) = &mut object {
            receiver.track_alias = self.logical_alias.get();
            receiver.count_in(&self.open_subgroups);
        }
        object.inherit_priority(self.default_publisher_priority);
        match self.sender.send(object) {
            Ok(()) => IncomingObjectNotification::Notified,
            Err(IncomingObjectSendError::Full) => IncomingObjectNotification::ReceiverFull,
            Err(IncomingObjectSendError::Closed) => IncomingObjectNotification::ReceiverClosed,
        }
    }
}

impl ObjectSink {
    fn is_receiver_registered(&self) -> bool {
        matches!(self, ObjectSink::Receiver(_))
    }

    fn created_at(&self) -> Option<Duration> {
        match self {
            ObjectSink::Buffer { created_at, .. } | ObjectSink::Cancelled { created_at } => {
                Some(*created_at)
            }
            ObjectSink::Receiver(_) => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct ObjectSinks {
    sinks: HashMap<WireTrackAlias, ObjectSink>,
    pending_objects: usize,
    expiries: VecDeque<(Duration, WireTrackAlias)>,
    ended: bool,
}

impl ObjectSinks {
    /// Drops every reader's sender, so that the readers end once they have
    /// read what is queued. Buffered objects stay for a receiver installed
    /// later, which reads them and ends.
    fn end(&mut self) {
        self.sinks.retain(|_, sink| !sink.is_receiver_registered());
        self.ended = true;
    }

    fn notify(
        &mut self,
        track_alias: WireTrackAlias,
        incoming_object: IncomingObject,
        now: Duration,
    ) -> IncomingObjectNotification {
        self.remove_expired(now);
        if self.ended {
            return IncomingObjectNotification::Discarded;
        }
        match self.sinks.entry(track_alias) {
            Entry::Vacant(_) if self.pending_objects >= MAX_PENDING_OBJECTS => {
                IncomingObjectNotification::BufferFull
            }
            Entry::Vacant(entry) => {
                entry.insert(ObjectSink::Buffer {
                    objects: VecDeque::from([incoming_object]),
                    created_at: now,
                });
                self.pending_objects += 1;
                self.expiries.push_back((now, track_alias));
                IncomingObjectNotification::Buffered {
                    pending_objects: 1,
                    dropped_oldest: false,
                }
            }
            Entry::Occupied(mut entry) => match entry.get_mut() {
                ObjectSink::Receiver(receiver) => receiver.deliver(incoming_object),
                ObjectSink::Buffer { objects, .. } => {
                    let dropped_oldest = objects.len() >= MAX_PENDING_OBJECTS_PER_TRACK_ALIAS;
                    if dropped_oldest {
                        objects.pop_front();
                    } else if self.pending_objects >= MAX_PENDING_OBJECTS {
                        return IncomingObjectNotification::BufferFull;
                    } else {
                        self.pending_objects += 1;
                    }
                    objects.push_back(incoming_object);
                    IncomingObjectNotification::Buffered {
                        pending_objects: objects.len(),
                        dropped_oldest,
                    }
                }
                ObjectSink::Cancelled { .. } => IncomingObjectNotification::Discarded,
            },
        }
    }

    fn install(
        &mut self,
        track_alias: WireTrackAlias,
        mut receiver: SinkReceiver,
        now: Duration,
    ) -> Result<(), TerminationErrorCode> {
        self.remove_expired(now);
        if self
            .sinks
            .get(&track_alias)
            .is_some_and(ObjectSink::is_receiver_registered)
        {
            return Err(TerminationErrorCode::DuplicateTrackAlias);
        }
        if let Some(ObjectSink::Buffer { objects, .. }) = self.sinks.remove(&track_alias) {
            self.pending_objects -= objects.len();
            for incoming_object in objects {
                receiver.deliver(incoming_object);
            }
        }
        // Dropping the receiver after the end ends its reader: a SUBSCRIBE_OK
        // can be handled just as the session ends.
        if !self.ended {
            self.sinks
                .insert(track_alias, ObjectSink::Receiver(receiver));
        }
        Ok(())
    }

    fn remove_expired(&mut self, now: Duration) {
        while let Some(&(created_at, track_alias)) = self.expiries.front()
            && created_at + UNKNOWN_TRACK_ALIAS_PERIOD <= now
        {
            self.expiries.pop_front();
            if let Entry::Occupied(entry) = self.sinks.entry(track_alias)
                && entry.get().created_at() == Some(created_at)
            {
                let removed = entry.remove();
                self.release(removed);
            }
        }
    }

    fn receiver_mut(
        &mut self,
        request_id: WireRequestId,
    ) -> Option<(WireTrackAlias, &mut SinkReceiver)> {
        self.sinks
            .iter_mut()
            .find_map(|(track_alias, sink)| match sink {
                ObjectSink::Receiver(receiver) if receiver.request_id == request_id => {
                    Some((*track_alias, receiver))
                }
                _ => None,
            })
    }

    pub(crate) fn cancel_subscription(
        &mut self,
        request_id: WireRequestId,
        now: Duration,
    ) -> Option<LogicalTrackAlias> {
        let (track_alias, receiver) = self.receiver_mut(request_id)?;
        let logical_alias = receiver.logical_alias;
        self.cancel(track_alias, now);
        Some(logical_alias)
    }

    pub(crate) fn cancel_unclaimed(&mut self, track_alias: WireTrackAlias, now: Duration) {
        if !self
            .sinks
            .get(&track_alias)
            .is_some_and(ObjectSink::is_receiver_registered)
        {
            self.cancel(track_alias, now);
        }
    }

    fn cancel(&mut self, track_alias: WireTrackAlias, now: Duration) {
        self.remove_expired(now);
        if let Some(replaced) = self
            .sinks
            .insert(track_alias, ObjectSink::Cancelled { created_at: now })
        {
            self.release(replaced);
        }
        self.expiries.push_back((now, track_alias));
    }

    fn release(&mut self, removed: ObjectSink) {
        if let ObjectSink::Buffer { objects, .. } = removed {
            self.pending_objects -= objects.len();
        }
    }

    /// Starts every period again, for a test that skips time its model does
    /// not have.
    #[cfg(test)]
    pub(crate) fn restart_periods(&mut self, now: Duration) {
        for sink in self.sinks.values_mut() {
            if let ObjectSink::Buffer { created_at, .. } | ObjectSink::Cancelled { created_at } =
                sink
            {
                *created_at = now;
            }
        }
        for (created_at, _) in &mut self.expiries {
            *created_at = now;
        }
    }

    #[cfg(test)]
    pub(crate) fn sink_state(&self, track_alias: u64) -> SinkState {
        match self.sinks.get(&WireTrackAlias::new(track_alias)) {
            None => SinkState::Absent,
            Some(ObjectSink::Buffer { objects, .. }) => SinkState::Buffer(objects.len() as u64),
            Some(ObjectSink::Receiver(receiver)) => {
                SinkState::Receiver(*receiver.arrived_streams.borrow())
            }
            Some(ObjectSink::Cancelled { .. }) => SinkState::Cancelled,
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SinkState {
    Absent,
    Buffer(u64),
    Receiver(u64),
    Cancelled,
}

#[derive(Debug)]
pub(crate) enum IncomingObjectNotification {
    Notified,
    Buffered {
        pending_objects: usize,
        dropped_oldest: bool,
    },
    BufferFull,
    ReceiverFull,
    ReceiverClosed,
    Discarded,
}

impl Connection {
    pub(crate) async fn send_request(
        self: &Arc<Self>,
        reservation: RequestIdReservation<'_>,
        request: OutgoingRequest,
    ) -> Result<PendingResponse, RequestFailure> {
        self.control.send_request(self, reservation, request).await
    }

    pub(crate) fn new(
        transport: BoxedConnection,
        control: ControlChannel,
        is_server: bool,
        lineage: Lineage,
        event_sender: SessionEventSender,
    ) -> Self {
        Self {
            transport,
            control,
            generation: lineage.generation,
            event_sender,
            is_server,
            go_away_received: AtomicBool::new(false),
            closed_locally: AtomicBool::new(false),
            closed_for_violation: AtomicBool::new(false),
            ids: std::sync::Mutex::new(ConnectionIds::new(lineage)),
            served: std::sync::Mutex::default(),
            ended_subscriptions: watch::Sender::default(),
            announced_namespaces: std::sync::Mutex::default(),
            object_sinks: tokio::sync::Mutex::default(),
            fetch_notification_map: std::sync::Mutex::new(HashMap::new()),
            #[cfg(test)]
            pending_fetch_steps: PendingFetchSteps::default(),
            unacknowledged_streams: UnacknowledgedStreams::default(),
            stream_opens: StreamOpenQueue::default(),
        }
    }

    /// The connection as the session holds it. Writes on its control streams
    /// have their deadline from here on.
    // On wasm32 the browser transport is !Send, but the connection is shared
    // with the native build, where its tasks run on a multi-threaded executor.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn shared(self) -> Arc<Self> {
        let connection = Arc::new(self);
        connection
            .control
            .carry_control_messages_of(Arc::downgrade(&connection));
        connection
    }

    pub(crate) fn open_uni(
        self: &Arc<Self>,
        transport_priority: i32,
    ) -> impl Future<Output = anyhow::Result<BoxedSendStream>> + use<> {
        let connection = self.clone();
        self.stream_opens.open(transport_priority, move || {
            let connection = connection.clone();
            Box::pin(async move { connection.transport.open_uni().await })
        })
    }

    pub(crate) async fn open_request_stream(
        &self,
        request_id: WireRequestId,
    ) -> Result<(BoxedSendStream, BoxedReceiveStream), RequestFailure> {
        let mut opening = self.transport.open_bi();
        let opened = match executor::timeout(STREAM_LIMIT_WARNING_DELAY, &mut opening).await {
            Ok(opened) => opened,
            Err(_) => {
                tracing::warn!(
                    request_id = request_id.get(),
                    remote_address = ?self.transport.addresses().remote,
                    "request waits for a stream: the peer's bidirectional stream limit is reached"
                );
                opening.await
            }
        };
        match opened {
            Ok(streams) => Ok(streams),
            Err(_) => Err(self.session_closed().await),
        }
    }

    fn ids(&self) -> std::sync::MutexGuard<'_, ConnectionIds> {
        self.ids.lock().expect("connection ids poisoned")
    }

    /// `ControlChannel::reserve_request_id`, with the reserved id given its
    /// logical id before the request is written, so the peer's answers to it
    /// translate.
    pub(crate) async fn reserve_request_id(
        &self,
    ) -> Result<RequestIdReservation<'_>, RequestFailure> {
        let reservation = self.control.reserve_request_id().await?;
        self.register_request(reservation.request_id());
        Ok(reservation)
    }

    pub(crate) fn register_request(&self, wire_id: WireRequestId) -> LogicalRequestId {
        self.ids().register_request(wire_id)
    }

    pub(crate) fn logical_request_id(&self, wire_id: WireRequestId) -> LogicalRequestId {
        self.ids().logical_request_id(wire_id)
    }

    pub(crate) fn resolve(&self, request: RequestRef) -> LogicalRequestId {
        match request {
            RequestRef::Wire(wire_id) => self.logical_request_id(wire_id),
            RequestRef::Logical(logical_id) => logical_id,
        }
    }

    pub(crate) fn issued_request_id(&self, logical_id: LogicalRequestId) -> Option<WireRequestId> {
        self.ids().issued_request_id(logical_id)
    }

    /// `None` when the request was never sent on this connection.
    pub(crate) fn wire_request_id(&self, logical_id: LogicalRequestId) -> Option<WireRequestId> {
        self.ids().wire_request_id(logical_id)
    }

    /// Records that the request `logical_id` was sent again here as `wire_id`.
    pub(crate) fn carry(&self, logical_id: LogicalRequestId, wire_id: WireRequestId) {
        self.ids().carry(logical_id, wire_id);
    }

    pub(crate) fn carry_subscription(
        &self,
        logical_id: LogicalRequestId,
        wire_id: WireRequestId,
        start: Option<Location>,
    ) {
        self.ids().carry_subscription(logical_id, wire_id, start);
    }

    pub(crate) fn carried_start(&self, logical_id: LogicalRequestId) -> Option<Option<Location>> {
        self.ids().carried_start(logical_id)
    }

    pub(crate) fn successor(&self) -> Lineage {
        self.ids().successor()
    }

    pub(crate) fn end_subscription(&self, wire_id: WireRequestId) -> bool {
        self.ended_subscriptions
            .send_if_modified(|ended| ended.insert(wire_id))
    }

    pub(crate) fn subscription_ended(&self, wire_id: WireRequestId) -> bool {
        self.ended_subscriptions.borrow().contains(&wire_id)
    }

    /// Returns once `subscription_ended` holds for `wire_id`.
    pub(crate) async fn subscription_end(&self, wire_id: WireRequestId) {
        let mut ended = self.ended_subscriptions.subscribe();
        // The sender is `self`, so the wait cannot fail.
        let _ = ended.wait_for(|ended| ended.contains(&wire_id)).await;
    }

    /// Returns once no receiver is installed for `wire_request_id`.
    pub(crate) async fn receiver_removed(&self, wire_request_id: WireRequestId) {
        if let Some(mut arrived) = self.arrived_streams(wire_request_id).await {
            // The receiver holds the sender, so this fails once it is dropped.
            while arrived.changed().await.is_ok() {}
        }
    }

    pub(crate) fn serve(&self, request_id: LogicalRequestId, request: ServedRequest) {
        let mut served = lock_ignoring_poison(&self.served);
        if !served.done_before_served.contains(&request_id) {
            served.requests.insert(request_id, request);
        }
    }

    pub(crate) fn stop_serving(&self, request_id: LogicalRequestId) {
        lock_ignoring_poison(&self.served)
            .requests
            .remove(&request_id);
    }

    /// The application is told the PUBLISH_DONE of `request_id`: a PUBLISH it
    /// answers only afterwards is not served, so its end is not told again.
    pub(crate) fn publish_done_told(&self, request_id: LogicalRequestId) {
        let mut served = lock_ignoring_poison(&self.served);
        if served.requests.remove(&request_id).is_none() {
            served.done_before_served.insert(request_id);
        }
    }

    pub(crate) fn take_served(&self) -> Vec<(LogicalRequestId, ServedRequest)> {
        lock_ignoring_poison(&self.served)
            .requests
            .drain()
            .collect()
    }

    /// Whether this connection has a request that a session following GOAWAY
    /// keeps it open for. An accepted peer PUBLISH is reported when the
    /// connection ends but does not keep it open.
    pub(crate) fn serves_requests(&self) -> bool {
        lock_ignoring_poison(&self.served)
            .requests
            .values()
            .any(|request| !matches!(request, ServedRequest::Publish))
    }

    #[cfg(test)]
    pub(crate) fn serves(&self, request_id: LogicalRequestId) -> bool {
        lock_ignoring_poison(&self.served)
            .requests
            .contains_key(&request_id)
    }

    /// Applies `event` to the state of this connection, before the application
    /// is told of it. Returns the expiry the caller must schedule, which only a
    /// PUBLISH_DONE leaves.
    #[must_use]
    pub(crate) fn apply_session_event(&self, event: &SessionEvent) -> Option<PublishDoneExpiry> {
        match event {
            SessionEvent::PublishDone(handler) => {
                let request_id = handler.request().wire()?;
                self.end_subscription(request_id);
                return Some(PublishDoneExpiry {
                    request_id,
                    stream_count: handler.stream_count(),
                });
            }
            SessionEvent::PublishNamespace(handler) => {
                lock_ignoring_poison(&self.announced_namespaces)
                    .insert(handler.track_namespace.clone());
            }
            SessionEvent::PublishNamespaceDone(handler) => {
                lock_ignoring_poison(&self.announced_namespaces).remove(&handler.track_namespace);
            }
            _ => {}
        }
        None
    }

    pub(crate) fn announces_namespace(&self, namespace: &TrackNamespace) -> bool {
        lock_ignoring_poison(&self.announced_namespaces).contains(namespace)
    }

    pub(crate) async fn notify_incoming_object(
        &self,
        track_alias: WireTrackAlias,
        incoming_object: IncomingObject,
    ) -> IncomingObjectNotification {
        self.object_sinks
            .lock()
            .await
            .notify(track_alias, incoming_object, executor::now())
    }

    /// Closes the connection when `track_alias` already has a receiver.
    pub(crate) async fn install_receiver(
        &self,
        track_alias: WireTrackAlias,
        receiver: SinkReceiver,
    ) -> Result<tokio::sync::MutexGuard<'_, ObjectSinks>, TerminationErrorCode> {
        let mut sinks = self.object_sinks.lock().await;
        if let Err(code) = sinks.install(track_alias, receiver, executor::now()) {
            tracing::error!(
                track_alias = track_alias.get(),
                "the peer reused an in-use track alias; closing the connection"
            );
            self.close_with_error(code, "reused an in-use track alias");
            return Err(code);
        }
        Ok(sinks)
    }

    /// For a connection that gets no more objects for any reader: the session
    /// is over, or it moved on and no longer needs this one. Not for a lost
    /// connection the session will replace, whose senders the new one takes.
    pub(crate) async fn end_object_sinks(&self) {
        // So `Subscription::done` has resolved by the time a reader ends. A
        // session that follows GOAWAY ends its subscriptions on its own sender.
        self.event_sender.subscription_ends().end_session();
        self.object_sinks.lock().await.end();
    }

    pub(crate) async fn receiver_progress(
        &self,
        wire_request_id: WireRequestId,
    ) -> Option<(Option<u64>, OpenSubgroups)> {
        let mut sinks = self.object_sinks.lock().await;
        let (_, receiver) = sinks.receiver_mut(wire_request_id)?;
        Some((receiver.newest_group, receiver.open_subgroups.clone()))
    }

    pub(crate) async fn arrived_streams(
        &self,
        wire_request_id: WireRequestId,
    ) -> Option<watch::Receiver<u64>> {
        let mut sinks = self.object_sinks.lock().await;
        let (_, receiver) = sinks.receiver_mut(wire_request_id)?;
        Some(receiver.arrived_streams.subscribe())
    }

    pub(crate) async fn start_cutover(
        &self,
        wire_request_id: WireRequestId,
        current_start: u64,
    ) -> Option<CutoverStart> {
        let mut sinks = self.object_sinks.lock().await;
        let (_, receiver) = sinks.receiver_mut(wire_request_id)?;
        let shared = Arc::new(std::sync::Mutex::new(GroupCutover::waiting_after(
            receiver.newest_group,
            current_start,
        )));
        receiver.cutover = Some(SinkCutover {
            shared: shared.clone(),
            previous: true,
        });
        Some(CutoverStart {
            logical_alias: receiver.logical_alias,
            sender: receiver.sender.clone(),
            shared,
        })
    }

    pub(crate) fn note_go_away_received(&self, new_session_uri: &str) -> Result<(), &'static str> {
        if self.go_away_received.swap(true, Ordering::SeqCst) {
            return Err("received a second GOAWAY");
        }
        self.check_go_away_uri(new_session_uri)
    }

    pub(crate) fn go_away_received(&self) -> bool {
        self.go_away_received.load(Ordering::SeqCst)
    }

    pub(crate) fn is_server(&self) -> bool {
        self.is_server
    }

    pub(crate) fn check_go_away_uri(&self, new_session_uri: &str) -> Result<(), &'static str> {
        if self.is_server && !new_session_uri.is_empty() {
            return Err("GOAWAY sent to a server carries a New Session URI");
        }
        Ok(())
    }

    /// Ends the wait for the response stream of `request_id`; one that already
    /// arrived stays with its receiver.
    pub(crate) fn end_pending_fetch(&self, request_id: WireRequestId) {
        self.fetch_notification_map
            .lock()
            .expect("fetch_notification_map poisoned")
            .remove(&request_id);
    }

    pub(crate) fn end_pending_fetches(&self) {
        self.fetch_notification_map
            .lock()
            .expect("fetch_notification_map poisoned")
            .clear();
    }

    pub(crate) fn allocate_track_alias(&self) -> WireTrackAlias {
        self.ids().allocate_track_alias()
    }

    pub(crate) fn assign_peer_track_alias(&self, wire_alias: WireTrackAlias) -> LogicalTrackAlias {
        self.ids().assign_peer_track_alias(wire_alias)
    }

    pub(crate) fn close_with_error(&self, code: TerminationErrorCode, reason: &str) {
        // Not reported here: whoever reads the event may drop the session at
        // once, and WebTransport sends the code only after `close` returns.
        if code == TerminationErrorCode::ProtocolViolation {
            self.closed_for_violation.store(true, Ordering::SeqCst);
        }
        self.close(code, reason);
    }

    pub(crate) fn close(&self, code: TerminationErrorCode, reason: &str) {
        self.closed_locally.store(true, Ordering::SeqCst);
        self.transport
            .close(self.control.version().termination_code(code), reason);
    }

    pub(crate) fn closed_locally(&self) -> bool {
        self.closed_locally.load(Ordering::SeqCst)
    }

    pub(crate) async fn session_closed(&self) -> RequestFailure {
        RequestFailure::SessionClosed(self.closed_within(TRANSPORT_CLOSE_WAIT).await)
    }

    /// How the transport closed, if it tells within `wait`. One poll cannot
    /// say: a browser's `closed` is never ready on its first.
    pub(crate) async fn closed_within(&self, wait: Duration) -> Option<TransportClose> {
        executor::timeout(wait, self.transport.closed()).await.ok()
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod object_sinks_model_based_tests;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::{mpsc::error::TryRecvError, watch};

    use super::{
        IncomingObjectNotification, LogicalRequestId, LogicalTrackAlias, MAX_PENDING_OBJECTS,
        MAX_PENDING_OBJECTS_PER_TRACK_ALIAS, ObjectSinks, ServedRequest, SinkReceiver,
        UNKNOWN_TRACK_ALIAS_PERIOD,
    };
    use crate::modules::{
        moqt::{
            data_plane::stream::open_subgroups::OpenSubgroups,
            domains::connection::{WireRequestId, WireTrackAlias},
            runtime::dispatch::incoming_object::{
                IncomingDatagram, IncomingObject, IncomingObjectSender, incoming_object_channel,
            },
            version::Version,
        },
        test_support::{datagram_object, in_memory_draft18_sessions},
    };

    const TRACK_ALIAS: WireTrackAlias = WireTrackAlias::new(5);
    const OTHER_TRACK_ALIAS: WireTrackAlias = WireTrackAlias::new(7);
    const START: Duration = Duration::from_secs(1);

    fn notify_datagram(
        sinks: &mut ObjectSinks,
        track_alias: WireTrackAlias,
        now: Duration,
    ) -> IncomingObjectNotification {
        sinks.notify(
            track_alias,
            IncomingObject::Datagram(IncomingDatagram::new(datagram_object(), Version::Draft18)),
            now,
        )
    }

    #[test]
    fn a_receiver_installed_after_the_end_reads_what_was_buffered_and_ends() {
        // Arrange
        let mut sinks = ObjectSinks::default();
        notify_datagram(&mut sinks, TRACK_ALIAS, START);
        sinks.end();
        let (sender, mut reader) = incoming_object_channel();

        // Act
        let installed = sinks.install(TRACK_ALIAS, sink_receiver_with(sender), START);
        let notified = notify_datagram(&mut sinks, TRACK_ALIAS, START);

        // Assert
        assert!(installed.is_ok());
        assert!(reader.try_recv().is_ok());
        assert_eq!(reader.try_recv().unwrap_err(), TryRecvError::Disconnected);
        assert!(matches!(notified, IncomingObjectNotification::Discarded));
        assert_eq!(sinks.pending_objects, 0);
    }

    fn full_sinks() -> ObjectSinks {
        let mut sinks = ObjectSinks::default();
        for index in 0..MAX_PENDING_OBJECTS {
            let track_alias = 100 + (index / MAX_PENDING_OBJECTS_PER_TRACK_ALIAS) as u64;
            notify_datagram(&mut sinks, WireTrackAlias::new(track_alias), START);
        }
        sinks
    }

    fn sink_receiver() -> SinkReceiver {
        sink_receiver_with(incoming_object_channel().0)
    }

    fn sink_receiver_with(sender: IncomingObjectSender) -> SinkReceiver {
        SinkReceiver {
            request_id: WireRequestId::new(1),
            sender,
            logical_alias: LogicalTrackAlias::new(100),
            newest_group: None,
            cutover: None,
            default_publisher_priority: 128,
            open_subgroups: OpenSubgroups::new(),
            arrived_streams: watch::Sender::new(0),
        }
    }

    #[tokio::test]
    async fn a_connection_maps_its_requests_between_logical_and_wire_ids() {
        // Arrange
        let (client, _server) = in_memory_draft18_sessions().await;
        let connection = client.context().connection();
        let logical = connection.register_request(WireRequestId::new(3));

        // Act
        let issued = connection.issued_request_id(logical);
        let wire = connection.wire_request_id(logical);

        // Assert
        assert_eq!(logical, LogicalRequestId::new(3));
        assert_eq!(issued, Some(WireRequestId::new(3)));
        assert_eq!(wire, Some(WireRequestId::new(3)));
    }

    #[tokio::test]
    async fn an_ended_publish_is_served_until_its_publish_done_is_told() {
        // Arrange: both PUBLISH_DONE were read, one of them is still queued
        let (client, _server) = in_memory_draft18_sessions().await;
        let connection = client.context().connection();
        let queued = connection.register_request(WireRequestId::new(1));
        let told = connection.register_request(WireRequestId::new(3));
        connection.end_subscription(WireRequestId::new(1));
        connection.end_subscription(WireRequestId::new(3));
        connection.publish_done_told(told);

        // Act: the application accepts both
        connection.serve(queued, ServedRequest::Publish);
        connection.serve(told, ServedRequest::Publish);

        // Assert: only the queued one is still to be reported
        assert_eq!(
            connection.take_served(),
            vec![(queued, ServedRequest::Publish)]
        );
    }

    #[test]
    fn a_buffer_is_kept_within_the_unknown_track_alias_period() {
        // Arrange
        let mut sinks = ObjectSinks::default();
        notify_datagram(&mut sinks, TRACK_ALIAS, START);

        // Act
        notify_datagram(
            &mut sinks,
            OTHER_TRACK_ALIAS,
            START + UNKNOWN_TRACK_ALIAS_PERIOD - Duration::from_millis(1),
        );

        // Assert
        assert!(sinks.sinks.contains_key(&TRACK_ALIAS));
        assert_eq!(sinks.pending_objects, 2);
    }

    #[test]
    fn a_buffer_is_dropped_once_the_unknown_track_alias_period_ends() {
        // Arrange
        let mut sinks = ObjectSinks::default();
        notify_datagram(&mut sinks, TRACK_ALIAS, START);
        notify_datagram(&mut sinks, TRACK_ALIAS, START);

        // Act
        notify_datagram(
            &mut sinks,
            OTHER_TRACK_ALIAS,
            START + UNKNOWN_TRACK_ALIAS_PERIOD,
        );

        // Assert
        assert!(!sinks.sinks.contains_key(&TRACK_ALIAS));
        assert_eq!(sinks.pending_objects, 1);
    }

    #[test]
    fn an_object_of_a_new_track_alias_is_dropped_once_the_connection_buffers_the_limit() {
        // Arrange
        let mut sinks = full_sinks();

        // Act
        let notification = notify_datagram(&mut sinks, TRACK_ALIAS, START);

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::BufferFull),
            "{notification:?}"
        );
        assert!(!sinks.sinks.contains_key(&TRACK_ALIAS));
    }

    #[test]
    fn an_object_of_a_buffered_track_alias_is_dropped_once_the_connection_buffers_the_limit() {
        // Arrange
        let mut sinks = full_sinks();
        sinks
            .install(WireTrackAlias::new(100), sink_receiver(), START)
            .unwrap();
        notify_datagram(&mut sinks, TRACK_ALIAS, START);
        for _ in 0..MAX_PENDING_OBJECTS_PER_TRACK_ALIAS - 1 {
            notify_datagram(&mut sinks, OTHER_TRACK_ALIAS, START);
        }

        // Act
        let notification = notify_datagram(&mut sinks, TRACK_ALIAS, START);

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::BufferFull),
            "{notification:?}"
        );
        assert_eq!(sinks.pending_objects, MAX_PENDING_OBJECTS);
    }

    #[test]
    fn installing_a_receiver_makes_room_for_other_track_aliases() {
        // Arrange
        let mut sinks = full_sinks();

        // Act
        sinks
            .install(WireTrackAlias::new(100), sink_receiver(), START)
            .unwrap();
        let notification = notify_datagram(&mut sinks, TRACK_ALIAS, START);

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::Buffered { .. }),
            "{notification:?}"
        );
    }

    #[test]
    fn cancelling_a_buffered_track_alias_makes_room_for_other_track_aliases() {
        // Arrange
        let mut sinks = full_sinks();

        // Act
        sinks.cancel_unclaimed(WireTrackAlias::new(100), START);
        let notification = notify_datagram(&mut sinks, TRACK_ALIAS, START);

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::Buffered { .. }),
            "{notification:?}"
        );
    }

    #[test]
    fn a_cancelled_track_alias_discards_its_objects_within_the_period() {
        // Arrange
        let mut sinks = ObjectSinks::default();
        sinks.cancel_unclaimed(TRACK_ALIAS, START);

        // Act
        let notification = notify_datagram(
            &mut sinks,
            TRACK_ALIAS,
            START + UNKNOWN_TRACK_ALIAS_PERIOD - Duration::from_millis(1),
        );

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::Discarded),
            "{notification:?}"
        );
    }

    #[test]
    fn a_cancelled_track_alias_is_forgotten_once_the_period_ends() {
        // Arrange
        let mut sinks = ObjectSinks::default();
        sinks.install(TRACK_ALIAS, sink_receiver(), START).unwrap();
        sinks.cancel_subscription(WireRequestId::new(1), START);

        // Act: the next cancellation drops it, with no object arriving
        sinks.cancel_unclaimed(OTHER_TRACK_ALIAS, START + UNKNOWN_TRACK_ALIAS_PERIOD);

        // Assert
        assert!(!sinks.sinks.contains_key(&TRACK_ALIAS));
        assert_eq!(sinks.expiries.len(), 1);
    }

    #[test]
    fn a_receiver_installed_after_the_unknown_track_alias_period_gets_no_stale_objects() {
        // Arrange
        let mut sinks = ObjectSinks::default();
        notify_datagram(&mut sinks, TRACK_ALIAS, START);
        let (sender, mut receiver) = incoming_object_channel();

        // Act
        sinks
            .install(
                TRACK_ALIAS,
                sink_receiver_with(sender),
                START + UNKNOWN_TRACK_ALIAS_PERIOD,
            )
            .unwrap();

        // Assert
        assert!(receiver.try_recv().is_err());
        assert_eq!(sinks.pending_objects, 0);
    }
}
