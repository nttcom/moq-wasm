use crate::modules::moqt::names::{FullTrackName, TrackName, TrackNamespace};
mod announced_namespaces;
pub(crate) mod codec;
pub(crate) mod error_codes;
pub(crate) mod message_stream;
pub(crate) mod messages;
mod namespace_subscriptions;
pub(crate) mod objects;
pub(crate) mod parameters;
mod publish_blocked;
pub(crate) mod request_streams;
mod request_updates;
pub(crate) use request_updates::UpdateCredit;
pub(crate) mod sent_requests;
mod served_fetch;
pub(crate) mod served_fill;
pub(crate) mod setup;

use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
use crate::modules::moqt::version::draft18::parameters::LocationFilter;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::BytesMut;
use tokio::sync::watch;

use crate::{
    RequestFailure,
    modules::{
        executor,
        moqt::{
            control_plane::{
                control_messages::messages::parameters::group_order::GroupOrder, enums::RequestId,
                error_codes::DataStreamResetCode,
                handler::publish_done_handler::PublishDoneHandler,
                namespace_interest::NamespaceInterest,
            },
            data_plane::stream::stream_sender::StreamSender,
            domains::{connection::Connection, session_context::SessionContext},
            version::{
                self, Notification, OutgoingRequest, OutgoingResponse, RequestIdReservation,
                Version,
                track_subscriptions::{self, TrackSubscriptions},
                update_answer::UpdateWaiters,
            },
        },
        transport::transport_send_stream::TransportSendError,
    },
};

#[cfg(test)]
use crate::modules::test_support::task_steps::TaskSteps;
use announced_namespaces::AnnouncedNamespaces;
use message_stream::{MessageDecoder, MessageReceiver};
use messages::PublishSettings;
use served_fill::PublishDone;

use crate::modules::moqt::control_plane::control_messages::messages::{
    fetch::{Fetch, FetchParams},
    parameters::location::Location,
    publish::Publish,
};
#[cfg(test)]
use namespace_subscriptions::NamespaceAdvertiseStep;
use sent_requests::{CallerState, PendingResponse, RequestCancel, SentRequest};
#[cfg(test)]
use served_fetch::fetch_steps::{FetchStep, FetchSteps};
use served_fetch::{FetchProgress, ServedFetch};

/// The draft a request-stream session speaks: the runtime is shared, and the
/// codec functions differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Revision {
    Draft18,
    Draft23,
}

impl Revision {
    pub(crate) fn version(self) -> Version {
        match self {
            Self::Draft18 => Version::Draft18,
            Self::Draft23 => Version::Draft23,
        }
    }
}

struct Binding {
    session: Weak<SessionContext>,
    connection: Weak<Connection>,
    publish_done_sender: tokio::sync::mpsc::UnboundedSender<PublishDoneHandler>,
}

pub(crate) struct Scope {
    pub(crate) session: Arc<SessionContext>,
    pub(crate) connection: Arc<Connection>,
}

impl Scope {
    fn revision(&self) -> Revision {
        ControlChannel::of(&self.connection).revision
    }

    pub(crate) fn of(connection: &Weak<Connection>) -> Option<Self> {
        let connection = connection.upgrade()?;
        let session = ControlChannel::of(&connection)
            .binding
            .get()?
            .session
            .upgrade()?;
        Some(Self {
            session,
            connection,
        })
    }

    fn channel(&self) -> &ControlChannel {
        ControlChannel::of(&self.connection)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RequestStreamKind {
    Subscribe,
    TrackStatus,
    Fetch,
    Publish,
    PublishNamespace(TrackNamespace),
    SubscribeNamespace(TrackNamespace),
    SubscribeTracks(TrackNamespace),
}

impl RequestStreamKind {
    fn namespace_prefix_of(&self, namespace: &TrackNamespace) -> Option<&TrackNamespace> {
        match self {
            Self::SubscribeNamespace(prefix) if namespace.starts_with(prefix) => Some(prefix),
            _ => None,
        }
    }

    /// Whether the requester's FIN only ends its messages and leaves the
    /// request open. draft-23 §6.4.2.2 says so for every request but PUBLISH,
    /// whose sender owes PUBLISH_DONE first; draft-18 does so for FETCH only.
    fn outlives_requester_fin(&self, revision: Revision) -> bool {
        match self {
            Self::Publish => false,
            Self::Fetch => true,
            _ => revision == Revision::Draft23,
        }
    }

    pub(crate) fn with_namespace_prefix(&self, prefix: TrackNamespace) -> Self {
        match self {
            Self::SubscribeNamespace(_) => Self::SubscribeNamespace(prefix),
            Self::SubscribeTracks(_) => Self::SubscribeTracks(prefix),
            _ => unreachable!("only namespace subscriptions take a TRACK_NAMESPACE_PREFIX"),
        }
    }
}

/// What the FETCH or PUBLISH of a request stream asked for, which its
/// draft-23 answer leaves out.
#[derive(Debug, Clone, Copy, Default)]
struct RequestTerms {
    fetch_end: Option<Location>,
    publish_forward: bool,
    publish_settings: PublishSettings,
}

impl RequestTerms {
    fn of_fetch(fetch: &Fetch) -> Self {
        let fetch_end = match &fetch.fetch_params {
            FetchParams::Standalone { end_location, .. } => Some(*end_location),
            FetchParams::RelativeJoining { .. } | FetchParams::AbsoluteJoining { .. } => None,
        };
        Self {
            fetch_end,
            ..Self::default()
        }
    }

    fn of_publish(publish: &Publish) -> Self {
        Self {
            publish_forward: publish.forward,
            ..Self::default()
        }
    }

    /// The terms of a draft-23 PUBLISH that answers a SUBSCRIBE_TRACKS asking
    /// for `option`, which a draft-18 one leaves at the default.
    fn of_tracks(publish: &Publish, option: &SubscribeTracksOption) -> anyhow::Result<Self> {
        Ok(Self {
            publish_settings: PublishSettings {
                subscriber_priority: option.subscriber_priority,
                location_filter: option
                    .filter_type
                    .map(LocationFilter::try_from)
                    .transpose()?,
                delivery_timeout: option.delivery_timeout,
                group_order: (option.group_order != GroupOrder::Publisher)
                    .then_some(option.group_order),
                subscribe_tracks_id: None,
            },
            ..Self::of_publish(publish)
        })
    }
}

#[derive(Debug, Clone)]
struct RequestStream {
    terms: RequestTerms,
    kind: RequestStreamKind,
    sender: Arc<StreamSender>,
    default_publisher_priority: u8,
    fetch: ServedFetch,
    /// The fill fetch streams opened for this subscription.
    fill_streams: u64,
    reader_stop: Arc<tokio::sync::Notify>,
    drain: watch::Sender<bool>,
    peer_ended: watch::Sender<bool>,
    held_namespaces: Option<HashSet<TrackNamespace>>,
    update_waiters: Arc<UpdateWaiters>,
    blocked_tracks: HashSet<(TrackNamespace, TrackName)>,
    announced: Arc<AnnouncedNamespaces>,
    /// Whether the request's own answer was written. The channel closes when
    /// the incoming entry goes without one (refused or cancelled).
    answer_written: watch::Sender<bool>,
    /// Of a SUBSCRIBE_TRACKS, the parameters its PUBLISHes start with, without
    /// its Track Property filters; of a PUBLISH, those it started with.
    tracks: SubscribeTracksOption,
    /// The PAUSED of the last REQUEST_UPDATE of a SUBSCRIBE_TRACKS that had
    /// one, as a Forward State.
    forward_update: Option<bool>,
    /// PUBLISH_DONE waits for this subscription's fills. The stream stays
    /// registered so that the subscriber can still cancel them.
    ending: bool,
    /// A failed REQUEST_UPDATE writes this subscription's PUBLISH_DONE
    /// (draft-23 §9.5), so `send_publish_done` does not.
    update_failed: bool,
}

impl RequestStream {
    fn new(kind: RequestStreamKind, sender: Arc<StreamSender>) -> Self {
        Self {
            terms: RequestTerms::default(),
            kind,
            sender,
            default_publisher_priority: messages::DEFAULT_PUBLISHER_PRIORITY,
            fetch: ServedFetch::default(),
            fill_streams: 0,
            reader_stop: Arc::default(),
            drain: watch::channel(false).0,
            peer_ended: watch::channel(false).0,
            held_namespaces: None,
            update_waiters: Arc::default(),
            blocked_tracks: HashSet::new(),
            announced: Arc::default(),
            answer_written: watch::channel(false).0,
            tracks: SubscribeTracksOption::default(),
            forward_update: None,
            ending: false,
            update_failed: false,
        }
    }
}

#[derive(PartialEq, Eq)]
enum RequestEnd {
    Closed,
    PeerWithdrawal,
}

#[derive(Default)]
struct Requests {
    outgoing: HashMap<RequestId, RequestStream>,
    incoming: HashMap<RequestId, RequestStream>,
    peer_request_ids: HashSet<RequestId>,
    delivered: HashSet<RequestId>,
    advertised: HashMap<TrackNamespace, RequestId>,
    withdrawn: HashSet<RequestId>,
    subscriptions: TrackSubscriptions,
    /// By the Request ID of the message that asked for the fill.
    fills: HashMap<RequestId, served_fill::ServedFill>,
    /// Notified whenever a fill leaves `fills`.
    fills_ended: Arc<tokio::sync::Notify>,
}

impl Requests {
    fn take_incoming(&mut self, request_id: RequestId, end: RequestEnd) -> Option<RequestStream> {
        let stream = self.incoming.remove(&request_id)?;
        self.subscriptions.ended(request_id);
        ControlChannel::cancel_fills(ControlChannel::take_fills(self, request_id));
        if end == RequestEnd::PeerWithdrawal && stream.kind == RequestStreamKind::Subscribe {
            self.withdrawn.insert(request_id);
        }
        Some(stream)
    }

    fn take_outgoing(&mut self, request_id: RequestId, end: RequestEnd) -> Option<RequestStream> {
        let stream = self.outgoing.remove(&request_id)?;
        self.subscriptions.ended(request_id);
        ControlChannel::cancel_fills(ControlChannel::take_fills(self, request_id));
        if end == RequestEnd::PeerWithdrawal && stream.kind == RequestStreamKind::Publish {
            self.withdrawn.insert(request_id);
        }
        Some(stream)
    }
}

pub(crate) struct ControlChannel {
    revision: Revision,
    control: StreamSender,
    next_request_id: tokio::sync::Mutex<RequestId>,
    pub(super) written_request_id_end: AtomicU64,
    /// The Request ID the next NAMESPACE reaches the application under, as
    /// PUBLISH_NAMESPACE. These count down by 2 from the largest ID of this
    /// side's parity, which no peer request takes (§10.1).
    synthetic_request_id: AtomicU64,
    peer_parity: u64,
    requests: std::sync::Mutex<Requests>,
    request_delivered: tokio::sync::Notify,
    pub(super) peer_reads_trace_context: bool,
    /// The peer's MAX_REQUEST_UPDATES, 0 for no limit.
    max_request_updates: u64,
    /// The MAX_FILTER_RANGES this side declared and the peer declared (§9.1.6),
    /// both 0 outside draft-23.
    max_filter_ranges: u64,
    peer_max_filter_ranges: u64,
    namespace_writes: tokio::sync::Mutex<()>,
    binding: std::sync::OnceLock<Binding>,
    #[cfg(test)]
    fetch_steps: FetchSteps,
    #[cfg(test)]
    namespace_advertise_steps: TaskSteps<NamespaceAdvertiseStep>,
}

fn cancelled() -> u64 {
    // CANCELLED is 0x1 in every revision.
    error_codes::stream_reset_code_to_wire(Revision::Draft18, DataStreamResetCode::Cancelled)
}

/// Ends this side's half of a request given up before its required messages
/// were sent. A FIN cancels nothing on draft-23 (§6.4.2.3), so it is a reset.
async fn abandon(revision: Revision, sender: &StreamSender) -> Result<(), TransportSendError> {
    match revision {
        Revision::Draft18 => sender.close().await,
        Revision::Draft23 => sender.reset(cancelled()).await,
    }
}

async fn cancel_incoming(
    revision: Revision,
    stream: Option<RequestStream>,
) -> Result<(), TransportSendError> {
    match stream {
        Some(stream) if *stream.answer_written.borrow() => {
            stream.reader_stop.notify_one();
            abandon(revision, &stream.sender).await
        }
        stream => cancel(stream).await,
    }
}

async fn cancel(stream: Option<RequestStream>) -> Result<(), TransportSendError> {
    match stream {
        Some(stream) => {
            stream.reader_stop.notify_one();
            stream.sender.reset(cancelled()).await
        }
        None => Ok(()),
    }
}

fn encode_error(source: anyhow::Error) -> TransportSendError {
    TransportSendError::Unencodable { source }
}

impl ControlChannel {
    fn new(
        revision: Revision,
        control: StreamSender,
        first_request_id: RequestId,
        peer_reads_trace_context: bool,
    ) -> Self {
        Self {
            revision,
            control,
            peer_reads_trace_context,
            max_request_updates: 0,
            max_filter_ranges: 0,
            peer_max_filter_ranges: 0,
            next_request_id: tokio::sync::Mutex::new(first_request_id),
            written_request_id_end: AtomicU64::new(first_request_id),
            synthetic_request_id: AtomicU64::new(u64::MAX - 1 + first_request_id),
            peer_parity: 1 - first_request_id,
            requests: std::sync::Mutex::new(Requests {
                subscriptions: match revision {
                    Revision::Draft18 => TrackSubscriptions::default(),
                    Revision::Draft23 => TrackSubscriptions::concurrent(),
                },
                ..Requests::default()
            }),
            request_delivered: tokio::sync::Notify::new(),
            namespace_writes: tokio::sync::Mutex::new(()),
            binding: std::sync::OnceLock::new(),
            #[cfg(test)]
            fetch_steps: FetchSteps::default(),
            #[cfg(test)]
            namespace_advertise_steps: TaskSteps::default(),
        }
    }

    pub(crate) fn revision(&self) -> Revision {
        self.revision
    }

    /// `declared` is sent to the peer only on draft-23, so another revision
    /// enforces 0.
    fn limit_filter_ranges(&mut self, declared: u64, peer: u64) {
        if self.revision == Revision::Draft23 {
            self.max_filter_ranges = declared;
        }
        self.peer_max_filter_ranges = peer;
    }

    pub(crate) fn max_filter_ranges(&self) -> u64 {
        self.max_filter_ranges
    }

    pub(crate) fn peer_max_filter_ranges(&self) -> u64 {
        self.peer_max_filter_ranges
    }

    fn of(connection: &Connection) -> &Self {
        let version::ControlChannel::Draft18(channel) = &connection.control else {
            unreachable!("draft-18 tasks run only on draft-18 connections")
        };
        channel
    }

    fn bind(
        &self,
        session: Weak<SessionContext>,
        connection: Weak<Connection>,
        publish_done_sender: tokio::sync::mpsc::UnboundedSender<PublishDoneHandler>,
    ) {
        let _ = self.binding.set(Binding {
            session,
            connection,
            publish_done_sender,
        });
    }

    fn publish_done_sender(
        &self,
    ) -> Option<&tokio::sync::mpsc::UnboundedSender<PublishDoneHandler>> {
        self.binding
            .get()
            .map(|binding| &binding.publish_done_sender)
    }

    fn requests(&self) -> std::sync::MutexGuard<'_, Requests> {
        self.requests
            .lock()
            .expect("draft-18 request registry poisoned")
    }

    pub(super) async fn reserve_request_id(&self) -> RequestIdReservation<'_> {
        RequestIdReservation(tokio::sync::MutexGuard::map(
            self.next_request_id.lock().await,
            |next| next,
        ))
    }

    fn consume(&self, reservation: RequestIdReservation<'_>) {
        let RequestIdReservation(mut next_request_id) = reservation;
        *next_request_id += 2;
        self.written_request_id_end
            .store(*next_request_id, Ordering::Relaxed);
    }

    fn next_peer_request_id(&self) -> RequestId {
        self.requests()
            .peer_request_ids
            .iter()
            .max()
            .map_or(self.peer_parity, |largest| largest + 2)
    }

    fn deliver_request(
        &self,
        request_id: RequestId,
        mut stream: RequestStream,
        emit: impl FnOnce(),
    ) {
        if matches!(stream.kind, RequestStreamKind::SubscribeNamespace(_)) {
            stream.held_namespaces = Some(HashSet::new());
        }
        let mut requests = self.requests();
        requests.incoming.insert(request_id, stream);
        emit();
        drop(requests);
        self.mark_delivered(request_id);
    }

    fn mark_delivered(&self, request_id: RequestId) {
        self.requests().delivered.insert(request_id);
        self.request_delivered.notify_waiters();
    }

    /// Waits for the request a Joining FETCH names to be delivered first,
    /// when it can still arrive: a peer-parity Request ID smaller than the
    /// FETCH's own was sent before the FETCH and may be reordered on the wire.
    /// An ID of this side's parity, or one not smaller than the FETCH's, is
    /// never waited for.
    pub(super) async fn wait_joining_request(
        &self,
        request_id: RequestId,
        joining_request_id: RequestId,
    ) {
        if joining_request_id % 2 != self.peer_parity || joining_request_id >= request_id {
            return;
        }
        let delivered = async {
            loop {
                let notified = self.request_delivered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.requests().delivered.contains(&joining_request_id) {
                    return;
                }
                notified.await;
            }
        };
        let _ = executor::timeout(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT, delivered).await;
    }

    fn accept_peer_request_id(&self, request_id: RequestId) -> bool {
        request_id % 2 == self.peer_parity && self.requests().peer_request_ids.insert(request_id)
    }

    fn synthetic_request_id(&self) -> RequestId {
        self.synthetic_request_id.fetch_sub(2, Ordering::Relaxed)
    }

    pub(super) fn default_publisher_priority(&self, request_id: RequestId) -> u8 {
        let requests = self.requests();
        requests
            .outgoing
            .get(&request_id)
            .or_else(|| requests.incoming.get(&request_id))
            .map_or(messages::DEFAULT_PUBLISHER_PRIORITY, |stream| {
                stream.default_publisher_priority
            })
    }

    fn set_default_publisher_priority(&self, request_id: RequestId, priority: u8) {
        if let Some(stream) = self.requests().outgoing.get_mut(&request_id) {
            stream.default_publisher_priority = priority;
        }
    }

    fn take_incoming(&self, request_id: RequestId, end: RequestEnd) -> Option<RequestStream> {
        self.requests().take_incoming(request_id, end)
    }

    fn take_outgoing(&self, request_id: RequestId, end: RequestEnd) -> Option<RequestStream> {
        self.requests().take_outgoing(request_id, end)
    }

    /// Withdraws this side's SUBSCRIBE `request_id` of `track` for the peer's
    /// PUBLISH of it (§5.1) by resetting its stream, which fails the caller
    /// with `Withdrawn`. A SUBSCRIBE still being written withdraws itself
    /// once written (`send_request`).
    async fn withdraw_replaced_subscribe(&self, request_id: RequestId, track: &FullTrackName) {
        track_subscriptions::log_withdrawn(request_id, track);
        if let Err(error) = cancel(self.take_outgoing(request_id, RequestEnd::Closed)).await {
            tracing::debug!(request_id, %error, "could not reset a withdrawn SUBSCRIBE");
        }
    }

    pub(super) fn reserve_sent_track(
        &self,
        logical_id: RequestId,
        request: track_subscriptions::SubscriptionRequest,
        track: FullTrackName,
    ) {
        self.requests()
            .subscriptions
            .reserve(logical_id, request, track);
    }

    pub(super) fn release_sent_track(&self, logical_id: RequestId) {
        self.requests().subscriptions.release(logical_id);
    }

    #[cfg(test)]
    pub(super) fn forget_track_subscriptions(&self) {
        self.requests().subscriptions.clear();
    }

    fn take_by_kind(
        map: &mut HashMap<RequestId, RequestStream>,
        kind: &RequestStreamKind,
    ) -> Option<RequestStream> {
        let request_id = *map.iter().find(|(_, stream)| &stream.kind == kind)?.0;
        map.remove(&request_id)
    }

    fn take_all_by_kind(
        map: &mut HashMap<RequestId, RequestStream>,
        kind: &RequestStreamKind,
    ) -> Vec<RequestStream> {
        map.extract_if(|_, stream| &stream.kind == kind)
            .map(|(_, stream)| stream)
            .collect()
    }

    // On wasm32 the browser transport is !Send, but the context is shared with
    // the native build, where the tasks run on a multi-threaded executor.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(super) async fn send_request(
        &self,
        connection: &Arc<Connection>,
        reservation: RequestIdReservation<'_>,
        request: OutgoingRequest,
    ) -> Result<PendingResponse, RequestFailure> {
        let encoding_failed = |error: anyhow::Error| {
            tracing::error!(%error, "a request could not be encoded for draft-18");
            RequestFailure::ProtocolViolation("request could not be encoded")
        };
        let mut terms = match &request {
            OutgoingRequest::Fetch(fetch) => RequestTerms::of_fetch(fetch),
            OutgoingRequest::Publish(publish) => RequestTerms::of_publish(publish),
            _ => RequestTerms::default(),
        };
        let subscription = request.subscription();
        let published_track = match &request {
            OutgoingRequest::Publish(publish) => Some(publish.full_track_name()),
            _ => None,
        };
        let subscribed_only = matches!(request, OutgoingRequest::SubscribedNamespace(_));
        let mut tracks = None;
        let (request_id, kind, message, group_order) = match request {
            OutgoingRequest::Subscribe(subscribe) => (
                subscribe.request_id,
                RequestStreamKind::Subscribe,
                messages::encode_subscribe(self.revision, &subscribe).map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::TrackStatus(track_status) => (
                track_status.request_id,
                RequestStreamKind::TrackStatus,
                messages::encode_track_status(self.revision, &track_status)
                    .map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::Fetch(fetch) => (
                fetch.request_id,
                RequestStreamKind::Fetch,
                messages::encode_fetch(self.revision, &fetch).map_err(encoding_failed)?,
                Some(fetch.group_order),
            ),
            OutgoingRequest::Publish(mut publish) => {
                tracks = self.covering_subscribe_tracks(&publish.track_namespace_tuple);
                if let Some(covering) = &tracks {
                    publish.forward = covering
                        .forward_update
                        .unwrap_or(publish.forward && covering.option.forward);
                    // §3.6.2: the publisher's `publish()` reports these.
                    terms = RequestTerms::of_tracks(&publish, &covering.option)
                        .map_err(encoding_failed)?;
                }
                let subscribe_tracks = tracks
                    .as_ref()
                    .map(|covering| (covering.request_id, &covering.option));
                (
                    publish.request_id,
                    RequestStreamKind::Publish,
                    messages::encode_publish(self.revision, &publish, subscribe_tracks)
                        .map_err(encoding_failed)?,
                    None,
                )
            }
            OutgoingRequest::PublishNamespace(publish_namespace)
            | OutgoingRequest::SubscribedNamespace(publish_namespace) => (
                publish_namespace.request_id,
                RequestStreamKind::PublishNamespace(publish_namespace.track_namespace.clone()),
                messages::encode_publish_namespace(self.revision, &publish_namespace)
                    .map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::SubscribeNamespace(subscribe_namespace) => (
                subscribe_namespace.request_id,
                RequestStreamKind::SubscribeNamespace(
                    subscribe_namespace.track_namespace_prefix.clone(),
                ),
                messages::encode_subscribe_namespace(self.revision, &subscribe_namespace)
                    .map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::SubscribeTracks(subscribe_tracks, option) => (
                subscribe_tracks.request_id,
                RequestStreamKind::SubscribeTracks(subscribe_tracks.track_namespace_prefix.clone()),
                messages::encode_subscribe_tracks(self.revision, &subscribe_tracks, &option)
                    .map_err(encoding_failed)?,
                None,
            ),
        };
        let mut claim = None;
        if let Some((subscription, track)) = subscription {
            if !self
                .requests()
                .subscriptions
                .sent(subscription, request_id, track)
            {
                return Err(RequestFailure::DuplicateSubscription);
            }
            claim = Some(TrackClaim {
                channel: self,
                request_id: Some(request_id),
            });
        }
        if let RequestStreamKind::PublishNamespace(track_namespace) = &kind {
            match self.advertise_namespace(track_namespace).await? {
                Some(accepted) => {
                    // §10.1: the PUBLISH_NAMESPACE went out as NAMESPACE, yet it
                    // is a request of its own; the peer allows the gap this leaves.
                    self.consume(reservation);
                    return Ok(accepted);
                }
                None if subscribed_only => return Err(RequestFailure::NoNamespaceSubscription),
                None => {}
            }
        }
        let (send_stream, receive_stream) = match published_track {
            Some((track_namespace, track_name)) => {
                self.open_publish_stream(connection, request_id, &track_namespace, &track_name)
                    .await?
            }
            None => connection.open_request_stream(request_id).await?,
        };
        let sender = Arc::new(StreamSender::new(send_stream));
        debug_assert_eq!(request_id, reservation.request_id());
        sender.send(&message).await?;
        self.consume(reservation);
        let stream = RequestStream {
            terms,
            // The filters a REQUEST_UPDATE of this PUBLISH changes.
            tracks: tracks.map(|covering| covering.option).unwrap_or_default(),
            ..RequestStream::new(kind, sender)
        };
        let replaced = {
            let mut requests = self.requests();
            let replaced = claim.is_some() && !requests.subscriptions.holds(request_id);
            if !replaced {
                requests.outgoing.insert(request_id, stream.clone());
            }
            replaced
        };
        if replaced {
            cancel(Some(stream)).await?;
            return Err(RequestFailure::Withdrawn);
        }
        if let Some(claim) = &mut claim {
            claim.request_id = None;
        }
        let (response_sender, receiver) = tokio::sync::oneshot::channel();
        let (handed_over, released) = tokio::sync::oneshot::channel();
        request_streams::outgoing::OutgoingRequestTask {
            connection: Arc::downgrade(connection),
            request_id,
            stream,
            receiver: MessageReceiver::new(receive_stream, MessageDecoder(self.revision)),
            response: response_sender,
            released,
            group_order: group_order.unwrap_or(GroupOrder::Ascending),
        }
        .run();
        Ok(PendingResponse {
            receiver,
            handed_over: Some(handed_over),
            cancel: RequestCancel(CallerState::AwaitingResponse(SentRequest {
                connection: Arc::downgrade(connection),
                request_id,
            })),
        })
    }

    async fn send_on_incoming(
        &self,
        request_id: RequestId,
        message: anyhow::Result<BytesMut>,
        ends_request: bool,
    ) -> Result<(), TransportSendError> {
        let message = message.map_err(encode_error)?;
        let stream = if ends_request {
            self.take_incoming(request_id, RequestEnd::Closed)
        } else {
            self.requests().incoming.get(&request_id).cloned()
        };
        let Some(stream) = stream else {
            tracing::debug!(request_id, "no open request stream for the response");
            return Err(TransportSendError::ClosedStream);
        };
        if ends_request
            && stream.fetch.progress == FetchProgress::Open
            && let Some(response) = stream.fetch.response()
            && let Err(error) = response.reset(cancelled()).await
        {
            tracing::debug!(%error, request_id, "could not reset the response stream of a rejected FETCH");
        }
        stream.sender.send(&message).await?;
        if ends_request {
            stream.sender.close().await?;
        } else if let Some(open) = self.requests().incoming.get_mut(&request_id) {
            open.answer_written.send_replace(true);
        }
        Ok(())
    }

    pub(super) async fn respond(
        &self,
        response: OutgoingResponse,
    ) -> Result<(), TransportSendError> {
        match response {
            OutgoingResponse::SubscribeOk(ok) => {
                let message = messages::encode_subscribe_ok(self.revision, &ok);
                self.send_on_incoming(ok.request_id, message, false).await
            }
            OutgoingResponse::TrackStatusOk(ok) => {
                let message = messages::encode_track_status_ok(self.revision, &ok);
                self.send_on_incoming(ok.request_id, message, true).await
            }
            OutgoingResponse::PublishOk(ok) => {
                let message = messages::encode_publish_ok(self.revision, &ok);
                self.send_on_incoming(ok.request_id, message, false).await?;
                match self.revision {
                    Revision::Draft18 => Ok(()),
                    Revision::Draft23 => self.update_after_publish_ok(&ok).await,
                }
            }
            OutgoingResponse::FetchOk(ok, largest) => {
                let requested_end = self
                    .requests()
                    .incoming
                    .get(&ok.request_id)
                    .and_then(|stream| stream.terms.fetch_end);
                let message = messages::encode_fetch_ok(self.revision, &ok, requested_end, largest);
                self.send_on_incoming(ok.request_id, message, false).await?;
                #[cfg(test)]
                self.fetch_steps.before(FetchStep::OkAdvance).await;
                self.advance_fetch(ok.request_id, ServedFetch::ok_sent)
                    .await
            }
            OutgoingResponse::PublishNamespaceOk(ok) => {
                let message = messages::encode_empty_request_ok(self.revision);
                self.send_on_incoming(ok.request_id, message, false).await
            }
            OutgoingResponse::SubscribeNamespaceOk(ok) => {
                self.accept_namespace_subscription(ok.request_id).await
            }
            OutgoingResponse::Error {
                request_id,
                code,
                reason_phrase,
                redirect,
                ..
            } => {
                let message = match &redirect {
                    Some(redirect) => {
                        messages::encode_redirect(self.revision, redirect, &reason_phrase)
                    }
                    None => messages::encode_request_error(self.revision, code, &reason_phrase),
                };
                self.send_on_incoming(request_id, message, true).await
            }
        }
    }

    /// Writes PUBLISH_DONE, which ends the request. No fill may be open.
    async fn send_publish_done(&self, done: PublishDone) -> Result<(), TransportSendError> {
        let stream = {
            let mut requests = self.requests();
            if requests
                .stream_mut(done.request_id)
                .is_some_and(|stream| stream.update_failed)
            {
                return Ok(());
            }
            requests
                .take_incoming(done.request_id, RequestEnd::Closed)
                .or_else(|| requests.take_outgoing(done.request_id, RequestEnd::Closed))
        };
        let Some(stream) = stream else {
            if self.requests().withdrawn.remove(&done.request_id) {
                return Ok(());
            }
            return Err(TransportSendError::ClosedStream);
        };
        // §9.9: the Stream Count includes the fill fetch streams.
        let stream_count = done.stream_count.saturating_add(stream.fill_streams);
        let message =
            messages::encode_publish_done(self.revision, done.code, stream_count, &done.reason)
                .map_err(encode_error)?;
        let sent = match stream.sender.send(&message).await {
            Ok(()) => stream.sender.close().await,
            error => error,
        };
        match sent {
            Err(TransportSendError::Stopped { .. }) => Ok(()),
            sent => sent,
        }
    }

    pub(super) async fn unsubscribe_namespace(
        &self,
        track_namespace_prefix: TrackNamespace,
        interest: NamespaceInterest,
    ) -> Result<PendingUnsubscribeNamespace, TransportSendError> {
        let prefix = track_namespace_prefix.clone();
        let mut kinds = Vec::new();
        if interest.includes_namespaces() {
            kinds.push(RequestStreamKind::SubscribeNamespace(
                track_namespace_prefix.clone(),
            ));
        }
        if interest.includes_tracks() {
            kinds.push(RequestStreamKind::SubscribeTracks(track_namespace_prefix));
        }
        let streams: Vec<RequestStream> = {
            let mut requests = self.requests();
            kinds
                .iter()
                .flat_map(|kind| Self::take_all_by_kind(&mut requests.outgoing, kind))
                .collect()
        };
        let mut ended = Vec::new();
        let mut waits = Vec::new();
        for stream in streams {
            ended.extend(stream.announced.end());
            let peer_ended = stream.peer_ended.subscribe();
            stream.drain.send_replace(true);
            match stream.sender.reset(cancelled()).await {
                Ok(()) => waits.push((stream.reader_stop, peer_ended)),
                Err(TransportSendError::ConnectionLost { .. }) => {}
                Err(error) => {
                    stream.reader_stop.notify_one();
                    for (reader_stop, _) in waits {
                        reader_stop.notify_one();
                    }
                    return Err(error);
                }
            }
        }
        Ok(PendingUnsubscribeNamespace {
            prefix,
            ended,
            waits,
        })
    }

    pub(super) async fn notify(
        &self,
        notification: Notification,
    ) -> Result<(), TransportSendError> {
        match notification {
            Notification::Unsubscribe(unsubscribe) => {
                // Either our SUBSCRIBE or a subscription the peer's PUBLISH
                // started.
                match self.take_outgoing(unsubscribe.request_id, RequestEnd::Closed) {
                    Some(stream) => cancel(Some(stream)).await,
                    None => {
                        cancel_incoming(
                            self.revision,
                            self.take_incoming(unsubscribe.request_id, RequestEnd::Closed),
                        )
                        .await
                    }
                }
            }
            Notification::PublishDone {
                request_id,
                code,
                stream_count,
                reason,
            } => {
                self.publish_done(PublishDone {
                    request_id,
                    code,
                    stream_count,
                    reason,
                })
                .await
            }
            Notification::FetchCancel(fetch_cancel) => {
                cancel(self.take_outgoing(fetch_cancel.request_id, RequestEnd::Closed)).await
            }
            Notification::PublishNamespaceDone(done) => {
                let _namespace_writes = self.namespace_writes.lock().await;
                let held = self.release_held_namespace(&done.track_namespace);
                let advertised = self.requests().advertised.remove(&done.track_namespace);
                if let Some(subscription_request_id) = advertised {
                    let stream = self
                        .requests()
                        .incoming
                        .get(&subscription_request_id)
                        .cloned();
                    if let Some(stream) = stream
                        && let Some(prefix) = stream.kind.namespace_prefix_of(&done.track_namespace)
                    {
                        let message = messages::encode_namespace(
                            self.revision,
                            messages::NAMESPACE_DONE,
                            &done.track_namespace.fields_from(prefix.fields().len()),
                        )
                        .map_err(encode_error)?;
                        stream.sender.send(&message).await?;
                    }
                    return Ok(());
                }
                if held {
                    return Ok(());
                }
                let kind = RequestStreamKind::PublishNamespace(done.track_namespace);
                let streams = Self::take_all_by_kind(&mut self.requests().outgoing, &kind);
                if streams.is_empty() {
                    tracing::debug!(
                        ?kind,
                        "no request told the peer of the namespace; nothing withdrawn"
                    );
                }
                for stream in streams {
                    cancel(Some(stream)).await?;
                }
                Ok(())
            }
            Notification::PublishNamespaceCancel { namespace, .. } => {
                let kind = RequestStreamKind::PublishNamespace(namespace);
                let stream = Self::take_by_kind(&mut self.requests().incoming, &kind);
                cancel_incoming(self.revision, stream).await
            }
            Notification::GoAway(go_away) => {
                let message = messages::encode_go_away(
                    self.revision,
                    &messages::GoAwayMessage {
                        new_session_uri: go_away.new_session_uri,
                        request_id: Some(self.next_peer_request_id()),
                    },
                )
                .map_err(encode_error)?;
                self.control.send(&message).await
            }
            Notification::MaxRequestId(_) | Notification::RequestsBlocked(_) => Ok(()),
        }
    }
}

/// The request streams an UNSUBSCRIBE_NAMESPACE reset, until the peer ends
/// them.
pub(crate) struct PendingUnsubscribeNamespace {
    prefix: TrackNamespace,
    ended: Vec<RequestId>,
    waits: Vec<(Arc<tokio::sync::Notify>, watch::Receiver<bool>)>,
}

impl PendingUnsubscribeNamespace {
    pub(crate) async fn ended(mut self) -> Vec<RequestId> {
        if !self.waits.is_empty() {
            let finished_in_time = {
                let waiting = futures::future::join_all(self.waits.iter_mut().map(
                    |(_, peer_ended)| async move {
                        let _ = peer_ended.wait_for(|ended| *ended).await;
                    },
                ));
                executor::timeout(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT, waiting)
                    .await
                    .is_ok()
            };
            if !finished_in_time {
                tracing::debug!(
                    track_namespace_prefix = %self.prefix,
                    "timed out waiting for the peer to end a namespace request stream"
                );
                for (reader_stop, _) in &self.waits {
                    reader_stop.notify_one();
                }
            }
        }
        self.ended
    }
}

struct TrackClaim<'a> {
    channel: &'a ControlChannel,
    request_id: Option<RequestId>,
}

impl Drop for TrackClaim<'_> {
    fn drop(&mut self) {
        if let Some(request_id) = self.request_id {
            self.channel.requests().subscriptions.ended(request_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::moqt::names::{TrackName, TrackNamespace};
    use std::{
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

    use bytes::{Bytes, BytesMut};
    use futures::FutureExt;

    use super::{
        CallerState, Connection, ControlChannel, NamespaceAdvertiseStep, PendingResponse,
        RequestCancel, RequestStream, RequestStreamKind, Revision, Scope, SentRequest,
        SessionContext, TaskSteps, codec,
        message_stream::{MessageDecoder, MessageReceiver},
        messages, parameters,
        request_streams::outgoing::OutgoingRequestTask,
    };

    use crate::{
        Redirect, RequestErrorCode, RequestFailure, SessionEvent, TrackProperties, TrackWriter,
        fetch::{
            Fetch, FetchDataReceiver, FetchDataSender, FetchHandler, FetchOption, FetchParams,
            RangeStatus, UnknownRange,
        },
        modules::{
            moqt::{
                control_plane::{
                    control_messages::messages::{
                        fetch::Fetch as FetchMessage, fetch_cancel::FetchCancel,
                        parameters::group_order::GroupOrder, publish_namespace::PublishNamespace,
                        publish_ok::PublishOk, subscribe::Subscribe,
                        subscribe_namespace::SubscribeNamespace, subscribe_ok::SubscribeOk,
                    },
                    enums::{RequestRejection, ResponseMessage},
                    error_codes::DataStreamResetCode,
                },
                domains::{
                    connection::IncomingObjectNotification, session_events::MAX_UNREAD_EVENTS,
                },
            },
            moqt::{
                data_plane::stream::{
                    stream_receiver::StreamReceiveError, stream_sender::StreamSender,
                },
                version::{CONTROL_MESSAGE_RESPONSE_TIMEOUT, Notification, Version},
            },
            raw_peer::RawPeer,
            test_support::{
                DISCONNECT_TIMEOUT, HANDSHAKE_TIMEOUT, StallingSendStream, accept_namespace,
                accept_publish,
                answer_at_withdrawal::{
                    for_each_select_seed, in_memory_draft18_sessions_answering_at_withdrawal,
                },
                capture_warnings, connected_sessions_advertising, connected_sessions_over,
                data_receiver, datagram_object,
                holding_close::in_memory_draft18_sessions_holding_accepted_close,
                in_memory_draft18_sessions, location, mandatory_track_properties, next_datagram,
                next_event, next_subgroup, notify_datagram, published_track_between,
                read_fetch_objects, sent_update, spawn_connected_draft18_sessions, spawn_server,
                subscribe_namespace_accepted, subscribe_requested, subscribed_track_reader,
                subscription, unread_events_at_the_limit, use_up_bidi_streams, within,
            },
            transport::{read_error::ReadError, transport_send_stream::TransportSendError},
        },
        namespace::SubscribeTracksOption,
        namespace::{
            NamespaceInterest, PrefixUpdateAnswer, PublishNamespaceHandler,
            SubscribeNamespaceHandler,
        },
        object::{
            ContentExists, DataReceiver, ForwardingPreference, KeyValuePair, Location, Object,
            ObjectStatus, Subgroup, VariantType,
        },
        publish::{PublishDoneCode, PublishOption},
        subscribe::{
            FilterTarget, FilterType, RangeFilter, RangeFilters, SubscribeHandler, SubscribeOption,
            SubscribeUpdateHandler, UpdateAnswer,
        },
    };

    const SCHEMES: [&str; 2] = ["moqt", "https"];

    /// More requests than quinn's default limit of 100 concurrent
    /// bidirectional streams, each holding its request stream open.
    const OPEN_REQUESTS: usize = 150;

    #[tokio::test]
    async fn more_than_a_hundred_requests_stay_open_at_once() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-open-requests-{scheme}"),
                scheme,
            )
            .await;
            let answering = tokio::spawn(async move {
                for _ in 0..OPEN_REQUESTS {
                    let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                        panic!("expected SUBSCRIBE");
                    };
                    handler.ok(0, ContentExists::False).await.unwrap();
                }
                server
            });

            // Act
            let subscriptions = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                futures::future::join_all((0..OPEN_REQUESTS).map(|index| {
                    let mut subscriber = client.subscriber();
                    async move {
                        subscriber
                            .subscribe(
                                TrackNamespace::from(["ns"]),
                                TrackName::from(format!("track-{index}")),
                                SubscribeOption::default(),
                            )
                            .await
                    }
                })),
            )
            .await;

            // Assert
            let subscriptions = subscriptions.expect("every SUBSCRIBE is answered in time");
            assert!(subscriptions.iter().all(Result::is_ok), "{scheme}");
            drop(answering.await.unwrap());
        }
    }

    #[tokio::test]
    async fn more_than_a_hundred_requests_from_the_server_stay_open_at_once() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-open-server-requests", "moqt").await;
        let accepting = tokio::spawn(async move {
            for _ in 0..OPEN_REQUESTS {
                accept_publish(&client).await;
            }
            client
        });

        // Act
        let publish_results = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            futures::future::join_all((0..OPEN_REQUESTS).map(|index| {
                let publisher = server.publisher();
                async move {
                    publisher
                        .publish(
                            TrackNamespace::from(["ns"]),
                            TrackName::from(format!("track-{index}")),
                            PublishOption::default(),
                        )
                        .await
                }
            })),
        )
        .await;

        // Assert
        let publish_results = publish_results.expect("every PUBLISH is answered in time");
        assert!(publish_results.iter().all(Result::is_ok));
        drop(accepting.await.unwrap());
    }

    const SUBSCRIPTION_REQUEST_ID: u64 = 0;

    fn channel_with_subscription(stream: &StallingSendStream) -> ControlChannel {
        let channel = ControlChannel::new(
            Revision::Draft18,
            StreamSender::new(Box::new(StallingSendStream::default())),
            0,
            false,
        );
        let sender = Arc::new(StreamSender::new(Box::new(stream.clone())));
        channel.requests().outgoing.insert(
            SUBSCRIPTION_REQUEST_ID,
            RequestStream::new(RequestStreamKind::Subscribe, sender),
        );
        channel
    }

    #[tokio::test]
    async fn a_request_update_cancelled_mid_write_is_written_whole_and_uses_its_request_id() {
        // Arrange
        let stream = StallingSendStream::default();
        let channel = channel_with_subscription(&stream);
        let reservation = channel.reserve_request_id().await;
        let message =
            messages::encode_new_group_request(Revision::Draft18, reservation.request_id(), 1)
                .unwrap();
        let credit = channel.admit_update(SUBSCRIPTION_REQUEST_ID).await.unwrap();
        let mut send = Box::pin(channel.send_new_group_request(credit, reservation, 1));
        tokio::select! {
            _ = &mut send => panic!("wrote past the stalled stream"),
            () = stream.half_written.notified() => {}
        }

        // Act
        drop(send);
        stream.release.notify_one();

        // Assert
        assert_eq!(within(channel.reserve_request_id()).await.request_id(), 2);
        let sender = channel.requests().outgoing[&SUBSCRIPTION_REQUEST_ID]
            .sender
            .clone();
        drop(within(sender.lock()).await);
        assert_eq!(*stream.written.lock().unwrap(), message[..]);
    }

    #[tokio::test]
    async fn an_answer_reaches_its_update_after_an_update_cancelled_before_its_write() {
        // Arrange
        let stream = StallingSendStream::default();
        let channel = channel_with_subscription(&stream);
        let sender = channel.requests().outgoing[&SUBSCRIPTION_REQUEST_ID]
            .sender
            .clone();
        let held = sender.lock().await;
        let credit = channel.admit_update(SUBSCRIPTION_REQUEST_ID).await.unwrap();
        let reservation = channel.reserve_request_id().await;
        let cancelled = channel.send_new_group_request(credit, reservation, 1);
        assert!(cancelled.now_or_never().is_none());
        drop(held);
        stream.release.notify_one();
        let credit = within(channel.admit_update(SUBSCRIPTION_REQUEST_ID))
            .await
            .unwrap();
        let reservation = within(channel.reserve_request_id()).await;
        let message =
            messages::encode_new_group_request(Revision::Draft18, reservation.request_id(), 1)
                .unwrap();
        let update = within(channel.send_request_update(credit, reservation, message))
            .await
            .unwrap();

        // Act
        channel.answer_update(SUBSCRIPTION_REQUEST_ID, Ok(None));

        // Assert
        let mut answer = update.0.expect("a draft-18 update has an answer");
        assert_eq!(answer.try_recv(), Ok(Ok(None)));
    }

    #[tokio::test]
    async fn an_update_waiting_for_credit_leaves_new_requests_their_request_id() {
        // Arrange: the peer allows one unanswered update, and one is unanswered
        let mut channel = channel_with_subscription(&StallingSendStream::default());
        channel.max_request_updates = 1;
        let waiters = channel.requests().outgoing[&SUBSCRIPTION_REQUEST_ID]
            .update_waiters
            .clone();
        let _unanswered = waiters.enqueue();
        let publish_ok = PublishOk {
            request_id: SUBSCRIPTION_REQUEST_ID,
            forward: false,
            subscriber_priority: 7,
            group_order: GroupOrder::Ascending,
            filter_type: FilterType::LargestObject,
            delivery_timeout: None,
            new_group_request: None,
        };
        let waiting = channel.update_after_publish_ok(&publish_ok);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());

        // Act
        let reservation = within(channel.reserve_request_id()).await;

        // Assert
        assert_eq!(reservation.request_id(), 0);
    }

    #[tokio::test]
    async fn a_subscribe_ok_the_caller_gave_up_on_drops_the_objects_of_its_track_alias() {
        // Arrange
        let (_client, server) =
            spawn_connected_draft18_sessions("draft18-abandoned-subscribe-ok", "moqt").await;
        let session = server.subscriber().session;
        let track_alias = 5;
        notify_datagram(&session, track_alias).await;
        let scope = Scope {
            connection: session.connection(),
            session: session.clone(),
        };

        // Act
        OutgoingRequestTask::abandoned(&scope, subscribe_ok_response(track_alias)).await;
        let notification = notify_datagram(&session, track_alias).await;

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::Discarded),
            "{notification:?}"
        );
    }

    fn subscribe_ok_response(track_alias: u64) -> ResponseMessage {
        ResponseMessage::SubscribeOk(SubscribeOk {
            request_id: 0,
            track_alias,
            expires: 0,
            group_order: crate::object::GroupOrder::Ascending,
            content_exists: ContentExists::False,
            track_properties: Default::default(),
        })
    }

    async fn discarded_soon(session: &SessionContext, track_alias: u64) -> bool {
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            while !matches!(
                notify_datagram(session, track_alias).await,
                IncomingObjectNotification::Discarded
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn a_subscribe_ok_left_in_a_dropped_pending_response_drops_the_objects_of_its_alias() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-unread-subscribe-ok", "moqt").await;
        let session = client.subscriber().session;
        let track_alias = 5;
        notify_datagram(&session, track_alias).await;
        let (_connection, cancel) = awaiting_response(&client).await;
        let (response_sender, receiver) = tokio::sync::oneshot::channel();
        response_sender
            .send(Some(subscribe_ok_response(track_alias)))
            .unwrap();
        let pending = PendingResponse {
            receiver,
            handed_over: None,
            cancel,
        };

        // Act
        drop(pending);

        // Assert
        assert!(discarded_soon(&session, track_alias).await);
    }

    #[tokio::test]
    async fn a_subscribe_ok_dropped_after_its_receiver_was_registered_drops_its_objects() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-registered-subscribe-ok", "moqt").await;
        let session = client.subscriber().session;
        let track_alias = 5;
        let (connection, mut cancel) = awaiting_response(&client).await;
        let delivered = cancel.deliver(&subscribe_ok_response(track_alias));
        drop(cancel);
        session
            .register_data_receiver(&connection, 0, track_alias)
            .await
            .unwrap();

        // Act
        drop(delivered);

        // Assert
        assert!(discarded_soon(&session, track_alias).await);
    }

    async fn awaiting_response(client: &crate::Session) -> (Arc<Connection>, RequestCancel) {
        let connection = client.subscriber().session.connection();
        let (send_stream, _) = connection.transport.open_bi().await.unwrap();
        let stream = RequestStream::new(
            RequestStreamKind::Subscribe,
            Arc::new(StreamSender::new(send_stream)),
        );
        ControlChannel::of(&connection)
            .requests()
            .outgoing
            .insert(0, stream);
        let cancel = RequestCancel(CallerState::AwaitingResponse(SentRequest {
            connection: Arc::downgrade(&connection),
            request_id: 0,
        }));
        (connection, cancel)
    }

    fn is_open(connection: &Connection) -> bool {
        ControlChannel::of(connection)
            .requests()
            .outgoing
            .contains_key(&0)
    }

    #[tokio::test]
    async fn a_dropped_pending_response_cancels_its_request() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-pending-dropped", "moqt").await;
        let (connection, cancel) = awaiting_response(&client).await;

        // Act
        drop(cancel);

        // Assert
        assert!(!is_open(&connection));
    }

    #[tokio::test]
    async fn an_error_response_cancels_its_request() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-error-delivered", "moqt").await;
        let (connection, mut cancel) = awaiting_response(&client).await;

        // Act
        let delivered = cancel.deliver(&ResponseMessage::SubscribeError(RequestRejection {
            request_id: 0,
            code: RequestErrorCode::InternalError,
            reason: String::new(),
            redirect: None,
        }));

        // Assert
        assert!(!is_open(&connection));
        assert!(matches!(delivered.0, CallerState::Ended));
    }

    #[tokio::test]
    async fn an_accepted_success_response_keeps_its_request_open() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-success-accepted", "moqt").await;
        let (connection, mut cancel) = awaiting_response(&client).await;

        // Act
        let mut delivered = cancel.deliver(&subscribe_ok_response(5));
        drop(cancel);
        delivered.accept();
        drop(delivered);

        // Assert
        assert!(is_open(&connection));
    }

    #[tokio::test]
    async fn a_success_response_dropped_before_accept_cancels_its_request() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-success-dropped", "moqt").await;
        let (connection, mut cancel) = awaiting_response(&client).await;
        let delivered = cancel.deliver(&subscribe_ok_response(5));
        drop(cancel);
        let open_while_delivered = is_open(&connection);

        // Act
        drop(delivered);

        // Assert
        assert!(open_while_delivered);
        assert!(!is_open(&connection));
    }

    async fn subscribed(
        client: &crate::Session,
        server: &crate::Session,
        option: SubscribeOption,
    ) -> crate::Subscription {
        let (request, handler) = subscribe_requested(client, server, option).await;
        handler.ok(0, ContentExists::False).await.unwrap();
        request.await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn draft23_requests_are_answered_over_quic_and_web_transport() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) = connected_sessions_over(
                &format!("draft23-requests-{scheme}"),
                Version::Draft23,
                scheme,
            )
            .await;
            let namespace = TrackNamespace::from(["ns"]);
            let publisher = client.publisher();
            let mut subscriber = client.subscriber();

            // Act: PUBLISH_NAMESPACE and SUBSCRIBE_NAMESPACE
            let (announced, ()) = within(async {
                tokio::join!(publisher.publish_namespace(namespace.clone()), async {
                    let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                        panic!("{scheme}: expected PUBLISH_NAMESPACE");
                    };
                    handler.ok().await.unwrap();
                })
            })
            .await;
            within(subscribe_namespace_accepted(
                &client,
                &server,
                &["ns"],
                NamespaceInterest::Namespaces,
            ))
            .await;

            // Act: SUBSCRIBE, then REQUEST_UPDATE
            let (subscribed, subscribe) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        namespace.clone(),
                        TrackName::from("track"),
                        SubscribeOption::default()
                    ),
                    async {
                        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                            panic!("{scheme}: expected SUBSCRIBE");
                        };
                        handler.ok(0, ContentExists::False).await.unwrap();
                        handler
                    }
                )
            })
            .await;
            let subscription = subscribed.unwrap();
            let (updated, forward) = within(async {
                tokio::join!(subscriber.update_forward(&subscription, false), async {
                    let SessionEvent::SubscribeUpdate(handler) = next_event(&server).await else {
                        panic!("{scheme}: expected REQUEST_UPDATE");
                    };
                    handler.ok(None);
                    handler.forward()
                })
            })
            .await;

            // Act: FETCH
            let end = Location {
                group_id: 1,
                object_id: 0,
            };
            let (fetched, ()) = within(async {
                tokio::join!(
                    subscriber.fetch(
                        namespace.clone(),
                        TrackName::from("track"),
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        end,
                        FetchOption::default()
                    ),
                    async {
                        let SessionEvent::Fetch(handler) = next_event(&server).await else {
                            panic!("{scheme}: expected FETCH");
                        };
                        handler.ok(false, end).await.unwrap();
                    }
                )
            })
            .await;

            // Act: PUBLISH
            let track = published_track_between(client, server).await;

            // Act: GOAWAY
            track.server.go_away(String::new()).await.unwrap();
            let go_away = next_event(&track.client).await;

            // Assert
            assert_eq!(track.client.version(), Version::Draft23, "{scheme}");
            announced.unwrap();
            updated.unwrap();
            assert!(!forward, "{scheme}");
            assert_eq!(subscribe.track_name, "track", "{scheme}");
            assert_eq!(fetched.unwrap().end_location, end, "{scheme}");
            assert!(matches!(go_away, SessionEvent::GoAway(_)), "{scheme}");
        }
    }

    #[tokio::test]
    async fn sessions_offering_only_draft18_speak_draft18_over_quic_and_web_transport() {
        for scheme in SCHEMES {
            // Act
            let (client, server) =
                spawn_connected_draft18_sessions("draft18-negotiate", scheme).await;

            // Assert
            assert_eq!(
                client.publisher().session.connection().control.version(),
                Version::Draft18,
                "{scheme}"
            );
            assert_eq!(
                server.publisher().session.connection().control.version(),
                Version::Draft18,
                "{scheme}"
            );
        }
    }

    #[tokio::test]
    async fn a_published_track_delivers_its_subgroup_objects() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) =
                spawn_connected_draft18_sessions("draft18-publish", scheme).await;
            let track = published_track_between(client, server).await;
            let mut writer =
                TrackWriter::new(track.client.publisher().create_stream(&track.published), 3);

            // Act
            writer.start_group().await.unwrap();
            writer
                .write(Bytes::from_static(b"a"), vec![])
                .await
                .unwrap();
            writer
                .write(Bytes::from_static(b"b"), vec![])
                .await
                .unwrap();
            writer.finish().await.unwrap();
            let mut reader = subscribed_track_reader(&track.server, &track.accepted).await;
            let first = within(reader.next_object()).await.unwrap().unwrap();
            let second = within(reader.next_object()).await.unwrap().unwrap();

            // Assert
            assert_eq!((first.group_id, first.object_id), (3, 0), "{scheme}");
            assert_eq!(first.payload, Bytes::from_static(b"a"));
            assert_eq!((second.group_id, second.object_id), (3, 1), "{scheme}");
        }
    }

    #[tokio::test]
    async fn a_datagram_reaches_the_subscriber() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-datagram", "moqt").await;
        let track = published_track_between(client, server).await;

        // Act
        track
            .client
            .publisher()
            .create_datagram(&track.published)
            .send_object(&datagram_object())
            .await
            .unwrap();
        let object = next_datagram(&mut data_receiver(&track.server, &track.accepted).await).await;

        // Assert
        assert_eq!(object, datagram_object());
    }

    #[tokio::test]
    async fn publish_done_after_the_subscriber_stopped_the_request_stream_succeeds() {
        for scheme in SCHEMES {
            // Arrange: the subscriber's STOP_SENDING has arrived while its half stays open
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-publish-done-stopped-{scheme}"),
                scheme,
            )
            .await;
            let (request, handler) =
                subscribe_requested(&client, &server, SubscribeOption::default()).await;
            let request_id = handler.request_id();
            let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
            let subscription = request.await.unwrap().unwrap();
            ControlChannel::of(&client.publisher().session.connection())
                .requests()
                .outgoing
                .get(&subscription.request_id())
                .unwrap()
                .reader_stop
                .notify_one();
            let request_sender = ControlChannel::of(&server.publisher().session.connection())
                .requests()
                .incoming
                .get(&request_id)
                .unwrap()
                .sender
                .clone();
            let stopped = tokio::time::timeout(HANDSHAKE_TIMEOUT, request_sender.stopped()).await;
            assert!(matches!(stopped, Ok(Some(_))), "{scheme}: {stopped:?}");

            // Act
            let ended = server
                .publisher()
                .publish_done(
                    &handler.into_subscription(track_alias),
                    PublishDoneCode::TrackEnded,
                    0,
                    "done".into(),
                )
                .await;

            // Assert
            assert!(ended.is_ok(), "{scheme}: {ended:?}");
        }
    }

    #[tokio::test]
    async fn a_subscription_is_answered_ended_and_unsubscribed_on_its_stream() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-subscribe", "moqt").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;

        // Act
        let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
        let subscription = request.await.unwrap().unwrap();
        server
            .publisher()
            .publish_done(
                &handler.into_subscription(track_alias),
                PublishDoneCode::TrackEnded,
                0,
                "done".into(),
            )
            .await
            .unwrap();
        let done = next_event(&client).await;

        // Assert
        assert_eq!(subscription.track_alias(), track_alias);
        let SessionEvent::PublishDone(done) = done else {
            panic!("expected PUBLISH_DONE, got {done:?}");
        };
        assert_eq!(done.request_id(), subscription.request_id());
        assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
    }

    #[tokio::test]
    async fn a_subscription_stream_is_not_read_past_its_publish_done() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-done-final", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = incoming_stream(&server, subscription.request_id());
        let publish_done = messages::encode_publish_done(
            Revision::Draft18,
            PublishDoneCode::TrackEnded,
            0,
            "done",
        )
        .unwrap();

        // Act
        stream.sender.send(&publish_done).await.unwrap();
        stream.sender.send(&publish_done).await.unwrap();
        let event = next_event(&client).await;
        let later = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            client.receive_event(),
        )
        .await;

        // Assert: §10.11 PUBLISH_DONE is the final message, so the second one is never read
        assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");
        assert!(later.is_err(), "no second PUBLISH_DONE: {later:?}");
        assert!(
            ControlChannel::of(&client.publisher().session.connection())
                .requests()
                .outgoing
                .is_empty()
        );
    }

    #[tokio::test]
    async fn unsubscribing_resets_the_stream_and_reaches_the_publisher_as_unsubscribe() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-unsubscribe", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;

        // Act
        client
            .subscriber()
            .unsubscribe(&subscription)
            .await
            .unwrap();
        let event = next_event(&server).await;

        // Assert
        let SessionEvent::Unsubscribe(unsubscribe) = event else {
            panic!("expected UNSUBSCRIBE, got {event:?}");
        };
        assert_eq!(unsubscribe.subscribe_id(), subscription.request_id());
    }

    #[tokio::test]
    async fn a_rejected_subscribe_fails_with_its_code() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-rejected", "moqt").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;

        // Act
        handler
            .error(RequestErrorCode::TrackDoesNotExist, "no such track".into())
            .await
            .unwrap();
        let result = request.await.unwrap();

        // Assert
        assert!(
            matches!(
                &result,
                Err(RequestFailure::Rejected {
                    code: RequestErrorCode::TrackDoesNotExist,
                    ..
                })
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_subscribe_with_an_empty_namespace_field_fails_and_leaves_the_session_open() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-empty-namespace-field", "moqt").await;

        // Act
        let refused = client
            .subscriber()
            .subscribe(
                TrackNamespace::from(["live", "", "room"]),
                "video".into(),
                SubscribeOption::default(),
            )
            .await;
        subscribed(&client, &server, SubscribeOption::default()).await;

        // Assert
        assert!(
            matches!(refused, Err(RequestFailure::ProtocolViolation(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_subscribe_with_33_namespace_fields_fails_and_leaves_the_session_open() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-33-namespace-fields", "moqt").await;
        let namespace = TrackNamespace::from(["n"; 33]);

        // Act
        let refused = client
            .subscriber()
            .subscribe(namespace, "video".into(), SubscribeOption::default())
            .await;
        subscribed(&client, &server, SubscribeOption::default()).await;

        // Assert
        assert!(
            matches!(refused, Err(RequestFailure::ProtocolViolation(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_fetch_returns_its_objects() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-fetch", "moqt").await;
        let end = location(2, 0);
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    end,
                    FetchOption::default(),
                )
                .await
        });
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };
        let objects: Vec<Object> = (0..3)
            .map(|index| Object {
                location: location(index / 2, index % 2),
                forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
                publisher_priority: 128,
                status: ObjectStatus::Normal,
                extension_headers: Default::default(),
                payload: Bytes::from(vec![index as u8 + 1]),
                ends_group: false,
            })
            .collect();

        // Act
        handler.ok(false, end).await.unwrap();
        let sender = server
            .publisher()
            .create_fetch_stream(handler.request_id)
            .await
            .unwrap();
        for object in &objects {
            sender.send_object(object).await.unwrap();
        }
        sender.close().await.unwrap();
        let fetch_handle = request.await.unwrap().unwrap();
        let mut receiver = client
            .subscriber()
            .accept_fetch_receiver(&fetch_handle)
            .await
            .unwrap();
        let received = read_fetch_objects(&mut receiver).await;

        // Assert
        assert_eq!(received, objects);
        assert!(matches!(
            within(receiver.receive()).await.unwrap(),
            Fetch::End
        ));
    }

    const SEQUENTIAL_FETCHES: usize = 1010;

    #[tokio::test]
    async fn completed_fetches_release_their_request_streams() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-fetch-release-{scheme}"),
                scheme,
            )
            .await;
            let end = location(0, 1);
            let object = Object {
                location: location(0, 0),
                forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
                publisher_priority: 128,
                status: ObjectStatus::Normal,
                extension_headers: Default::default(),
                payload: Bytes::from_static(b"o"),
                ends_group: false,
            };
            let answering = tokio::spawn(async move {
                for _ in 0..SEQUENTIAL_FETCHES {
                    let SessionEvent::Fetch(handler) = next_event(&server).await else {
                        panic!("expected FETCH");
                    };
                    handler.ok(false, end).await.unwrap();
                    let sender = server
                        .publisher()
                        .create_fetch_stream(handler.request_id)
                        .await
                        .unwrap();
                    sender.send_object(&object).await.unwrap();
                    sender.close().await.unwrap();
                }
                let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                    panic!("expected SUBSCRIBE");
                };
                handler.ok(0, ContentExists::False).await.unwrap();
                server
            });
            let mut subscriber = client.subscriber();

            // Act
            for index in 0..SEQUENTIAL_FETCHES {
                let handle = tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    subscriber.fetch(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        location(0, 0),
                        end,
                        FetchOption::default(),
                    ),
                )
                .await
                .unwrap_or_else(|_| panic!("{scheme}: FETCH {index} was not answered"))
                .unwrap();
                let mut receiver = subscriber.accept_fetch_receiver(&handle).await.unwrap();
                assert_eq!(read_fetch_objects(&mut receiver).await.len(), 1);
            }
            let subscription = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                subscriber.subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default(),
                ),
            )
            .await;

            // Assert: only the subscription keeps a request stream
            assert!(matches!(subscription, Ok(Ok(_))), "{scheme}");
            let server = answering.await.unwrap();
            assert_eq!(
                ControlChannel::of(&client.publisher().session.connection())
                    .requests()
                    .outgoing
                    .len(),
                1,
                "{scheme}"
            );
            assert_eq!(
                ControlChannel::of(&server.publisher().session.connection())
                    .requests()
                    .incoming
                    .len(),
                1,
                "{scheme}"
            );
        }
    }

    async fn fetch_with_open_response(
        client: &crate::Session,
        server: &crate::Session,
    ) -> (
        crate::Subscriber,
        FetchDataReceiver,
        FetchHandler,
        FetchDataSender,
    ) {
        let end = location(1, 0);
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            let handle = subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    end,
                    FetchOption::default(),
                )
                .await
                .unwrap();
            let receiver = subscriber.accept_fetch_receiver(&handle).await.unwrap();
            (subscriber, receiver)
        });
        let SessionEvent::Fetch(handler) = next_event(server).await else {
            panic!("expected FETCH");
        };
        handler.ok(false, end).await.unwrap();
        let sender = server
            .publisher()
            .create_fetch_stream(handler.request_id)
            .await
            .unwrap();
        let (subscriber, receiver) = request.await.unwrap();
        (subscriber, receiver, handler, sender)
    }

    #[tokio::test]
    async fn a_fetch_response_reports_an_unknown_range_and_goes_on() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-unknown-range", "moqt").await;
        let (_subscriber, mut receiver, _handler, sender) =
            fetch_with_open_response(&client, &server).await;
        let object = |group_id| Object {
            location: Location {
                group_id,
                object_id: 0,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: Default::default(),
            payload: Bytes::from_static(b"o"),
            ends_group: false,
        };
        let unknown_through = location(2, u64::MAX);

        // Act
        sender.send_object(&object(0)).await.unwrap();
        let reported = sender
            .report_gap(&[(unknown_through, RangeStatus::Unknown)])
            .await
            .unwrap();
        sender.send_object(&object(3)).await.unwrap();
        sender.close().await.unwrap();
        let mut received = Vec::new();
        loop {
            let fetched = within(receiver.receive()).await.unwrap();
            let end = fetched == Fetch::End;
            received.push(fetched);
            if end {
                break;
            }
        }

        // Assert: §11.4.4.2
        assert_eq!(reported, UnknownRange::Marked);
        assert_eq!(
            received,
            vec![
                Fetch::Object(object(0)),
                Fetch::UnknownRange {
                    last: unknown_through,
                    status: RangeStatus::Unknown,
                },
                Fetch::Object(object(3)),
                Fetch::End,
            ]
        );
    }

    #[tokio::test]
    async fn an_unknown_range_ending_in_the_group_of_the_last_object_resets_after_the_objects_sent()
    {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-unknown-same-group", "moqt").await;
        let (_subscriber, mut receiver, _handler, sender) =
            fetch_with_open_response(&client, &server).await;
        let object = |object_id| Object {
            location: Location {
                group_id: 0,
                object_id,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: Default::default(),
            payload: Bytes::from_static(b"o"),
            ends_group: false,
        };

        // Act: the rest of group 0 stays unknown, as when a fill stalls there.
        // The objects are read first: RESET_STREAM lets the receiver discard
        // what it has not read (RFC 9000 §3.2)
        sender.send_object(&object(0)).await.unwrap();
        sender.send_object(&object(1)).await.unwrap();
        let first = within(receiver.receive()).await.unwrap();
        let second = within(receiver.receive()).await.unwrap();
        let reported = sender
            .report_gap(&[(location(0, u64::MAX), RangeStatus::Unknown)])
            .await
            .unwrap();
        let end = within(receiver.receive()).await;

        // Assert: §11.4.4.2 cannot end a range in the prior object's group, so
        // the response is reset with UNKNOWN_OBJECT_STATUS (§10.12) after the
        // objects already sent
        assert_eq!(
            (first, second),
            (Fetch::Object(object(0)), Fetch::Object(object(1)))
        );
        assert_eq!(reported, UnknownRange::Reset);
        let error = end.expect_err("the response is reset");
        assert!(
            error.to_string().contains("stream reset by peer"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn rejecting_a_fetch_whose_response_stream_is_open_resets_that_stream() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-error-resets-response", "moqt").await;
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    location(1, 0),
                    FetchOption::default(),
                )
                .await
                .map(drop)
        });
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };
        let sender = server
            .publisher()
            .create_fetch_stream(handler.request_id)
            .await
            .unwrap();
        let object = Object {
            location: location(0, 0),
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: Default::default(),
            payload: Bytes::from_static(b"o"),
            ends_group: false,
        };

        // Act
        handler
            .error(RequestErrorCode::InternalError, "rejected".into())
            .await
            .unwrap();
        let sent = sender.send_object(&object).await;

        // Assert: §5.2 no FETCH object follows the REQUEST_ERROR; ClosedStream is this side's own reset
        let error = sent.expect_err("the response stream is reset");
        assert!(
            matches!(
                error.downcast_ref::<TransportSendError>(),
                Some(TransportSendError::ClosedStream)
            ),
            "{error:#}"
        );
        assert!(request.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn dropping_a_fetch_receiver_before_the_end_cancels_the_fetch() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-receiver-dropped", "moqt").await;
        let (_subscriber, receiver, _handler, _sender) =
            fetch_with_open_response(&client, &server).await;

        // Act
        drop(receiver);
        let event = next_event(&server).await;

        // Assert: §3.3.2
        assert!(matches!(event, SessionEvent::FetchCancel(_)), "{event:?}");
    }

    #[tokio::test]
    async fn cancelling_a_fetch_stops_its_request_stream() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) =
                spawn_connected_draft18_sessions(&format!("draft18-fetch-stop-{scheme}"), scheme)
                    .await;
            let (_subscriber, receiver, handler, _sender) =
                fetch_with_open_response(&client, &server).await;
            // Arrange: taken out of the registry, so the publisher leaves the stream to the test
            let request_stream = ControlChannel::of(&server.publisher().session.connection())
                .requests()
                .incoming
                .remove(&handler.request_id)
                .unwrap();
            let request_ok = messages::encode_empty_request_ok(Revision::Draft18).unwrap();

            // Act
            drop(receiver);
            let refused = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                loop {
                    if let Err(error) = request_stream.sender.send(&request_ok).await {
                        return error;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await;

            // Assert: §5.2 STOP_SENDING with CANCELLED (§3.3.3)
            assert!(
                matches!(refused, Ok(TransportSendError::Stopped { code: Some(0x1) })),
                "{scheme}: {refused:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_fetch_receiver_dropped_outside_a_runtime_does_not_panic() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-receiver-off-runtime", "moqt").await;
        let (_subscriber, receiver, _handler, _sender) =
            fetch_with_open_response(&client, &server).await;

        // Act
        let dropped = std::thread::spawn(move || drop(receiver)).join();

        // Assert
        assert!(dropped.is_ok());
    }

    #[tokio::test]
    async fn a_fetch_sender_dropped_unended_releases_the_request_stream() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-sender-dropped", "moqt").await;
        let (_subscriber, mut receiver, _handler, sender) =
            fetch_with_open_response(&client, &server).await;

        // Act
        drop(sender);
        let received = tokio::time::timeout(HANDSHAKE_TIMEOUT, receiver.receive()).await;
        let released = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            while !ControlChannel::of(&server.publisher().session.connection())
                .requests()
                .incoming
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;

        // Assert: an unfinished response is reset, not ended with FIN (§5.2)
        assert!(matches!(received, Ok(Err(_))), "{received:?}");
        assert!(released.is_ok());
    }

    #[tokio::test]
    async fn a_fetch_stream_for_a_subscribe_leaves_the_subscribe_open() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-stream-for-subscribe", "moqt").await;
        let (_subscription, handler) =
            subscribed_with_track_properties(&client, &server, 4, &[]).await;

        // Act
        send_raw_stream(
            &server,
            &Version::Draft18
                .encode_fetch_header(handler.request_id())
                .unwrap(),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Assert: only a FETCH's own response stream ends its request
        assert!(
            ControlChannel::of(&client.publisher().session.connection())
                .requests()
                .outgoing
                .contains_key(&handler.request_id())
        );
    }

    async fn draft23_sessions(name: &str) -> (crate::Session, crate::Session) {
        connected_sessions_over(name, Version::Draft23, "moqt").await
    }

    /// A client's PUBLISH that waits for the server's answer, and the handler
    /// the server answers it with.
    async fn draft23_pending_publish(
        client: &crate::Session,
        server: &crate::Session,
    ) -> (
        tokio::task::JoinHandle<Result<crate::Subscription, RequestFailure>>,
        crate::publish::PublishHandler,
    ) {
        let publisher = client.publisher();
        let publishing = tokio::spawn(async move {
            publisher
                .publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default(),
                )
                .await
        });
        let SessionEvent::Publish(handler) = next_event(server).await else {
            panic!("expected PUBLISH");
        };
        (publishing, handler)
    }

    #[tokio::test]
    async fn draft23_publish_ok_with_nothing_to_change_takes_no_request_id() {
        // Arrange: the server's next Request ID is held, as by a SUBSCRIBE of
        // its own that waits for stream credit
        let (client, server) = draft23_sessions("draft23-publish-ok-unchanged").await;
        let (publishing, handler) = draft23_pending_publish(&client, &server).await;
        let connection = server.subscriber().session.connection();
        let _held = connection.control.reserve_request_id().await.unwrap();

        // Act
        let accepted = within(handler.ok(
            128,
            crate::modules::test_support::live_filter(Version::Draft23),
            true,
        ))
        .await;

        // Assert
        accepted.unwrap();
        within(publishing).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn draft23_publish_ok_succeeds_when_the_track_ends_before_its_update() {
        // Arrange: the held Request ID keeps the REQUEST_UPDATE after
        // PUBLISH_OK unsent until the publisher has ended the track
        let (client, server) = draft23_sessions("draft23-publish-ok-ended").await;
        let (publishing, handler) = draft23_pending_publish(&client, &server).await;
        let connection = server.subscriber().session.connection();
        let held = connection.control.reserve_request_id().await.unwrap();
        let ending = async {
            let published = publishing.await.unwrap().unwrap();
            client
                .publisher()
                .publish_done(&published, PublishDoneCode::TrackEnded, 0, String::new())
                .await
                .unwrap();
            let channel = ControlChannel::of(&connection);
            while channel
                .requests()
                .incoming
                .contains_key(&handler.request_id)
            {
                tokio::task::yield_now().await;
            }
            drop(held);
        };

        // Act: LargestObject differs from the default, so an update follows
        let (accepted, ()) = within(async {
            tokio::join!(handler.ok(128, FilterType::LargestObject, true), ending)
        })
        .await;

        // Assert
        accepted.unwrap();
    }

    /// Sends the draft-23 request `encode` builds on a stream of its own.
    async fn raw_draft23_request(
        requester: &crate::Session,
        encode: impl FnOnce(u64) -> anyhow::Result<BytesMut>,
    ) -> (StreamSender, MessageReceiver) {
        let connection = requester.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let request = encode(connection.control.take_request_id().await).unwrap();
        sender.send(&request).await.unwrap();
        (
            sender,
            MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft23)),
        )
    }

    fn raw_track_request(request_id: u64) -> Subscribe {
        Subscribe {
            request_id,
            track_namespace: TrackNamespace::from(["ns"]),
            track_name: TrackName::from("track"),
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: true,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
            range_filters: Default::default(),
        }
    }

    #[tokio::test]
    async fn a_draft23_publish_ok_updates_only_what_differs_from_the_publish() {
        // Arrange: a PUBLISH with a priority, a filter and a delivery timeout
        let (client, server) = draft23_sessions("draft23-publish-ok-update").await;
        let (_sender, mut receiver) = raw_draft23_request(&client, |request_id| {
            let mut payload = BytesMut::new();
            codec::put_vi64(&mut payload, request_id);
            codec::put_full_track_name(
                &mut payload,
                &TrackNamespace::from(["ns"]),
                &TrackName::from("track"),
            )?;
            codec::put_vi64(&mut payload, 4);
            parameters::put_parameters(
                Revision::Draft23,
                &mut payload,
                &[
                    parameters::Parameter::ObjectDeliveryTimeout(500),
                    parameters::Parameter::SubscriberPriority(7),
                    parameters::Parameter::LocationFilter(parameters::LocationFilter::NextObject),
                ],
            )?;
            messages::frame(Revision::Draft23, messages::PUBLISH, &payload)
        })
        .await;
        let SessionEvent::Publish(handler) = next_event(&server).await else {
            panic!("expected PUBLISH");
        };

        // Act: accept with the published filter and the default priority
        handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .unwrap();
        let accepted = within(receiver.receive()).await;
        let update = within(receiver.receive()).await;

        // Assert: §9.8; only the priority differs from what the PUBLISH carried
        assert!(
            matches!(accepted, Ok(Some(messages::Message::RequestOk(_)))),
            "{accepted:?}"
        );
        let Ok(Some(messages::Message::RequestUpdate(update))) = update else {
            panic!("expected REQUEST_UPDATE, got {update:?}");
        };
        assert_eq!(
            update.parameters,
            vec![parameters::Parameter::SubscriberPriority(128)]
        );
    }

    #[tokio::test]
    async fn a_draft23_goaway_from_the_sender_of_a_request_closes_the_session() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-requester-goaway").await;
        let (sender, _receiver) =
            raw_draft23_request(&client, |id| RawRequest::Subscribe.encode(id)).await;
        let SessionEvent::Subscribe(_handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE");
        };
        let go_away = messages::encode_go_away(
            Revision::Draft23,
            &messages::GoAwayMessage {
                new_session_uri: String::new(),
                request_id: None,
            },
        )
        .unwrap();

        // Act
        sender.send(&go_away).await.unwrap();

        // Assert: §9.2 PROTOCOL_VIOLATION
        assert_eq!(
            close_code(&client, DISCONNECT_TIMEOUT).await,
            Some(Some(0x3))
        );
    }

    #[tokio::test]
    async fn a_draft23_request_stream_finished_before_its_response_fails_that_request_only() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-first-fin").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;

        // Act
        incoming_stream(&server, handler.request_id())
            .sender
            .close()
            .await
            .unwrap();
        let failure = within(request).await.unwrap().unwrap_err();

        // Assert: §6.4.2.2; the session still takes the next request
        assert_eq!(failure.code(), RequestErrorCode::InternalError, "{failure}");
        let cancelled = next_event(&server).await;
        assert!(
            matches!(cancelled, SessionEvent::Unsubscribe(_)),
            "{cancelled:?}"
        );
        subscribed(&client, &server, SubscribeOption::default()).await;
    }

    fn raw_request_ok(
        parameters: &[parameters::Parameter],
        track_properties: &[KeyValuePair],
    ) -> BytesMut {
        let mut payload = BytesMut::new();
        parameters::put_parameters(Revision::Draft23, &mut payload, parameters).unwrap();
        codec::put_key_value_pairs(&mut payload, track_properties).unwrap();
        messages::frame(Revision::Draft23, messages::REQUEST_OK, &payload).unwrap()
    }

    #[tokio::test]
    async fn a_draft23_request_ok_holding_what_its_request_does_not_take_closes_the_session() {
        let largest = [parameters::Parameter::LargestObject(location(1, 0))];
        let properties = [KeyValuePair {
            key: 0x30,
            value: VariantType::Even(1),
        }];
        let cases: [(_, &[_], &[_], u32); 2] = [
            ("PUBLISH_OK", &[], &properties, 0x301),
            ("PUBLISH_NAMESPACE_OK", &largest, &[], 0x305),
        ];
        for (request, parameters, track_properties, code) in cases {
            // Arrange
            let (client, server) = draft23_sessions("draft23-request-ok-scope").await;
            let publisher = client.publisher();
            let requesting = tokio::spawn(async move {
                match request {
                    "PUBLISH_OK" => publisher
                        .publish(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            PublishOption::default(),
                        )
                        .await
                        .map(drop),
                    _ => publisher
                        .publish_namespace(TrackNamespace::from(["ns"]))
                        .await
                        .map(drop),
                }
            });
            let request_id = match next_event(&server).await {
                SessionEvent::Publish(handler) => handler.request_id,
                SessionEvent::PublishNamespace(handler) => handler.request_id(),
                event => panic!("{request}: {event:?}"),
            };

            // Act
            incoming_stream(&server, request_id)
                .sender
                .send(&raw_request_ok(parameters, track_properties))
                .await
                .unwrap();

            // Assert: §9.3
            assert_eq!(
                close_code(&server, DISCONNECT_TIMEOUT).await,
                Some(Some(code)),
                "{request}"
            );
            assert!(within(requesting).await.unwrap().is_err(), "{request}");
        }
    }

    #[tokio::test]
    async fn draft23_control_messages_close_with_the_code_their_rule_names() {
        let subscribe = |namespace: &[u8], name: &[u8], parameters: &[u8]| {
            let mut payload = BytesMut::new();
            codec::put_vi64(&mut payload, 0);
            codec::put_vi64(&mut payload, 1);
            codec::put_vi64(&mut payload, namespace.len() as u64);
            payload.extend_from_slice(namespace);
            codec::put_vi64(&mut payload, name.len() as u64);
            payload.extend_from_slice(name);
            payload.extend_from_slice(parameters);
            (messages::SUBSCRIBE, payload)
        };
        let publish = |properties: &[u8]| {
            let mut payload = BytesMut::from(&b"\x00\x01\x02ns\x01t\x05\x00"[..]);
            payload.extend_from_slice(properties);
            (messages::PUBLISH, payload)
        };
        // Track Property 0x41 with a Length of 65536
        let mut long_property = BytesMut::from(&[0x41u8][..]);
        codec::put_vi64(&mut long_property, 65536);
        for (rule, (message_type, payload), code) in [
            (
                "GROUP_ORDER 9, §9.19.8",
                subscribe(b"ns", b"t", &[1, 0x22, 9]),
                0x305,
            ),
            (
                "a 5000 byte Track Namespace, §8.7",
                subscribe(&[b'n'; 5000], b"t", &[0]),
                0x401,
            ),
            (
                "a 5000 byte Full Track Name, §8.7",
                subscribe(b"ns", &[b't'; 5000], &[0]),
                0x401,
            ),
            (
                "a Property of 65536 bytes, §8.3",
                publish(&long_property),
                0x401,
            ),
            (
                "DEFAULT_PUBLISHER_PRIORITY 256, §10.4",
                publish(&[0x0E, 0x81, 0x00]),
                0x6,
            ),
            (
                "DEFAULT_PUBLISHER_GROUP_ORDER 3, §10.5",
                publish(&[0x22, 0x03]),
                0x6,
            ),
            ("DYNAMIC_GROUPS 2, §10.6", publish(&[0x30, 0x02]), 0x6),
        ] {
            // Arrange
            let (client, _server) = draft23_sessions("draft23-control-close-code").await;

            // Act
            let _request = raw_draft23_request(&client, |_| {
                messages::frame(Revision::Draft23, message_type, &payload)
            })
            .await;
            let closed = close_code(&client, DISCONNECT_TIMEOUT).await;

            // Assert
            assert_eq!(closed, Some(Some(code)), "{rule}");
        }
    }

    #[tokio::test]
    async fn draft23_datagrams_close_with_the_code_their_rule_names() {
        // Type Flags, Track Alias, Group ID, Object ID, Priority, then as the
        // flags say
        for (rule, datagram, code) in [
            (
                "STATUS with END_OF_GROUP, §11.2.1",
                &[0x22u8, 5, 0, 0, 0, 0][..],
                0x200,
            ),
            (
                "PROPERTIES with a Length of 0, §11.2.1",
                &[0x01, 5, 0, 0, 0, 0, b'x'],
                0x201,
            ),
            (
                "properties overrunning their Length, §11.1.2",
                &[0x01, 5, 0, 0, 0, 1, 0x0C],
                0x201,
            ),
            ("a datagram cut short, §12.2", &[0x00, 5, 0], 0x201),
            (
                "End of Group with a property, §11.2.1",
                &[0x21, 5, 0, 0, 0, 2, 0x0C, 1, 3],
                0x202,
            ),
        ] {
            // Arrange
            let (client, _server) = draft23_sessions("draft23-datagram-close-code").await;

            // Act
            client
                .subscriber()
                .session
                .connection()
                .transport
                .send_datagram(BytesMut::from(datagram))
                .unwrap();
            let closed = close_code(&client, DISCONNECT_TIMEOUT).await;

            // Assert
            assert_eq!(closed, Some(Some(code)), "{rule}");
        }
    }

    #[tokio::test]
    async fn a_refused_draft23_update_is_still_checked() {
        // Arrange: a REQUEST_UPDATE with a relative start group, which is refused
        let refused_update = |request_id| {
            let mut payload = BytesMut::new();
            codec::put_vi64(&mut payload, request_id);
            parameters::put_parameters(
                Revision::Draft23,
                &mut payload,
                &[parameters::Parameter::LocationFilter(
                    parameters::LocationFilter::RelativeStart(2),
                )],
            )
            .unwrap();
            messages::frame(Revision::Draft23, messages::REQUEST_UPDATE, &payload).unwrap()
        };
        // Its own Request ID again, then one on a TRACK_STATUS stream
        for (request, update_id, code) in [
            (RawRequest::Subscribe, Some(0), 0x4),
            (RawRequest::TrackStatus, None, 0x303),
        ] {
            let (client, server) = draft23_sessions("draft23-refused-update").await;
            let (sender, _receiver) = raw_draft23_request(&client, |id| request.encode(id)).await;
            let _event = next_event(&server).await;
            let update_id = match update_id {
                Some(used) => used,
                None => {
                    client
                        .publisher()
                        .session
                        .connection()
                        .control
                        .take_request_id()
                        .await
                }
            };

            // Act
            sender.send(&refused_update(update_id)).await.unwrap();

            // Assert: §6.4.2.1 INVALID_REQUEST_ID, §9.5 UNEXPECTED_MESSAGE
            assert_eq!(
                close_code(&client, DISCONNECT_TIMEOUT).await,
                Some(Some(code)),
                "{request:?}"
            );
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum RawRequest {
        Subscribe,
        TrackStatus,
        PublishNamespace,
        SubscribeNamespace,
        SubscribeTracks,
        Fetch,
    }

    impl RawRequest {
        fn encode(self, request_id: u64) -> anyhow::Result<BytesMut> {
            let revision = Revision::Draft23;
            let namespaces = SubscribeNamespace {
                request_id,
                track_namespace_prefix: TrackNamespace::from(["ns"]),
                authorization_token: vec![],
                trace_context: None,
            };
            match self {
                Self::Subscribe => {
                    messages::encode_subscribe(revision, &raw_track_request(request_id))
                }
                Self::TrackStatus => {
                    messages::encode_track_status(revision, &raw_track_request(request_id))
                }
                Self::PublishNamespace => messages::encode_publish_namespace(
                    revision,
                    &PublishNamespace {
                        request_id,
                        track_namespace: TrackNamespace::from(["ns"]),
                        authorization_token: vec![],
                        trace_context: None,
                    },
                ),
                Self::SubscribeNamespace => {
                    messages::encode_subscribe_namespace(revision, &namespaces)
                }
                Self::SubscribeTracks => {
                    messages::encode_subscribe_tracks(revision, &namespaces, &Default::default())
                }
                Self::Fetch => messages::encode_fetch(
                    revision,
                    &FetchMessage {
                        request_id,
                        subscriber_priority: 128,
                        group_order: GroupOrder::Ascending,
                        fetch_params: FetchParams::Standalone {
                            track_namespace: TrackNamespace::from(["ns"]),
                            track_name: TrackName::from("track"),
                            start_location: Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            end_location: Location {
                                group_id: 1,
                                object_id: 0,
                            },
                        },
                        authorization_tokens: vec![],
                        fill_timeout: None,
                        trace_context: None,
                        range_filters: Default::default(),
                    },
                ),
            }
        }
    }

    #[tokio::test]
    async fn a_draft23_requester_fin_leaves_its_request_open_until_stop_sending() {
        use RawRequest::{
            PublishNamespace as Announce, Subscribe as Track, SubscribeNamespace as Namespaces,
            SubscribeTracks as Tracks, TrackStatus as Status,
        };
        let (fin_read, _logging) = requester_fin_read();
        for request in [Track, Status, Announce, Namespaces, Tracks] {
            // Arrange
            let (client, server) = draft23_sessions("draft23-requester-fin").await;
            let (sender, mut receiver) =
                raw_draft23_request(&client, |id| request.encode(id)).await;

            // Act: FIN, then the answer once the FIN was read
            sender.close().await.unwrap();
            let event = next_event(&server).await;
            within(fin_read.notified()).await;
            match event {
                SessionEvent::Subscribe(handler) => {
                    handler.ok(0, ContentExists::False).await.map(drop).unwrap();
                }
                SessionEvent::TrackStatus(handler) => {
                    handler
                        .error(RequestErrorCode::TrackDoesNotExist, "no".into())
                        .await
                        .unwrap();
                }
                SessionEvent::PublishNamespace(handler) => handler.ok().await.unwrap(),
                SessionEvent::SubscribeNameSpace(handler) => handler.ok().await.unwrap(),
                event => panic!("{request:?}: {event:?}"),
            }
            let response = within(receiver.receive()).await;

            // Assert: §6.4.2.2 the FIN cancels nothing
            assert!(matches!(response, Ok(Some(_))), "{request:?}: {response:?}");
            if let RawRequest::TrackStatus = request {
                continue;
            }

            // Act: §6.4.2.3 STOP_SENDING is what still cancels
            receiver.stop(super::cancelled());
            let ended = next_event(&server).await;

            // Assert
            assert!(
                matches!(
                    (request, &ended),
                    (Track, SessionEvent::Unsubscribe(_))
                        | (Announce, SessionEvent::PublishNamespaceDone(_))
                        | (Namespaces | Tracks, SessionEvent::UnsubscribeNamespace(_))
                ),
                "{request:?}: {ended:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_draft23_publisher_fin_before_publish_done_fails_its_publish() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-publish-early-fin").await;
        let (sender, mut receiver) = raw_publish(&client, 4, &[]).await;
        let SessionEvent::Publish(_handler) = next_event(&server).await else {
            panic!("expected PUBLISH");
        };

        // Act
        sender.close().await.unwrap();
        let event = next_event(&server).await;
        let ended = within(receiver.receive()).await;

        // Assert: §6.4.2.2; the subscriber cancels it rather than finishing its half
        assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");
        assert!(
            matches!(
                ended,
                Err(StreamReceiveError::Closed(ReadError::Reset(code))) if code == super::cancelled()
            ),
            "{ended:?}"
        );
    }

    #[tokio::test]
    async fn a_draft23_subscriber_fin_leaves_its_publish_open_until_stop_sending() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-publish-subscriber-fin").await;
        let track = published_track_between(client, server).await;
        let request_id = track.published.request_id();
        let subscriber_stream = incoming_stream(&track.server, request_id);

        let (fin_read, _logging) = logged("subscriber finished its PUBLISH stream");

        // Act: the subscriber FINs, then STOP_SENDING once the publisher read the FIN
        subscriber_stream.sender.close().await.unwrap();
        within(fin_read.notified()).await;
        subscriber_stream.reader_stop.notify_one();
        let event = next_event(&track.client).await;

        // Assert: §6.4.2.2, §3.1.2; the FIN was read and ended nothing
        assert!(matches!(event, SessionEvent::Unsubscribe(_)), "{event:?}");
    }

    #[tokio::test]
    async fn a_draft23_publisher_fin_without_publish_done_fails_the_subscription_with_a_reset() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-subscribe-early-fin").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;
        let request_id = handler.request_id();
        handler.ok(0, ContentExists::False).await.unwrap();
        let _subscription = request.await.unwrap().unwrap();

        // Act
        incoming_stream(&server, request_id)
            .sender
            .close()
            .await
            .unwrap();
        let failed = next_event(&client).await;
        let cancelled = next_event(&server).await;

        // Assert: the server reads a reset, as a FIN would cancel nothing
        assert!(matches!(failed, SessionEvent::PublishDone(_)), "{failed:?}");
        assert!(
            matches!(cancelled, SessionEvent::Unsubscribe(_)),
            "{cancelled:?}"
        );
    }

    #[tokio::test]
    async fn draft23_ending_a_namespace_already_accepted_resets_its_stream() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-namespace-cancel").await;
        let (_sender, mut receiver) =
            raw_draft23_request(&client, |id| RawRequest::PublishNamespace.encode(id)).await;
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        handler.ok().await.unwrap();
        let accepted = within(receiver.receive()).await;

        // Act
        server
            .publisher()
            .publish_namespace_cancel(
                TrackNamespace::from(["ns"]),
                RequestErrorCode::Unauthorized,
                "no longer".to_string(),
            )
            .await
            .unwrap();
        let ended = within(receiver.receive()).await;

        // Assert: §6.4.2.3
        assert!(
            matches!(accepted, Ok(Some(messages::Message::RequestOk(_)))),
            "{accepted:?}"
        );
        assert!(
            matches!(ended, Err(StreamReceiveError::Closed(ReadError::Reset(_)))),
            "{ended:?}"
        );
    }

    #[tokio::test]
    async fn draft23_each_request_this_side_ends_reaches_the_peer() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-local-ends").await;
        let namespace = TrackNamespace::from(["ns"]);

        // Act / Assert: SUBSCRIBE, dropped before its response
        let (request, _handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;
        request.abort();
        let dropped = next_event(&server).await;
        assert!(
            matches!(dropped, SessionEvent::Unsubscribe(_)),
            "{dropped:?}"
        );

        // Act / Assert: SUBSCRIBE, unsubscribed
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        within(client.subscriber().unsubscribe(&subscription))
            .await
            .unwrap();
        let unsubscribed = next_event(&server).await;
        assert!(
            matches!(unsubscribed, SessionEvent::Unsubscribe(_)),
            "{unsubscribed:?}"
        );

        // Act / Assert: PUBLISH_NAMESPACE, withdrawn
        let publisher = client.publisher();
        within(async {
            tokio::join!(
                publisher.publish_namespace(namespace.clone()),
                accept_namespace(&server)
            )
        })
        .await
        .0
        .unwrap();
        within(client.publisher().publish_namespace_done(namespace.clone()))
            .await
            .unwrap();
        let withdrawn = next_event(&server).await;
        assert!(
            matches!(withdrawn, SessionEvent::PublishNamespaceDone(_)),
            "{withdrawn:?}"
        );

        // Act / Assert: SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS, unsubscribed
        for interest in [NamespaceInterest::Namespaces, NamespaceInterest::Tracks] {
            within(subscribe_namespace_accepted(
                &client,
                &server,
                &["ns"],
                interest,
            ))
            .await;
            within(client.subscriber().unsubscribe_namespace(namespace.clone()))
                .await
                .unwrap();
            let ended = next_event(&server).await;
            assert!(
                matches!(ended, SessionEvent::UnsubscribeNamespace(_)),
                "{ended:?}"
            );
        }

        // Act / Assert: FETCH, its receiver dropped
        let (_subscriber, receiver, _handler, _sender) =
            fetch_with_open_response(&client, &server).await;
        drop(receiver);
        let cancelled = next_event(&server).await;
        assert!(
            matches!(cancelled, SessionEvent::FetchCancel(_)),
            "{cancelled:?}"
        );

        // Act / Assert: PUBLISH, unsubscribed by its subscriber
        let track = published_track_between(client, server).await;
        within(track.server.subscriber().unsubscribe(&track.accepted))
            .await
            .unwrap();
        let ended = next_event(&track.client).await;
        assert!(matches!(ended, SessionEvent::Unsubscribe(_)), "{ended:?}");
    }

    #[tokio::test]
    async fn a_draft23_subscribe_waiting_behind_its_predecessor_outlives_its_fin() {
        // Arrange: a second SUBSCRIBE of the track, finished while it waits
        let (client, server) = draft23_sessions("draft23-waiting-subscribe-fin").await;
        let (_first, mut first_receiver) =
            raw_draft23_request(&client, |id| RawRequest::Subscribe.encode(id)).await;
        let SessionEvent::Subscribe(_handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE");
        };
        let (second, mut second_receiver) =
            raw_draft23_request(&client, |id| RawRequest::Subscribe.encode(id)).await;
        second.close().await.unwrap();

        // Act: the first is cancelled, which admits the second
        first_receiver.stop(super::cancelled());
        _first.reset(super::cancelled()).await.unwrap();
        let ended = next_event(&server).await;
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected the waiting SUBSCRIBE; the first ended with {ended:?}");
        };
        handler.ok(0, ContentExists::False).await.unwrap();
        let response = within(second_receiver.receive()).await;

        // Assert
        assert!(
            matches!(response, Ok(Some(messages::Message::SubscribeOk(_)))),
            "{response:?}"
        );
    }

    /// Request ID 0, Full Track Name ("ns", "track").
    const RAW_TRACK: &[u8] = b"\x00\x01\x02ns\x05track";

    async fn draft23_raw_peer(name: &str) -> (RawPeer, crate::Session) {
        let (port, session) = spawn_server(name, Version::Draft23);
        let peer = RawPeer::connect(port, Version::Draft23, None).await;
        (peer, session.await.unwrap())
    }

    /// A REQUEST_UPDATE of Request ID `request_id` with a relative start group
    /// (LOCATION_FILTER Relative Start 2), which is refused.
    fn refused_update_payload(request_id: u8) -> [u8; 5] {
        [request_id, 0x01, 0x21, 0x01, 0x02]
    }

    /// PUBLISH_STATE_NOTIFY with PAUSED=1.
    const STATE_NOTIFY: (u64, &[u8]) = (0x22, &[0x01, 0x11, 0x01]);
    const RAW_REQUEST_ERROR: u64 = 0x5;
    const RAW_REQUEST_OK: u64 = 0x7;
    const RAW_PUBLISH_DONE: u64 = 0xB;

    #[tokio::test]
    async fn a_refused_draft23_update_of_a_subscribe_is_answered_and_ends_it() {
        // Arrange
        let (peer, session) = draft23_raw_peer("draft23-subscribe-refused-update").await;
        let mut request = peer.request(0x3, &[RAW_TRACK, &[0x00]].concat()).await;
        let SessionEvent::Subscribe(handler) = next_event(&session).await else {
            panic!("expected SUBSCRIBE");
        };
        handler.ok(0, ContentExists::False).await.unwrap();
        request.response().await;

        // Act
        request.send(0x2, &refused_update_payload(2)).await;
        let types = request
            .rest()
            .await
            .into_iter()
            .map(|(kind, _)| kind)
            .collect::<Vec<_>>();

        // Assert: draft-23 §9.5
        assert_eq!(types, [RAW_REQUEST_ERROR, RAW_PUBLISH_DONE]);
    }

    #[tokio::test]
    async fn a_refused_draft23_update_of_a_publish_is_answered_on_its_stream() {
        // Arrange: the publisher sent the PUBLISH, the peer is its subscriber
        let (peer, session) = draft23_raw_peer("draft23-publish-refused-update").await;
        let publisher = session.publisher();
        let publishing = tokio::spawn(async move {
            publisher
                .publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default(),
                )
                .await
        });
        let mut request = peer.accept_request().await;
        request.response().await;
        request.send(RAW_REQUEST_OK, &[0x00]).await;
        let _published = within(publishing).await.unwrap().unwrap();

        // Act
        request.send(0x2, &refused_update_payload(0)).await;
        let (kind, _) = request.response().await;

        // Assert
        assert_eq!(kind, RAW_REQUEST_ERROR);
    }

    #[tokio::test]
    async fn an_update_from_the_publisher_of_a_subscribe_that_cannot_be_accepted_closes_the_session()
     {
        // Arrange
        let (peer, session) = draft23_raw_peer("draft23-publisher-refused-update").await;
        let mut subscriber = session.subscriber();
        let subscribing = tokio::spawn(async move {
            subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default(),
                )
                .await
        });
        let mut request = peer.accept_request().await;
        request.response().await;
        // Track Alias 1, no parameters
        request.send(0x4, &[0x01, 0x00]).await;
        let _subscription = within(subscribing).await.unwrap().unwrap();

        // Act: an even Request ID is the peer's, as a client
        request.send(0x2, &refused_update_payload(0)).await;

        // Assert: UNEXPECTED_MESSAGE
        assert_eq!(peer.closed_code().await, Some(0x303));
    }

    #[tokio::test]
    async fn publish_state_notify_from_the_publisher_keeps_its_subscription() {
        for publishes in [false, true] {
            // Arrange: the peer publishes by answering a SUBSCRIBE, or by PUBLISH
            let (peer, session) = draft23_raw_peer("draft23-state-notify").await;
            let mut request = if publishes {
                // Track Alias 1, no parameters
                let request = peer
                    .request(0x1D, &[RAW_TRACK, &[0x01, 0x00]].concat())
                    .await;
                let SessionEvent::Publish(handler) = next_event(&session).await else {
                    panic!("expected PUBLISH");
                };
                handler
                    .ok(128, FilterType::LargestObject, true)
                    .await
                    .unwrap();
                request
            } else {
                let mut subscriber = session.subscriber();
                let subscribing = tokio::spawn(async move {
                    subscriber
                        .subscribe(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            SubscribeOption::default(),
                        )
                        .await
                });
                let mut request = peer.accept_request().await;
                request.response().await;
                request.send(0x4, &[0x01, 0x00]).await;
                within(subscribing).await.unwrap().unwrap();
                request
            };

            // Act: PUBLISH_DONE TRACK_ENDED, no streams, follows it
            request.send(STATE_NOTIFY.0, STATE_NOTIFY.1).await;
            request.send(RAW_PUBLISH_DONE, &[0x02, 0x00, 0x00]).await;
            let event = next_event(&session).await;

            // Assert
            assert!(
                matches!(event, SessionEvent::PublishDone(_)),
                "publishes {publishes}: {event:?}"
            );
        }
    }

    #[tokio::test]
    async fn publish_state_notify_from_a_subscriber_closes_the_session() {
        for publishes in [false, true] {
            // Arrange: the peer subscribes by SUBSCRIBE, or by answering a PUBLISH
            let (peer, session) = draft23_raw_peer("draft23-state-notify-subscriber").await;
            let mut request = if publishes {
                let publisher = session.publisher();
                let publishing = tokio::spawn(async move {
                    publisher
                        .publish(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            PublishOption::default(),
                        )
                        .await
                });
                let mut request = peer.accept_request().await;
                request.response().await;
                request.send(RAW_REQUEST_OK, &[0x00]).await;
                within(publishing).await.unwrap().unwrap();
                request
            } else {
                let request = peer.request(0x3, &[RAW_TRACK, &[0x00]].concat()).await;
                let SessionEvent::Subscribe(_handler) = next_event(&session).await else {
                    panic!("expected SUBSCRIBE");
                };
                request
            };

            // Act
            request.send(STATE_NOTIFY.0, STATE_NOTIFY.1).await;

            // Assert: ROLE_VIOLATION
            assert_eq!(
                peer.closed_code().await,
                Some(0x304),
                "publishes {publishes}"
            );
        }
    }

    #[tokio::test]
    async fn publish_state_notify_on_a_namespace_subscription_closes_the_session() {
        // Arrange
        let (peer, session) = draft23_raw_peer("draft23-state-notify-namespace").await;
        let subscriber = session.subscriber();
        let _subscribing = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(TrackNamespace::from(["ns"]), NamespaceInterest::Namespaces)
                .await
        });
        let mut request = peer.accept_request().await;
        request.response().await;
        request.send(RAW_REQUEST_OK, &[0x00]).await;

        // Act
        request.send(STATE_NOTIFY.0, STATE_NOTIFY.1).await;

        // Assert: UNEXPECTED_MESSAGE
        assert_eq!(peer.closed_code().await, Some(0x303));
    }

    #[tokio::test]
    async fn a_draft23_publish_with_a_mandatory_property_names_it_in_its_refusal() {
        // Arrange: PUBLISH with Track Alias 1, no parameters, property 0x4000
        let (peer, _session) = draft23_raw_peer("draft23-mandatory-property").await;
        let mut payload = BytesMut::from(&[RAW_TRACK, &[0x01, 0x00]].concat()[..]);
        codec::put_key_value_pairs(
            &mut payload,
            &mandatory_track_properties()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let mut request = peer.request(0x1D, &payload).await;

        // Act
        let (kind, error) = request.response().await;

        // Assert: draft-23 §9.4, the UNSUPPORTED_PROPERTY detail (0x02)
        let mut detail = BytesMut::new();
        codec::put_vi64(&mut detail, 0x02);
        codec::put_vi64(&mut detail, 0x4000);
        assert_eq!(kind, RAW_REQUEST_ERROR);
        assert!(error.ends_with(&detail), "{error:?}");
    }

    type FilteredRequest = fn(u64, RangeFilters) -> BytesMut;

    #[tokio::test]
    async fn a_request_this_side_cannot_serve_is_answered_with_invalid_filter() {
        // Arrange: a server that allows no Range Filter
        let filtered = || {
            RangeFilters::new(vec![
                RangeFilter::new(0, FilterTarget::ObjectId, std::iter::once(0..=0).collect())
                    .unwrap(),
            ])
            .unwrap()
        };
        let cases: [(&str, FilteredRequest); 3] = [
            ("FETCH", |request_id, range_filters| {
                messages::encode_fetch(
                    Revision::Draft23,
                    &FetchMessage {
                        request_id,
                        subscriber_priority: 128,
                        group_order: GroupOrder::Ascending,
                        fetch_params: FetchParams::Standalone {
                            track_namespace: TrackNamespace::from(["ns"]),
                            track_name: TrackName::from("track"),
                            start_location: location(0, 0),
                            end_location: location(1, 0),
                        },
                        authorization_tokens: vec![],
                        fill_timeout: None,
                        trace_context: None,
                        range_filters,
                    },
                )
                .unwrap()
            }),
            ("SUBSCRIBE_TRACKS", |request_id, range_filters| {
                messages::encode_subscribe_tracks(
                    Revision::Draft23,
                    &SubscribeNamespace {
                        request_id,
                        track_namespace_prefix: TrackNamespace::from(["ns"]),
                        authorization_token: vec![],
                        trace_context: None,
                    },
                    &SubscribeTracksOption {
                        range_filters,
                        ..SubscribeTracksOption::default()
                    },
                )
                .unwrap()
            }),
            // SUBSCRIBE with a SUBGROUP_FILTER holding a SetID and no range
            ("SUBSCRIBE", |request_id, _| {
                let mut payload = BytesMut::new();
                codec::put_vi64(&mut payload, request_id);
                payload.extend_from_slice(b"\x01\x02ns\x05track\x01\x25\x01\x00");
                messages::frame(Revision::Draft23, messages::SUBSCRIBE, &payload).unwrap()
            }),
        ];
        for (request, encode) in cases {
            let (client, _server) = draft23_sessions("draft23-invalid-filter").await;

            // Act
            let (_sender, mut receiver) =
                raw_draft23_request(&client, |id| Ok(encode(id, filtered()))).await;
            let response = within(receiver.receive()).await;

            // Assert: §3.3.2
            let Ok(Some(messages::Message::RequestError(error))) = response else {
                panic!("{request}: expected REQUEST_ERROR, got {response:?}");
            };
            assert_eq!(error.code, RequestErrorCode::InvalidFilter, "{request}");
        }
    }

    #[tokio::test]
    async fn a_subscribe_tracks_with_a_filter_the_peer_allows_none_of_is_refused_unsent() {
        // Arrange
        let (client, _server) = draft23_sessions("draft23-tracks-filter-unsent").await;
        let option = SubscribeTracksOption {
            range_filters: RangeFilters::new(vec![
                RangeFilter::new(
                    0,
                    FilterTarget::TrackProperty(0x06),
                    std::iter::once(0..=0).collect(),
                )
                .unwrap(),
            ])
            .unwrap(),
            ..SubscribeTracksOption::default()
        };

        // Act
        let subscribed = within(
            client
                .subscriber()
                .subscribe_tracks(TrackNamespace::from(["ns"]), option),
        )
        .await;

        // Assert
        let failure = subscribed.unwrap_err();
        assert!(
            matches!(failure, RequestFailure::RangeFiltersUnsupported { .. }),
            "{failure:?}"
        );
        assert_eq!(failure.code(), RequestErrorCode::NotSupported);
    }

    #[tokio::test]
    async fn a_pause_of_subscribe_tracks_is_accepted_by_a_server_that_allows_filters() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("draft23-tracks-pause", Version::Draft23, 0, 4).await;
        let (sender, mut receiver) =
            raw_draft23_request(&client, |id| RawRequest::SubscribeTracks.encode(id)).await;
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_TRACKS");
        };
        handler.ok().await.unwrap();
        within(receiver.receive()).await.unwrap();
        let mut payload = BytesMut::new();
        let connection = client.publisher().session.connection();
        codec::put_vi64(&mut payload, connection.control.take_request_id().await);
        parameters::put_parameters(
            Revision::Draft23,
            &mut payload,
            &[parameters::Parameter::Forward(false)],
        )
        .unwrap();

        // Act
        sender
            .send(&messages::frame(Revision::Draft23, messages::REQUEST_UPDATE, &payload).unwrap())
            .await
            .unwrap();
        let response = within(receiver.receive()).await;

        // Assert
        assert!(
            matches!(response, Ok(Some(messages::Message::RequestOk(_)))),
            "{response:?}"
        );
    }

    #[tokio::test]
    async fn a_redirect_sent_to_a_draft23_server_closes_with_the_code_its_rule_names() {
        for (redirect, code) in [
            // Only the client may name a Connect URI: ROLE_VIOLATION
            (
                Redirect {
                    connect_uri: "moqt://elsewhere".to_string(),
                    ..Redirect::default()
                },
                0x304,
            ),
            // A namespace request names no track: INVALID_FIELD
            (
                Redirect {
                    track_name: TrackName::from("track"),
                    ..Redirect::default()
                },
                0x301,
            ),
        ] {
            // Arrange: the server requests, the client redirects
            let (client, server) = draft23_sessions("draft23-redirect-to-server").await;
            let (_request, handlers) =
                namespace_requests(&server, &client, NamespaceInterest::Namespaces, 1).await;

            // Act
            incoming_stream(&client, handlers[0].request_id())
                .sender
                .send(&messages::encode_redirect(Revision::Draft23, &redirect, "").unwrap())
                .await
                .unwrap();

            // Assert: §9.4.2.1
            assert_eq!(
                close_code(&client, DISCONNECT_TIMEOUT).await,
                Some(Some(code)),
                "{redirect:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_draft23_fetch_ok_names_the_largest_object_only_within_the_requested_range() {
        // A FETCH of Groups 0 and 1, answered with the track's Largest Object
        // past the range, within it, and unknown with the whole range served
        for (largest, end, named) in [
            (Some(location(2, 0)), location(1, 0), None),
            (Some(location(0, 4)), location(0, 5), Some(location(0, 4))),
            (None, location(1, 0), None),
        ] {
            // Arrange
            let (client, server) = draft23_sessions("draft23-fetch-largest").await;
            let (_sender, mut receiver) =
                raw_draft23_request(&client, |id| RawRequest::Fetch.encode(id)).await;
            let SessionEvent::Fetch(mut handler) = next_event(&server).await else {
                panic!("expected FETCH");
            };
            handler.largest_object = largest;

            // Act
            handler.ok(false, end).await.unwrap();
            let response = within(receiver.receive()).await;

            // Assert: draft-23 §3.2
            let Ok(Some(messages::Message::RequestOk(ok))) = response else {
                panic!("expected REQUEST_OK, got {response:?}");
            };
            assert_eq!(ok.largest_object(), named, "{largest:?} {end:?}");
        }
    }

    #[tokio::test]
    async fn a_finished_subscribe_waiting_behind_another_is_refused_on_draft23_only() {
        for (revision, refused) in [(Revision::Draft23, true), (Revision::Draft18, false)] {
            // Arrange: a SUBSCRIBE of the track is unanswered
            let (client, server) =
                connected_sessions_over("waiting-subscribe-fin", revision.version(), "moqt").await;
            let connection = client.publisher().session.connection();
            let mut requests = Vec::new();
            let mut unanswered = None;
            for _ in 0..2 {
                let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
                let sender = StreamSender::new(send_stream);
                let request = raw_track_request(connection.control.take_request_id().await);
                sender
                    .send(&messages::encode_subscribe(revision, &request).unwrap())
                    .await
                    .unwrap();
                requests.push((
                    sender,
                    MessageReceiver::new(receive_stream, MessageDecoder(revision)),
                ));
                if requests.len() == 1 {
                    unanswered = Some(next_event(&server).await);
                }
            }
            assert!(matches!(unanswered, Some(SessionEvent::Subscribe(_))));
            let (second, mut second_receiver) = requests.pop().unwrap();

            // Act: the second finishes while it waits for the first
            second.close().await.unwrap();
            let response = within(second_receiver.receive()).await;

            // Assert: draft-23 §6.4.2.2 the FIN cancels nothing, so it is
            // answered as a duplicate; draft-18 §3.3.2 it cancels the request
            assert_eq!(
                matches!(response, Ok(Some(messages::Message::RequestError(_)))),
                refused,
                "{revision:?}: {response:?}"
            );
        }
    }

    struct LoggedMessage {
        message: &'static str,
        seen: Arc<tokio::sync::Notify>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LoggedMessage {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Message(Option<String>);
            impl tracing::field::Visit for Message {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.0 = Some(format!("{value:?}"));
                    }
                }
            }
            let mut message = Message(None);
            event.record(&mut message);
            if message.0.as_deref() == Some(self.message) {
                self.seen.notify_one();
            }
        }
    }

    fn logged(
        message: &'static str,
    ) -> (Arc<tokio::sync::Notify>, tracing::subscriber::DefaultGuard) {
        let seen = Arc::new(tokio::sync::Notify::new());
        let logging = crate::modules::test_support::set_default_subscriber(
            tracing_subscriber::layer::SubscriberExt::with(
                tracing_subscriber::registry(),
                LoggedMessage {
                    message,
                    seen: seen.clone(),
                },
            ),
        );
        (seen, logging)
    }

    fn requester_fin_read() -> (Arc<tokio::sync::Notify>, tracing::subscriber::DefaultGuard) {
        logged("requester finished its request stream")
    }

    #[tokio::test]
    async fn a_stop_sending_after_the_requester_fin_still_cancels_the_fetch() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-fin-then-stop", "moqt").await;
        let (_subscriber, receiver, _handler, _sender) =
            fetch_with_open_response(&client, &server).await;
        let client_request_stream = outgoing_stream(&client, receiver.request_id);
        let (fin_read, _logging) = requester_fin_read();

        // Act: FIN, then STOP_SENDING on the publisher's half once it read the FIN
        client_request_stream.sender.close().await.unwrap();
        within(fin_read.notified()).await;
        client_request_stream.reader_stop.notify_one();
        let event = next_event(&server).await;

        // Assert: §3.3.2 the FIN leaves the FETCH open, so §5.2 the STOP_SENDING cancels it
        assert!(matches!(event, SessionEvent::FetchCancel(_)), "{event:?}");
    }

    #[tokio::test]
    async fn a_stop_sending_after_the_requester_fin_on_an_ended_fetch_ends_its_reading() {
        // Arrange: taken out of the registry, as a FETCH that has ended is
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-ended-stop", "moqt").await;
        let (_subscriber, receiver, handler, _sender) =
            fetch_with_open_response(&client, &server).await;
        let request_stream = ControlChannel::of(&server.publisher().session.connection())
            .requests()
            .incoming
            .remove(&handler.request_id)
            .unwrap();
        let client_request_stream = outgoing_stream(&client, receiver.request_id);
        let (fin_read, _logging) = requester_fin_read();

        // Act: FIN, then STOP_SENDING on the publisher's half once it read the FIN
        client_request_stream.sender.close().await.unwrap();
        within(fin_read.notified()).await;
        client_request_stream.reader_stop.notify_one();
        let released = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            while Arc::strong_count(&request_stream.sender) > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;

        // Assert: the task reading the request stream ends
        assert!(released.is_ok());
    }

    #[tokio::test]
    async fn a_stop_sending_on_a_fetch_request_stream_resets_both_its_streams() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-fetch-stopped-{scheme}"),
                scheme,
            )
            .await;
            let (_subscriber, mut receiver, handler, _sender) =
                fetch_with_open_response(&client, &server).await;
            let request_stream = incoming_stream(&server, handler.request_id);

            // Act: STOP_SENDING alone, the requester's half left open
            outgoing_stream(&client, receiver.request_id)
                .reader_stop
                .notify_one();
            let event = next_event(&server).await;
            let response = tokio::time::timeout(HANDSHAKE_TIMEOUT, receiver.receive()).await;
            let request_reply = request_stream
                .sender
                .send(&messages::encode_empty_request_ok(Revision::Draft18).unwrap())
                .await;

            // Assert: §5.2 the publisher resets the request and response streams
            assert_fetch_cancelled_with_reset_request_stream(scheme, event, request_reply);
            assert!(
                matches!(&response, Ok(Err(error)) if error.to_string().contains("reset")),
                "{scheme}: {response:?}"
            );
        }
    }

    async fn fetch_with_stopped_response_stream(
        client: &crate::Session,
        server: &crate::Session,
    ) -> (FetchDataSender, super::RequestStream) {
        let (_subscriber, receiver, handler, sender) =
            fetch_with_open_response(client, server).await;
        ControlChannel::of(&client.publisher().session.connection())
            .requests()
            .outgoing
            .remove(&receiver.request_id)
            .unwrap();
        let request_stream = incoming_stream(server, handler.request_id);
        drop(receiver);
        let response_stream = request_stream.fetch.response().cloned().unwrap();
        let stopped = tokio::time::timeout(HANDSHAKE_TIMEOUT, response_stream.stopped()).await;
        assert!(matches!(stopped, Ok(Some(_))), "{stopped:?}");
        (sender, request_stream)
    }

    fn assert_fetch_cancelled_with_reset_request_stream(
        scheme: &str,
        event: SessionEvent,
        request_reply: Result<(), TransportSendError>,
    ) {
        assert!(
            matches!(event, SessionEvent::FetchCancel(_)),
            "{scheme}: {event:?}"
        );
        assert!(
            matches!(request_reply, Err(TransportSendError::ClosedStream)),
            "{scheme}: {request_reply:?}"
        );
    }

    #[tokio::test]
    async fn an_object_sent_on_a_stopped_fetch_response_resets_both_streams() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-fetch-response-stopped-send-{scheme}"),
                scheme,
            )
            .await;
            let (sender, request_stream) =
                fetch_with_stopped_response_stream(&client, &server).await;
            let object = Object {
                location: location(0, 0),
                forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
                publisher_priority: 128,
                status: ObjectStatus::Normal,
                extension_headers: Default::default(),
                payload: Bytes::from_static(b"o"),
                ends_group: false,
            };

            // Act
            let sent = sender.send_object(&object).await;
            let event = next_event(&server).await;
            let request_reply = request_stream
                .sender
                .send(&messages::encode_empty_request_ok(Revision::Draft18).unwrap())
                .await;

            // Assert: §5.2
            assert!(sent.is_err(), "{scheme}: {sent:?}");
            assert_fetch_cancelled_with_reset_request_stream(scheme, event, request_reply);
        }
    }

    #[tokio::test]
    async fn closing_a_stopped_fetch_response_resets_both_streams() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-fetch-response-stopped-close-{scheme}"),
                scheme,
            )
            .await;
            let (sender, request_stream) =
                fetch_with_stopped_response_stream(&client, &server).await;

            // Act
            let closed = sender.close().await;
            let event = next_event(&server).await;
            let request_reply = request_stream
                .sender
                .send(&messages::encode_empty_request_ok(Revision::Draft18).unwrap())
                .await;

            // Assert: §5.2
            assert!(closed.is_err(), "{scheme}: {closed:?}");
            assert_fetch_cancelled_with_reset_request_stream(scheme, event, request_reply);
        }
    }

    #[tokio::test]
    async fn cancelling_a_fetch_resets_a_response_blocked_on_flow_control() {
        for scheme in SCHEMES {
            // Arrange: a response beyond the window of a requester that reads none of it
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-fetch-cancel-blocked-{scheme}"),
                scheme,
            )
            .await;
            let (_subscriber, mut receiver, _handler, sender) =
                fetch_with_open_response(&client, &server).await;
            let object = Object {
                location: location(0, 0),
                forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
                publisher_priority: 128,
                status: ObjectStatus::Normal,
                extension_headers: Default::default(),
                payload: Bytes::from(vec![0; 16 << 20]),
                ends_group: false,
            };
            let sending = sender.send_object(&object);
            tokio::pin!(sending);
            assert!(futures::poll!(&mut sending).is_pending(), "{scheme}");
            let connection = client.publisher().session.connection();
            let requester = ControlChannel::of(&connection);
            let request_id = receiver.request_id;

            // Act: only the request stream is stopped
            let (sent, event, cancelled) = within(async {
                tokio::join!(
                    sending,
                    server.receive_event(),
                    requester.notify(Notification::FetchCancel(FetchCancel::new(request_id))),
                )
            })
            .await;

            // Assert: draft-18 §5.2 resets the data stream with CANCELLED (0x1)
            cancelled.unwrap();
            assert!(sent.is_err(), "{scheme}: {sent:?}");
            let event = event.unwrap();
            assert!(
                matches!(event, SessionEvent::FetchCancel(_)),
                "{scheme}: {event:?}"
            );
            let read = within(receiver.receive()).await;
            assert!(
                matches!(read, Err(StreamReceiveError::Closed(ReadError::Reset(0x1)))),
                "{scheme}: {read:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_joining_fetch_that_arrives_first_waits_for_the_subscribe_it_joins() {
        // Arrange: the FETCH's stream reaches the server before the SUBSCRIBE's
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-joining-first", "moqt").await;
        let connection = client.publisher().session.connection();
        let subscribe_id = connection.control.take_request_id().await;
        let fetch_id = connection.control.take_request_id().await;
        let (fetch_stream, _fetch_reply) = connection.transport.open_bi().await.unwrap();
        let fetch_sender = StreamSender::new(fetch_stream);
        let fetch = messages::encode_fetch(
            Revision::Draft18,
            &FetchMessage {
                request_id: fetch_id,
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::RelativeJoining {
                    joining_request_id: subscribe_id,
                    joining_start: 0,
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            },
        )
        .unwrap();
        fetch_sender.send(&fetch).await.unwrap();
        let before_subscribe = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            server.receive_event(),
        )
        .await;
        let (subscribe_stream, _subscribe_reply) = connection.transport.open_bi().await.unwrap();
        let subscribe_sender = StreamSender::new(subscribe_stream);
        let subscribe = messages::encode_subscribe(
            Revision::Draft18,
            &Subscribe {
                request_id: subscribe_id,
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("track"),
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                forward: true,
                filter_type: FilterType::LargestObject,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
                range_filters: Default::default(),
            },
        )
        .unwrap();

        // Act
        subscribe_sender.send(&subscribe).await.unwrap();
        let first = next_event(&server).await;
        let second = next_event(&server).await;

        // Assert: §10.12.2, the publisher holds the Joining FETCH until the subscription exists
        assert!(before_subscribe.is_err(), "{before_subscribe:?}");
        assert!(matches!(first, SessionEvent::Subscribe(_)), "{first:?}");
        assert!(matches!(second, SessionEvent::Fetch(_)), "{second:?}");
    }

    async fn raw_joining_fetch(session: &crate::Session, joining_request_id: u64) -> StreamSender {
        let connection = session.context().connection();
        let request_id = connection.control.take_request_id().await;
        let (send_stream, _receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let fetch = messages::encode_fetch(
            Revision::Draft18,
            &FetchMessage {
                request_id,
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::RelativeJoining {
                    joining_request_id,
                    joining_start: 0,
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            },
        )
        .unwrap();
        sender.send(&fetch).await.unwrap();
        sender
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_of_a_publish_started_subscription_is_delivered_without_waiting() {
        // Arrange: the server starts a PUBLISH to the client, which accepts it
        let (client, server) = in_memory_draft18_sessions().await;
        let publisher = server.publisher();
        let (published, _accepted) = tokio::join!(
            publisher.publish(
                TrackNamespace::from(["ns"]),
                TrackName::from("track"),
                PublishOption::default(),
            ),
            accept_publish(&client),
        );
        let publish_request_id = published.unwrap().request_id();

        // Act: the client sends a Joining FETCH naming the PUBLISH's Request ID
        let _sender = raw_joining_fetch(&client, publish_request_id).await;

        // Assert: §10.12.2 lets a Joining FETCH join a PUBLISH; it is delivered at once
        let delivered = tokio::time::timeout(Duration::from_secs(1), next_event(&server)).await;
        assert!(
            matches!(delivered, Ok(SessionEvent::Fetch(_))),
            "{delivered:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_naming_an_id_that_cannot_be_reordered_in_is_delivered() {
        // Arrange: the client sends a Joining FETCH naming an ID that was never used and cannot be smaller than the FETCH's own
        let (client, server) = in_memory_draft18_sessions().await;
        let _sender = raw_joining_fetch(&client, 98).await;

        // Act
        let delivered = tokio::time::timeout(Duration::from_secs(1), next_event(&server)).await;

        // Assert: §10.12.2 the FETCH reaches the application to be refused, without the wire wait
        assert!(
            matches!(delivered, Ok(SessionEvent::Fetch(_))),
            "{delivered:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_naming_a_request_update_is_delivered_without_waiting() {
        // Arrange: Request ID 2 arrived as a REQUEST_UPDATE
        let (client, server) = in_memory_draft18_sessions().await;
        let (sender, _receiver, subscribe) = raw_subscribe(&client, &server).await;
        subscribe.ok(0, ContentExists::False).await.unwrap();
        let update = requested_update(&client, &server, &sender).await;
        let update_request_id = update.request_id();

        // Act
        let _fetch_sender = raw_joining_fetch(&client, update_request_id).await;
        let delivered = tokio::time::timeout(Duration::from_secs(1), next_event(&server)).await;

        // Assert: draft-18 §10.1, the ID cannot arrive again
        assert!(
            matches!(delivered, Ok(SessionEvent::Fetch(_))),
            "{delivered:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_naming_a_request_update_of_a_publish_is_delivered_without_waiting() {
        // Arrange: Request ID 0 arrived as a REQUEST_UPDATE of the server's PUBLISH
        let (client, server) = in_memory_draft18_sessions().await;
        let publisher = server.publisher();
        let (published, accepted) = tokio::join!(
            publisher.publish(
                TrackNamespace::from(["ns"]),
                TrackName::from("track"),
                PublishOption::default(),
            ),
            accept_publish(&client),
        );
        let _published = published.unwrap();
        let _unanswered = client
            .subscriber()
            .send_forward_update(&accepted, false)
            .await
            .unwrap();
        let SessionEvent::SubscribeUpdate(update) = next_event(&server).await else {
            panic!("expected SubscribeUpdate from client's REQUEST_UPDATE on PUBLISH");
        };
        let update_request_id = update.request_id();
        let _ = update.ok(None);

        // Act
        let _fetch_sender = raw_joining_fetch(&client, update_request_id).await;
        let delivered = tokio::time::timeout(Duration::from_secs(1), next_event(&server)).await;

        // Assert: draft-18 §10.1, the ID cannot arrive again
        assert!(
            matches!(delivered, Ok(SessionEvent::Fetch(_))),
            "{delivered:?}"
        );
    }

    #[tokio::test]
    async fn a_request_with_a_token_that_does_not_decode_closes_with_key_value_formatting_error() {
        for (case, token) in [
            ("an unknown Alias Type", &[0x7][..]),
            ("DELETE without its Token Alias", &[0x0][..]),
        ] {
            // Arrange
            let (client, _server) =
                spawn_connected_draft18_sessions("draft18-broken-token", "moqt").await;
            let connection = client.publisher().session.connection();
            let (send_stream, _receive_stream) = connection.transport.open_bi().await.unwrap();
            let sender = StreamSender::new(send_stream);
            // Request ID 0, namespace ("n"), one parameter: AUTHORIZATION TOKEN (0x03)
            let mut payload = vec![0, 1, 1, b'n', 1, 0x03, token.len() as u8];
            payload.extend_from_slice(token);
            let request =
                messages::frame(Revision::Draft18, messages::SUBSCRIBE_NAMESPACE, &payload)
                    .unwrap();

            // Act
            sender.send(&request).await.unwrap();
            let closed = within(client.closed()).await.code;

            // Assert: KEY_VALUE_FORMATTING_ERROR (0x6), draft-18 §10.2.2
            assert_eq!(closed, Some(0x6), "{case}");
        }
    }

    #[tokio::test]
    async fn a_fin_after_a_fetch_does_not_cancel_it() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-fetch-fin", "moqt").await;
        let connection = client.publisher().session.connection();
        let (send_stream, _receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let fetch = messages::encode_fetch(
            Revision::Draft18,
            &FetchMessage {
                request_id: connection.control.take_request_id().await,
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::Standalone {
                    track_namespace: TrackNamespace::from(["ns"]),
                    track_name: TrackName::from("track"),
                    start_location: location(0, 0),
                    end_location: location(1, 0),
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            },
        )
        .unwrap();
        sender.send(&fetch).await.unwrap();

        // Act
        sender.close().await.unwrap();
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };
        let later = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            server.receive_event(),
        )
        .await;
        let answered = handler.ok(false, location(1, 0)).await;

        // Assert: §3.3.2 cancels by reset, not by FIN
        assert!(later.is_err(), "{later:?}");
        assert!(answered.is_ok(), "{answered:?}");
    }

    #[tokio::test]
    async fn a_draft18_fetch_hands_its_fill_timeout_to_the_handler() {
        // Arrange: a FETCH with FILL_TIMEOUT 0, which no FetchOption sets
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-fill-timeout", "moqt").await;
        let connection = client.publisher().session.connection();
        let (send_stream, _receive_stream) = connection.transport.open_bi().await.unwrap();
        let fetch = messages::encode_fetch(
            Revision::Draft18,
            &FetchMessage {
                request_id: connection.control.take_request_id().await,
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::Standalone {
                    track_namespace: TrackNamespace::from(["ns"]),
                    track_name: TrackName::from("track"),
                    start_location: location(0, 0),
                    end_location: location(1, 0),
                },
                authorization_tokens: vec![],
                fill_timeout: Some(0),
                trace_context: None,
                range_filters: Default::default(),
            },
        )
        .unwrap();

        // Act: the sender is kept, as dropping it would cancel the FETCH
        let sender = StreamSender::new(send_stream);
        sender.send(&fetch).await.unwrap();
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };

        // Assert: §10.2.5
        assert_eq!(handler.fill_timeout(), Some(std::time::Duration::ZERO));
    }

    #[tokio::test]
    async fn a_subscribed_namespace_goes_on_the_subscription_covering_it() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-subscribed-namespace", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Act
        let sent = server
            .publisher()
            .begin_publish_subscribed_namespace(TrackNamespace::from(["live", "room"]))
            .await;
        let announced = next_event(&client).await;

        // Assert
        assert!(sent.is_ok());
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
    }

    #[tokio::test]
    async fn a_subscribed_namespace_no_subscription_covers_is_not_sent() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-subscribed-namespace-uncovered", "moqt")
                .await;

        // Act
        let sent = server
            .publisher()
            .begin_publish_subscribed_namespace(TrackNamespace::from(["live", "room"]))
            .await;
        let _marker = server
            .publisher()
            .begin_publish_namespace(TrackNamespace::from(["marker"]))
            .await
            .unwrap();
        let next = next_event(&client).await;

        // Assert: §10.18; the marker is the first namespace the client hears, so `live/room` was never sent
        assert!(
            matches!(sent, Err(RequestFailure::NoNamespaceSubscription)),
            "{:?}",
            sent.err()
        );
        let SessionEvent::PublishNamespace(next) = next else {
            panic!("expected PUBLISH_NAMESPACE, got {next:?}");
        };
        assert_eq!(next.track_namespace, TrackNamespace::from(["marker"]));
    }

    #[tokio::test]
    async fn a_namespace_subscriber_hears_namespaces_as_publish_namespace() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-namespaces", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Act
        server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let announced = next_event(&client).await;
        server
            .publisher()
            .publish_namespace_done(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let withdrawn = next_event(&client).await;

        // Assert: NAMESPACE / NAMESPACE_DONE arrive as draft-14's events
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
        announced.ok().await.unwrap();
        let SessionEvent::PublishNamespaceDone(withdrawn) = withdrawn else {
            panic!("expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
        };
        assert_eq!(
            withdrawn.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
    }

    #[tokio::test]
    async fn a_subscribe_namespace_to_the_empty_prefix_hears_every_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-empty-namespace-prefix", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(TrackNamespace::default(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        let prefix = handler.track_namespace_prefix.clone();
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Act
        let mut announced = Vec::new();
        for namespace in [&["live", "room"][..], &["other"]] {
            server
                .publisher()
                .publish_namespace(TrackNamespace::from(namespace))
                .await
                .unwrap();
            let SessionEvent::PublishNamespace(handler) = next_event(&client).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
            announced.push(handler.track_namespace.clone());
        }

        // Assert
        assert!(prefix.fields().is_empty(), "{prefix:?}");
        assert_eq!(
            announced,
            [
                TrackNamespace::from(["live", "room"]),
                TrackNamespace::from(["other"])
            ]
        );
    }

    #[tokio::test]
    async fn publish_namespace_done_withdraws_every_request_of_its_namespace() {
        // Arrange: the namespace was published twice, on two requests
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-done-every-request", "moqt").await;
        let mut announced = Vec::new();
        for _ in 0..2 {
            let publisher = client.publisher();
            let request = tokio::spawn(async move {
                publisher
                    .publish_namespace(TrackNamespace::from(["live", "room"]))
                    .await
            });
            let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
            handler.ok().await.unwrap();
            request.await.unwrap().unwrap();
            announced.push(handler.request_id());
        }

        // Act
        client
            .publisher()
            .publish_namespace_done(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let mut withdrawn = Vec::new();
        for _ in 0..2 {
            let SessionEvent::PublishNamespaceDone(done) = next_event(&server).await else {
                panic!("expected PUBLISH_NAMESPACE_DONE");
            };
            withdrawn.push(done.request_id.unwrap());
        }

        // Assert
        withdrawn.sort();
        assert_eq!(withdrawn, announced);
    }

    #[tokio::test]
    async fn a_namespace_done_names_the_request_id_its_namespace_was_announced_under() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-done-request-id", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let mut announced = Vec::new();
        for namespace in [["live", "room"], ["live", "hall"]] {
            server
                .publisher()
                .publish_namespace(TrackNamespace::from(namespace))
                .await
                .unwrap();
            let SessionEvent::PublishNamespace(handler) = next_event(&client).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
            announced.push(handler.request_id());
        }

        // Act
        server
            .publisher()
            .publish_namespace_done(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let withdrawn = next_event(&client).await;

        // Assert
        let SessionEvent::PublishNamespaceDone(withdrawn) = withdrawn else {
            panic!("expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
        };
        assert_eq!(withdrawn.request_id, Some(announced[0]));
    }

    #[tokio::test]
    async fn unsubscribe_namespace_reports_exactly_the_announcements_whose_done_it_raises() {
        // Arrange: live/late may reach the client before or after it unsubscribes
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-unsubscribe-namespace-ended", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let publisher = server.publisher();
        publisher
            .publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let SessionEvent::PublishNamespace(room) = next_event(&client).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        publisher
            .publish_namespace(TrackNamespace::from(["live", "late"]))
            .await
            .unwrap();

        // Act
        let ended = client
            .subscriber()
            .unsubscribe_namespace(TrackNamespace::from(["live"]))
            .await
            .unwrap();
        let mut announced = vec![room.request_id()];
        let mut withdrawn = Vec::new();
        while let Ok(event) =
            tokio::time::timeout(std::time::Duration::from_millis(500), next_event(&client)).await
        {
            match event {
                SessionEvent::PublishNamespace(handler) => announced.push(handler.request_id()),
                SessionEvent::PublishNamespaceDone(done) => {
                    withdrawn.push(done.request_id.unwrap())
                }
                event => panic!("unexpected event {event:?}"),
            }
        }

        // Assert: every namespace announced is withdrawn once, under a reported Request ID
        let sorted = |mut ids: Vec<u64>| {
            ids.sort_unstable();
            ids
        };
        assert!(ended.contains(&room.request_id()));
        assert_eq!(sorted(ended.clone()), sorted(announced));
        assert_eq!(sorted(ended), sorted(withdrawn));
    }

    #[tokio::test]
    async fn unsubscribing_a_namespace_waits_for_the_peer_to_end_the_old_stream() {
        // Arrange: the client holds its half of the SUBSCRIBE_NAMESPACE request stream open
        let (client, server, gate) = in_memory_draft18_sessions_holding_accepted_close().await;
        let subscriber = server.subscriber();
        let subscribing = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(["live"].into(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&client).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        subscribing.await.unwrap().unwrap();

        // Act: the server unsubscribes, then subscribes the same prefix again
        let subscriber = server.subscriber();
        let resubscribing = tokio::spawn(async move {
            subscriber
                .unsubscribe_namespace(["live"].into())
                .await
                .unwrap();
            subscriber
                .subscribe_namespace(["live"].into(), NamespaceInterest::Namespaces)
                .await
        });
        let old = next_event(&client).await;
        assert!(
            matches!(old, SessionEvent::UnsubscribeNamespace(_)),
            "{old:?}"
        );
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), async {
            loop {
                if let SessionEvent::SubscribeNameSpace(_) = next_event(&client).await {
                    break;
                }
            }
        })
        .await;
        gate.open();
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&client).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        let result = resubscribing.await.unwrap();

        // Assert: the new SUBSCRIBE_NAMESPACE was not sent before the peer ended the old stream
        assert!(
            early.is_err(),
            "new SUBSCRIBE_NAMESPACE arrived before the old stream ended at the peer"
        );
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn unsubscribing_a_namespace_gives_up_waiting_after_the_control_timeout() {
        // Arrange
        let (client, server, gate) = in_memory_draft18_sessions_holding_accepted_close().await;
        let subscriber = server.subscriber();
        let subscribing = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(["live"].into(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&client).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        subscribing.await.unwrap().unwrap();
        tokio::time::pause();

        // Act
        let started = tokio::time::Instant::now();
        let ended = server
            .subscriber()
            .unsubscribe_namespace(["live"].into())
            .await
            .unwrap();
        let elapsed = started.elapsed();
        tokio::time::resume();

        // Assert: the wait is bounded by the control timeout, after which the old stream is stopped
        assert!(ended.is_empty(), "{ended:?}");
        let timeout = crate::modules::moqt::version::CONTROL_MESSAGE_RESPONSE_TIMEOUT;
        assert!(elapsed >= timeout, "{elapsed:?}");
        assert!(
            elapsed < timeout + std::time::Duration::from_secs(1),
            "{elapsed:?}"
        );
        assert_eq!(within(gate.stopped()).await, Some(super::cancelled()));
    }

    #[tokio::test]
    async fn a_request_stream_reset_before_its_response_fails_with_the_reset_code() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-reset-before-response", "moqt").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;

        // Act
        incoming_stream(&server, handler.request_id())
            .sender
            .reset(super::error_codes::stream_reset_code_to_wire(
                Revision::Draft18,
                DataStreamResetCode::GoingAway,
            ))
            .await
            .unwrap();
        let failure = request.await.unwrap().unwrap_err();

        // Assert
        assert_eq!(failure.code(), RequestErrorCode::GoingAway, "{failure}");
    }

    #[tokio::test]
    async fn namespaces_announced_as_namespace_each_keep_their_own_request_id() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-local-namespace-request-ids", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let publisher = server.publisher();

        // Act
        for namespace in [["live", "room"], ["live", "hall"]] {
            publisher
                .publish_namespace(TrackNamespace::from(namespace))
                .await
                .unwrap();
        }

        // Assert
        assert!(
            publisher
                .session
                .publishes_namespace(&TrackNamespace::from(["live", "room"]))
        );
        assert!(
            publisher
                .session
                .publishes_namespace(&TrackNamespace::from(["live", "hall"]))
        );
    }

    /// `subscriber` subscribes to `live`, and `announcer` announces each of
    /// `namespaces` under it as NAMESPACE; returns what `subscriber` hears.
    async fn namespaces_heard(
        subscriber: &crate::Session,
        announcer: &crate::Session,
        namespaces: &[TrackNamespace],
    ) -> Vec<PublishNamespaceHandler> {
        let namespace_subscriber = subscriber.subscriber();
        let request = tokio::spawn(async move {
            namespace_subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(announcer).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let mut heard = Vec::new();
        for namespace in namespaces {
            announcer
                .publisher()
                .publish_namespace(namespace.clone())
                .await
                .unwrap();
            let SessionEvent::PublishNamespace(handler) = next_event(subscriber).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
            heard.push(handler);
        }
        heard
    }

    /// A PUBLISH_NAMESPACE of `other` that `requester` sends under
    /// `request_id` on a stream it reads itself; returns the stream and the
    /// handler `responder` receives.
    async fn raw_publish_namespace(
        requester: &crate::Session,
        responder: &crate::Session,
        request_id: u64,
    ) -> (StreamSender, MessageReceiver, PublishNamespaceHandler) {
        let connection = requester.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let receiver = MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft18));
        let publish_namespace = messages::encode_publish_namespace(
            Revision::Draft18,
            &PublishNamespace {
                request_id,
                track_namespace: TrackNamespace::from(["other"]),
                authorization_token: vec![],
                trace_context: None,
            },
        )
        .unwrap();
        sender.send(&publish_namespace).await.unwrap();
        let SessionEvent::PublishNamespace(handler) = next_event(responder).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        (sender, receiver, handler)
    }

    #[tokio::test]
    async fn a_server_request_id_of_u64_max_is_answered_after_a_namespace_arrives() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-top-server-request-id", "moqt").await;
        let announced =
            namespaces_heard(&client, &server, &[TrackNamespace::from(["live", "room"])]).await;
        let (_sender, mut receiver, handler) =
            raw_publish_namespace(&server, &client, u64::MAX).await;

        // Act
        handler.ok().await.unwrap();
        let response = within(receiver.receive()).await.unwrap();

        // Assert: §10.1; the server's odd Request IDs reach u64::MAX
        assert!(
            matches!(response, Some(messages::Message::RequestOk(_))),
            "{response:?}"
        );
        assert_ne!(announced[0].request_id(), handler.request_id());
    }

    #[tokio::test]
    async fn a_client_request_id_of_u64_max_minus_one_is_answered_after_namespaces_arrive() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-top-client-request-id", "moqt").await;
        let announced = namespaces_heard(
            &server,
            &client,
            &[
                TrackNamespace::from(["live", "room"]),
                TrackNamespace::from(["live", "hall"]),
            ],
        )
        .await;
        let (_sender, mut receiver, handler) =
            raw_publish_namespace(&client, &server, u64::MAX - 1).await;

        // Act
        handler.ok().await.unwrap();
        let response = within(receiver.receive()).await.unwrap();

        // Assert: §10.1; the client's even Request IDs reach u64::MAX - 1
        assert!(
            matches!(response, Some(messages::Message::RequestOk(_))),
            "{response:?}"
        );
        for namespace in &announced {
            assert_ne!(namespace.request_id(), handler.request_id());
        }
    }

    #[tokio::test]
    async fn namespaces_heard_on_one_subscription_each_get_their_own_request_id() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-heard-namespace-request-ids", "moqt").await;

        // Act
        let heard = namespaces_heard(
            &client,
            &server,
            &[
                TrackNamespace::from(["live", "room"]),
                TrackNamespace::from(["live", "hall"]),
            ],
        )
        .await;

        // Assert
        assert_ne!(heard[0].request_id(), heard[1].request_id());
    }

    #[tokio::test]
    async fn a_held_namespace_with_an_empty_field_is_refused_and_the_others_still_arrive() {
        // Arrange: the SUBSCRIBE_NAMESPACE is unanswered, so namespaces are held
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-held-empty-field", "moqt").await;
        let (request, handlers) =
            namespace_requests(&client, &server, NamespaceInterest::Namespaces, 1).await;

        // Act
        let refused = server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "", "room"]))
            .await;
        server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        handlers[0].ok().await.unwrap();
        request.await.unwrap().unwrap();
        let announced = next_event(&client).await;

        // Assert
        assert!(
            matches!(refused, Err(RequestFailure::ProtocolViolation(_))),
            "{refused:?}"
        );
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
    }

    async fn subscribe_tracks_requested(
        client: &crate::Session,
        server: &crate::Session,
        prefix: &str,
        forward: bool,
    ) -> (StreamSender, MessageReceiver, SubscribeNamespaceHandler) {
        let connection = client.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let request = SubscribeNamespace {
            request_id: connection.control.take_request_id().await,
            track_namespace_prefix: TrackNamespace::from([prefix]),
            authorization_token: vec![],
            trace_context: None,
        };
        let message = messages::encode_subscribe_tracks(
            Revision::Draft18,
            &request,
            &SubscribeTracksOption {
                forward,
                ..SubscribeTracksOption::default()
            },
        )
        .unwrap();
        sender.send(&message).await.unwrap();
        let event = next_event(server).await;
        let SessionEvent::SubscribeNameSpace(handler) = event else {
            panic!("expected SUBSCRIBE_NAMESPACE, got {event:?}");
        };
        (
            sender,
            MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft18)),
            handler,
        )
    }

    #[tokio::test]
    async fn subscribe_tracks_reaches_the_publisher_as_a_tracks_interest_with_its_forward() {
        for forward in [false, true] {
            // Arrange
            let (client, server) = spawn_connected_draft18_sessions("draft18-tracks", "moqt").await;

            // Act
            let (_sender, mut receiver, handler) =
                subscribe_tracks_requested(&client, &server, "live", forward).await;
            handler.ok().await.unwrap();
            let response = within(receiver.receive()).await.unwrap();

            // Assert: §6.1 leaves out the subscriber's own tracks
            assert_eq!(
                handler.track_namespace_prefix,
                TrackNamespace::from(["live"])
            );
            assert_eq!(handler.interest, NamespaceInterest::Tracks);
            assert_eq!(handler.forward, forward);
            assert!(
                matches!(response, Some(messages::Message::RequestOk(_))),
                "{response:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_tracks_subscriber_hears_a_namespace_as_publish_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-tracks-namespace", "moqt").await;
        let (_sender, mut receiver, handler) =
            subscribe_tracks_requested(&client, &server, "live", true).await;
        handler.ok().await.unwrap();
        within(receiver.receive()).await.unwrap();

        // Act
        let publisher = server.publisher();
        let announcing = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["live", "room"]))
                .await
        });
        let announced = next_event(&client).await;

        // Assert: a SUBSCRIBE_TRACKS takes no NAMESPACE (§10.16), so the
        // namespace goes as its own request
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
        announced.ok().await.unwrap();
        assert!(announcing.await.unwrap().is_ok());
    }

    async fn namespace_requests(
        client: &crate::Session,
        server: &crate::Session,
        interest: NamespaceInterest,
        count: usize,
    ) -> (
        tokio::task::JoinHandle<Result<(), RequestFailure>>,
        Vec<SubscribeNamespaceHandler>,
    ) {
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(TrackNamespace::from(["live"]), interest)
                .await
        });
        let mut handlers = Vec::new();
        for _ in 0..count {
            let event = next_event(server).await;
            let SessionEvent::SubscribeNameSpace(handler) = event else {
                panic!("expected SUBSCRIBE_NAMESPACE, got {event:?}");
            };
            handlers.push(handler);
        }
        (request, handlers)
    }

    fn interests<'a>(
        interests: impl IntoIterator<Item = &'a NamespaceInterest>,
    ) -> std::collections::HashSet<NamespaceInterest> {
        interests.into_iter().copied().collect()
    }

    #[tokio::test]
    async fn namespaces_and_tracks_sends_subscribe_namespace_and_subscribe_tracks() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespaces-and-tracks-requests", "moqt")
                .await;

        // Act
        let (request, handlers) =
            namespace_requests(&client, &server, NamespaceInterest::NamespacesAndTracks, 2).await;
        for handler in &handlers {
            handler.ok().await.unwrap();
        }

        // Assert
        assert_eq!(
            interests(handlers.iter().map(|handler| &handler.interest)),
            interests(&[NamespaceInterest::Namespaces, NamespaceInterest::Tracks])
        );
        assert!(request.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_rejected_subscribe_tracks_withdraws_the_accepted_subscribe_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespaces-and-tracks-rejected", "moqt")
                .await;
        let (request, handlers) =
            namespace_requests(&client, &server, NamespaceInterest::NamespacesAndTracks, 2).await;
        let accepted_request_id = handlers
            .iter()
            .find(|handler| handler.interest == NamespaceInterest::Namespaces)
            .unwrap()
            .request_id();

        // Act
        for handler in &handlers {
            if handler.interest == NamespaceInterest::Tracks {
                handler
                    .error(RequestErrorCode::NamespacePrefixOverlap, String::new())
                    .await
                    .unwrap();
            } else {
                handler.ok().await.unwrap();
            }
        }
        let subscribed = request.await.unwrap();
        let withdrawn = next_event(&server).await;

        // Assert
        assert!(
            matches!(
                subscribed,
                Err(RequestFailure::Rejected {
                    code: RequestErrorCode::NamespacePrefixOverlap,
                    ..
                })
            ),
            "{subscribed:?}"
        );
        let SessionEvent::UnsubscribeNamespace(withdrawn) = withdrawn else {
            panic!("expected the SUBSCRIBE_NAMESPACE withdrawn, got {withdrawn:?}");
        };
        assert_eq!(withdrawn.interest, NamespaceInterest::Namespaces);
        assert_eq!(
            withdrawn.track_namespace_prefix,
            TrackNamespace::from(["live"])
        );
        assert_eq!(withdrawn.request_id, Some(accepted_request_id));
    }

    #[tokio::test]
    async fn unsubscribe_namespace_withdraws_subscribe_namespace_and_subscribe_tracks() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespaces-and-tracks-withdrawn", "moqt")
                .await;
        let (request, handlers) =
            namespace_requests(&client, &server, NamespaceInterest::NamespacesAndTracks, 2).await;
        for handler in &handlers {
            handler.ok().await.unwrap();
        }
        request.await.unwrap().unwrap();
        let accepted: Vec<_> = handlers
            .iter()
            .map(|handler| (handler.interest, handler.request_id()))
            .collect();

        // Act
        client
            .subscriber()
            .unsubscribe_namespace(TrackNamespace::from(["live"]))
            .await
            .unwrap();
        let mut withdrawn = Vec::new();
        for _ in 0..2 {
            let event = next_event(&server).await;
            let SessionEvent::UnsubscribeNamespace(handler) = event else {
                panic!("expected a namespace subscription withdrawn, got {event:?}");
            };
            withdrawn.push((handler.interest, handler.request_id));
        }

        // Assert
        assert_eq!(
            interests(withdrawn.iter().map(|(interest, _)| interest)),
            interests(&[NamespaceInterest::Namespaces, NamespaceInterest::Tracks])
        );
        for (interest, request_id) in accepted {
            assert!(
                withdrawn.contains(&(interest, Some(request_id))),
                "{interest:?} withdrew as {withdrawn:?}"
            );
        }
    }

    #[tokio::test]
    async fn namespaces_and_tracks_subscribed_apart_are_both_withdrawn_by_unsubscribe_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespaces-then-tracks", "moqt").await;
        let mut subscribed = Vec::new();
        for interest in [NamespaceInterest::Namespaces, NamespaceInterest::Tracks] {
            let (request, handlers) = namespace_requests(&client, &server, interest, 1).await;
            handlers[0].ok().await.unwrap();
            request.await.unwrap().unwrap();
            subscribed.push((handlers[0].interest, handlers[0].request_id()));
        }

        // Act
        client
            .subscriber()
            .unsubscribe_namespace(TrackNamespace::from(["live"]))
            .await
            .unwrap();
        let mut withdrawn = Vec::new();
        for _ in 0..2 {
            let event = next_event(&server).await;
            let SessionEvent::UnsubscribeNamespace(handler) = event else {
                panic!("expected a namespace subscription withdrawn, got {event:?}");
            };
            withdrawn.push((handler.interest, handler.request_id));
        }

        // Assert: §6.1, each kind is its own request on the same prefix
        assert_eq!(
            interests(subscribed.iter().map(|(interest, _)| interest)),
            interests(&[NamespaceInterest::Namespaces, NamespaceInterest::Tracks])
        );
        for (interest, request_id) in subscribed {
            assert!(
                withdrawn.contains(&(interest, Some(request_id))),
                "{interest:?} withdrew as {withdrawn:?}"
            );
        }
    }

    async fn accepted_subscribe_tracks(
        client: &crate::Session,
        server: &crate::Session,
    ) -> super::RequestStream {
        let (request, handlers) =
            namespace_requests(client, server, NamespaceInterest::Tracks, 1).await;
        handlers[0].ok().await.unwrap();
        request.await.unwrap().unwrap();
        ControlChannel::of(&server.publisher().session.connection())
            .requests()
            .incoming
            .values()
            .find(|stream| {
                stream.kind
                    == super::RequestStreamKind::SubscribeTracks(TrackNamespace::from(["live"]))
            })
            .cloned()
            .unwrap()
    }

    #[tokio::test]
    async fn publish_blocked_reaches_the_subscriber_with_the_full_track_name() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-blocked-event", "moqt").await;
        let stream = accepted_subscribe_tracks(&client, &server).await;

        // Act
        stream
            .sender
            .send(
                &messages::encode_publish_blocked(
                    Revision::Draft18,
                    &TrackNamespace::from(["room"]),
                    &TrackName::from("video"),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let event = next_event(&client).await;

        // Assert: §10.20, the suffix follows the SUBSCRIBE_TRACKS prefix
        let SessionEvent::PublishBlocked(blocked) = event else {
            panic!("expected PUBLISH_BLOCKED, got {event:?}");
        };
        assert_eq!(
            blocked.track_namespace_prefix,
            TrackNamespace::from(["live"])
        );
        assert_eq!(
            blocked.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
        assert_eq!(blocked.track_name, "video");
    }

    #[tokio::test]
    async fn publish_blocked_on_a_subscribe_tracks_stream_keeps_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-blocked", "moqt").await;
        let stream = accepted_subscribe_tracks(&client, &server).await;

        // Act
        stream
            .sender
            .send(
                &messages::encode_publish_blocked(
                    Revision::Draft18,
                    &TrackNamespace::from(["room"]),
                    &TrackName::from("video"),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let _blocked = next_event(&client).await;
        let (request, handlers) =
            namespace_requests(&client, &server, NamespaceInterest::Namespaces, 1).await;
        handlers[0].ok().await.unwrap();

        // Assert: the session survives the PUBLISH_BLOCKED (§6.1), so a later request is answered
        assert!(request.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_publish_the_peer_has_no_stream_for_is_blocked_on_its_subscribe_tracks() {
        for scheme in SCHEMES {
            // Arrange
            let (client, server) = spawn_connected_draft18_sessions(
                &format!("draft18-publish-blocked-send-{scheme}"),
                scheme,
            )
            .await;
            let (request, handlers) =
                namespace_requests(&client, &server, NamespaceInterest::Tracks, 1).await;
            handlers[0].ok().await.unwrap();
            request.await.unwrap().unwrap();
            let _streams = use_up_bidi_streams(&server).await;

            // Act
            let published = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                server.publisher().publish(
                    TrackNamespace::from(["live", "room"]),
                    "video".into(),
                    PublishOption::default(),
                ),
            )
            .await
            .expect("a PUBLISH without a stream must not wait for one");
            let event = next_event(&client).await;

            // Assert: §6.1, PUBLISH_BLOCKED on the SUBSCRIBE_TRACKS stream instead of the PUBLISH
            assert!(
                matches!(published, Err(RequestFailure::PublishBlocked)),
                "{scheme}: {published:?}"
            );
            let SessionEvent::PublishBlocked(blocked) = event else {
                panic!("{scheme}: expected PUBLISH_BLOCKED, got {event:?}");
            };
            assert_eq!(
                blocked.track_namespace_prefix,
                TrackNamespace::from(["live"]),
                "{scheme}"
            );
            assert_eq!(
                blocked.track_namespace,
                TrackNamespace::from(["live", "room"]),
                "{scheme}"
            );
            assert_eq!(blocked.track_name, "video", "{scheme}");
        }
    }

    #[tokio::test]
    async fn a_namespace_subscriber_beside_track_subscribers_hears_the_namespace() {
        // Arrange: 15 SUBSCRIBE_TRACKS on the prefix, so a lookup that could
        // pick one would almost surely do so
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-and-tracks", "moqt").await;
        let mut tracks_streams = Vec::new();
        for _ in 0..15 {
            let (sender, receiver, handler) =
                subscribe_tracks_requested(&client, &server, "live", true).await;
            handler.ok().await.unwrap();
            tracks_streams.push((sender, receiver));
        }
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Act
        server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let announced = next_event(&client).await;

        // Assert
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
    }

    #[tokio::test]
    async fn a_response_of_another_request_kind_closes_the_session_with_a_protocol_violation() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-wrong-response-kind", "moqt").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;
        let stream = incoming_stream(&server, handler.request_id());

        // Act: a SUBSCRIBE is answered by SUBSCRIBE_OK, not REQUEST_OK (§10.5)
        stream
            .sender
            .send(&messages::encode_empty_request_ok(Revision::Draft18).unwrap())
            .await
            .unwrap();
        let closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server.closed()).await;
        let subscribed = tokio::time::timeout(DISCONNECT_TIMEOUT, request).await;

        // Assert
        assert_eq!(
            closed.expect("the client closes the session").code,
            Some(0x3)
        );
        assert!(subscribed.unwrap().unwrap().is_err());
    }

    #[tokio::test]
    async fn a_draft18_fetch_answered_by_request_ok_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-request-ok", "moqt").await;
        let mut subscriber = client.subscriber();
        let _request = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    location(1, 0),
                    FetchOption::default(),
                )
                .await
        });
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };

        // Act: draft-18 answers a FETCH with FETCH_OK (§10.13)
        incoming_stream(&server, handler.request_id)
            .sender
            .send(&messages::encode_empty_request_ok(Revision::Draft18).unwrap())
            .await
            .unwrap();

        // Assert: PROTOCOL_VIOLATION
        assert_eq!(
            close_code(&server, DISCONNECT_TIMEOUT).await,
            Some(Some(0x3))
        );
    }

    async fn subscribe_ended_unanswered(
        name: &str,
        end: impl AsyncFnOnce(&StreamSender),
    ) -> (
        Result<crate::Subscription, RequestFailure>,
        (crate::Session, crate::Session),
    ) {
        let (client, server) = spawn_connected_draft18_sessions(name, "moqt").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;
        let stream = incoming_stream(&server, handler.request_id());
        end(&stream.sender).await;
        (within(request).await.unwrap(), (client, server))
    }

    async fn close_code(server: &crate::Session, wait: std::time::Duration) -> Option<Option<u32>> {
        tokio::time::timeout(wait, server.closed())
            .await
            .ok()
            .map(|closed| closed.code)
    }

    #[tokio::test]
    async fn a_request_stream_finished_before_its_response_closes_the_session() {
        // Act: §5.1 requires a response before the stream ends
        let (subscribed, (_client, server)) =
            subscribe_ended_unanswered("draft18-first-fin", async |sender| {
                sender.close().await.unwrap();
            })
            .await;

        // Assert
        assert!(subscribed.is_err());
        assert_eq!(
            close_code(&server, DISCONNECT_TIMEOUT).await,
            Some(Some(0x3))
        );
    }

    #[tokio::test]
    async fn a_first_response_that_does_not_decode_closes_the_session() {
        // Act
        let (subscribed, (_client, server)) =
            subscribe_ended_unanswered("draft18-first-garbage", async |sender| {
                let empty_subscribe_ok =
                    messages::frame(Revision::Draft18, messages::SUBSCRIBE_OK, &[]).unwrap();
                sender.send(&empty_subscribe_ok).await.unwrap();
            })
            .await;

        // Assert
        assert!(subscribed.is_err());
        assert_eq!(
            close_code(&server, DISCONNECT_TIMEOUT).await,
            Some(Some(0x3))
        );
    }

    #[tokio::test]
    async fn a_request_stream_reset_before_its_response_rejects_the_request() {
        // Act: §3.3.2, the receiver cancels a request it will not answer
        let (subscribed, (_client, server)) =
            subscribe_ended_unanswered("draft18-first-reset", async |sender| {
                sender.reset(super::cancelled()).await.unwrap();
            })
            .await;

        // Assert
        assert!(
            matches!(subscribed, Err(RequestFailure::Rejected { .. })),
            "{subscribed:?}"
        );
        let brief = std::time::Duration::from_millis(100);
        assert_eq!(close_code(&server, brief).await, None);
    }

    #[tokio::test]
    async fn a_request_stream_reset_before_its_response_is_closed_by_the_client() {
        // Arrange: the caller holds the pending answer and does not react to it
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-first-reset-client-close", "moqt").await;
        let _pending = client
            .publisher()
            .begin_publish_namespace(TrackNamespace::from(["room"]))
            .await
            .unwrap();
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

        // Act: the server resets its response half before answering
        let stream = incoming_stream(&server, handler.request_id());
        stream.sender.reset(super::cancelled()).await.unwrap();

        // Assert: the client closes its request half, which the server sees as PUBLISH_NAMESPACE_DONE
        let event = tokio::time::timeout(DISCONNECT_TIMEOUT, server.receive_event()).await;
        assert!(
            matches!(event, Ok(Ok(SessionEvent::PublishNamespaceDone(_)))),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn a_goaway_on_a_subscription_ends_it_with_going_away() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-request-goaway", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let server_connection = server.publisher().session.connection();
        let stream = ControlChannel::of(&server_connection)
            .requests()
            .incoming
            .get(&subscription.request_id())
            .cloned()
            .unwrap();
        let go_away = messages::encode_go_away(
            Revision::Draft18,
            &messages::GoAwayMessage {
                new_session_uri: String::new(),
                request_id: None,
            },
        )
        .unwrap();

        // Act
        stream.sender.send(&go_away).await.unwrap();
        let event = next_event(&client).await;

        // Assert
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.request_id(), subscription.request_id());
        assert_eq!(done.status_code(), PublishDoneCode::GoingAway);
    }

    fn request_go_away(new_session_uri: &str) -> BytesMut {
        messages::encode_go_away(
            Revision::Draft18,
            &messages::GoAwayMessage {
                new_session_uri: new_session_uri.to_string(),
                request_id: None,
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_draft18_goaway_from_the_sender_of_a_request_keeps_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-requester-goaway", "moqt").await;
        let (sender, mut receiver) = raw_subscription(&client, &server).await;

        // Act: an update follows it on the same stream
        sender.send(&request_go_away("")).await.unwrap();
        let handler = requested_update(&client, &server, &sender).await;
        handler.ok(None);
        let response = within(receiver.receive()).await;

        // Assert
        assert!(
            matches!(response, Ok(Some(messages::Message::RequestOk(_)))),
            "{response:?}"
        );
    }

    #[tokio::test]
    async fn a_second_goaway_on_a_request_stream_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-request-goaway-twice", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = outgoing_stream(&client, subscription.request_id());
        stream.sender.send(&request_go_away("")).await.unwrap();

        // Act
        stream.sender.send(&request_go_away("")).await.unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();

        // Assert: §10.4 PROTOCOL_VIOLATION
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    #[tokio::test]
    async fn a_goaway_with_a_new_session_uri_on_a_request_stream_to_the_server_closes_the_session()
    {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-request-goaway-uri", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = outgoing_stream(&client, subscription.request_id());

        // Act
        stream
            .sender
            .send(&request_go_away("moqt://elsewhere"))
            .await
            .unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();

        // Assert: §10.4 PROTOCOL_VIOLATION
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    #[tokio::test]
    async fn a_goaway_forgets_the_publish_namespace_of_a_session_not_following_goaway() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-request-goaway-namespace", "moqt").await;
        let namespace = TrackNamespace::from(["ns"]);
        let publisher = client.publisher();
        let announced_namespace = namespace.clone();
        let request =
            tokio::spawn(async move { publisher.publish_namespace(announced_namespace).await });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Act
        incoming_stream(&server, handler.request_id())
            .sender
            .send(&request_go_away(""))
            .await
            .unwrap();
        let event = next_event(&client).await;

        // Assert
        assert!(
            matches!(event, SessionEvent::PublishNamespaceCancel(_)),
            "{event:?}"
        );
        assert!(!client.publishes_namespace(&namespace));
    }

    #[tokio::test]
    async fn a_goaway_on_one_publish_namespace_keeps_the_other_of_the_same_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-request-goaway-namespaces", "moqt").await;
        let namespace = TrackNamespace::from(["ns"]);
        let mut announced = Vec::new();
        for _ in 0..2 {
            let publisher = client.publisher();
            let announced_namespace = namespace.clone();
            let request =
                tokio::spawn(async move { publisher.publish_namespace(announced_namespace).await });
            let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
            handler.ok().await.unwrap();
            request.await.unwrap().unwrap();
            announced.push(handler);
        }

        // Act
        incoming_stream(&server, announced[0].request_id())
            .sender
            .send(&request_go_away(""))
            .await
            .unwrap();
        let event = next_event(&client).await;

        // Assert
        assert!(
            matches!(event, SessionEvent::PublishNamespaceCancel(_)),
            "{event:?}"
        );
        assert!(client.publishes_namespace(&namespace));
    }

    #[tokio::test]
    async fn a_redirect_with_a_connect_uri_sent_to_the_server_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-redirect-uri-to-server", "moqt").await;
        let (_request, handler) =
            subscribe_requested(&server, &client, SubscribeOption::default()).await;
        let redirect = Redirect {
            connect_uri: "moqt://elsewhere".to_string(),
            ..Redirect::default()
        };

        // Act
        incoming_stream(&client, handler.request_id())
            .sender
            .send(&messages::encode_redirect(Revision::Draft18, &redirect, "").unwrap())
            .await
            .unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();

        // Assert: §10.6.1 PROTOCOL_VIOLATION
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    #[tokio::test]
    async fn a_redirect_naming_a_track_for_a_publish_namespace_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-redirect-namespace-track", "moqt").await;
        let publisher = client.publisher();
        let _request = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["ns"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        let redirect = Redirect {
            track_name: TrackName::from("track"),
            ..Redirect::default()
        };

        // Act
        incoming_stream(&server, handler.request_id())
            .sender
            .send(&messages::encode_redirect(Revision::Draft18, &redirect, "").unwrap())
            .await
            .unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, server.closed())
            .await
            .unwrap();

        // Assert: §10.6.1 PROTOCOL_VIOLATION
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    #[tokio::test]
    async fn a_draft23_redirect_naming_a_track_for_a_subscribe_tracks_closes_the_session() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-redirect-tracks-track").await;
        let (_request, handlers) =
            namespace_requests(&client, &server, NamespaceInterest::Tracks, 1).await;
        let redirect = Redirect {
            track_name: TrackName::from("track"),
            ..Redirect::default()
        };

        // Act
        incoming_stream(&server, handlers[0].request_id())
            .sender
            .send(&messages::encode_redirect(Revision::Draft23, &redirect, "").unwrap())
            .await
            .unwrap();
        let closed = close_code(&server, DISCONNECT_TIMEOUT).await;

        // Assert: §9.4.2.1 INVALID_FIELD
        assert_eq!(closed, Some(Some(0x301)));
    }

    #[tokio::test]
    async fn a_draft23_update_with_a_parameter_its_request_does_not_take_closes_the_session() {
        for (rule, request, parameter) in [
            (
                "PAUSED for a PUBLISH_NAMESPACE",
                RawRequest::PublishNamespace,
                parameters::Parameter::Forward(true),
            ),
            (
                "FILL_PARAMETERS for a PUBLISH_NAMESPACE",
                RawRequest::PublishNamespace,
                parameters::Parameter::RangeFilter {
                    kind: parameters::FILL_PARAMETERS,
                    value: Bytes::from_static(&[0]),
                },
            ),
            (
                "PAUSED for a FETCH",
                RawRequest::Fetch,
                parameters::Parameter::Forward(true),
            ),
            (
                "TRACK_NAMESPACE_PREFIX for a subscription",
                RawRequest::Subscribe,
                parameters::Parameter::TrackNamespacePrefix(TrackNamespace::from(["ns"])),
            ),
        ] {
            // Arrange
            let (client, server) = draft23_sessions("draft23-update-parameters").await;
            let (sender, _receiver) = raw_draft23_request(&client, |id| request.encode(id)).await;
            let _event = next_event(&server).await;
            let mut payload = BytesMut::new();
            let connection = client.publisher().session.connection();
            codec::put_vi64(&mut payload, connection.control.take_request_id().await);
            parameters::put_parameters(Revision::Draft23, &mut payload, &[parameter]).unwrap();

            // Act
            sender
                .send(
                    &messages::frame(Revision::Draft23, messages::REQUEST_UPDATE, &payload)
                        .unwrap(),
                )
                .await
                .unwrap();
            let closed = close_code(&client, DISCONNECT_TIMEOUT).await;

            // Assert: §9.19.1 INVALID_PARAMETER
            assert_eq!(closed, Some(Some(0x305)), "{rule}");
        }
    }

    #[tokio::test]
    async fn a_publish_names_the_latest_of_two_subscribe_tracks_with_its_prefix() {
        // Arrange: many prefixes, so that picking either of a pair by HashMap
        // order cannot pass for all of them
        let (client, server) = draft23_sessions("draft23-subscribe-tracks-twice").await;
        let mut latest = Vec::new();
        for index in 0..20 {
            let namespace = TrackNamespace::from([format!("ns{index}").as_str()]);
            let mut request_id = 0;
            for _ in 0..2 {
                let subscriber = client.subscriber();
                let namespace = namespace.clone();
                let subscribing = tokio::spawn(async move {
                    subscriber
                        .subscribe_tracks(namespace, SubscribeTracksOption::default())
                        .await
                });
                let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
                    panic!("expected SUBSCRIBE_TRACKS");
                };
                handler.ok().await.unwrap();
                request_id = within(subscribing).await.unwrap().unwrap();
            }
            latest.push((namespace, request_id));
        }

        for (namespace, request_id) in latest {
            // Act
            let publisher = server.publisher();
            let _publishing = tokio::spawn(async move {
                publisher
                    .publish(namespace, "track".into(), PublishOption::default())
                    .await
            });
            let SessionEvent::Publish(handler) = next_event(&client).await else {
                panic!("expected PUBLISH");
            };

            // Assert
            assert_eq!(handler.subscribe_tracks_id, Some(request_id));
        }
    }

    fn default_priority_property(priority: u64) -> KeyValuePair {
        KeyValuePair {
            key: 0x0E,
            value: VariantType::Even(priority),
        }
    }

    async fn subscribe_answered_with_track_properties(
        client: &crate::Session,
        server: &crate::Session,
        track_alias: u64,
        track_properties: &[KeyValuePair],
    ) -> (
        Result<crate::Subscription, RequestFailure>,
        SubscribeHandler,
    ) {
        let (request, handler) =
            subscribe_requested(client, server, SubscribeOption::default()).await;
        let stream = incoming_stream(server, handler.request_id());
        let mut payload = BytesMut::new();
        codec::put_vi64(&mut payload, track_alias);
        parameters::put_parameters(Revision::Draft18, &mut payload, &[]).unwrap();
        codec::put_key_value_pairs(&mut payload, track_properties).unwrap();
        stream
            .sender
            .send(&messages::frame(Revision::Draft18, messages::SUBSCRIBE_OK, &payload).unwrap())
            .await
            .unwrap();
        (request.await.unwrap(), handler)
    }

    async fn subscribed_with_track_properties(
        client: &crate::Session,
        server: &crate::Session,
        track_alias: u64,
        track_properties: &[KeyValuePair],
    ) -> (crate::Subscription, SubscribeHandler) {
        let (subscription, handler) =
            subscribe_answered_with_track_properties(client, server, track_alias, track_properties)
                .await;
        (subscription.unwrap(), handler)
    }

    async fn raw_publish(
        publisher: &crate::Session,
        track_alias: u64,
        track_properties: &[KeyValuePair],
    ) -> (StreamSender, MessageReceiver) {
        let connection = publisher.publisher().session.connection();
        let revision = ControlChannel::of(&connection).revision();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let mut payload = BytesMut::new();
        codec::put_vi64(&mut payload, connection.control.take_request_id().await);
        codec::put_full_track_name(
            &mut payload,
            &TrackNamespace::from(["ns"]),
            &TrackName::from("track"),
        )
        .unwrap();
        codec::put_vi64(&mut payload, track_alias);
        parameters::put_parameters(revision, &mut payload, &[]).unwrap();
        codec::put_key_value_pairs(&mut payload, track_properties).unwrap();
        let sender = StreamSender::new(send_stream);
        sender
            .send(&messages::frame(revision, messages::PUBLISH, &payload).unwrap())
            .await
            .unwrap();
        (
            sender,
            MessageReceiver::new(receive_stream, MessageDecoder(revision)),
        )
    }

    async fn send_raw_stream(session: &crate::Session, bytes: &[u8]) {
        let connection = session.publisher().session.connection();
        let sender = StreamSender::new(connection.transport.open_uni().await.unwrap());
        sender.send(&BytesMut::from(bytes)).await.unwrap();
        sender.close().await.unwrap();
    }

    async fn next_stream_object(
        receiver: &mut DataReceiver,
    ) -> (crate::object::SubgroupStart, Object) {
        let mut stream = next_subgroup(receiver).await;
        let Some(Subgroup::Header(start)) = stream.receive().await.unwrap() else {
            panic!("expected the subgroup header");
        };
        let Some(Subgroup::Object(object)) = stream.receive().await.unwrap() else {
            panic!("expected an object");
        };
        (start, object)
    }

    #[tokio::test]
    async fn subgroups_inherit_the_default_publisher_priority_of_the_subscribe_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-default-priority-stream", "moqt").await;
        let (subscription, _handler) =
            subscribed_with_track_properties(&client, &server, 4, &[default_priority_property(9)])
                .await;

        // Act: a header without priority (type 0x30), then one with 200 (0x10)
        send_raw_stream(&server, &[0x30, 4, 0, 0, 1, b'a']).await;
        let mut receiver = data_receiver(&client, &subscription).await;
        let (inherited_start, inherited) = next_stream_object(&mut receiver).await;
        send_raw_stream(&server, &[0x10, 4, 1, 200, 0, 1, b'b']).await;
        let (explicit_start, explicit) = next_stream_object(&mut receiver).await;

        // Assert
        assert_eq!(inherited_start.publisher_priority, 9);
        assert_eq!(inherited.publisher_priority, 9);
        assert_eq!(explicit_start.publisher_priority, 200);
        assert_eq!(explicit.publisher_priority, 200);
    }

    #[tokio::test]
    async fn a_datagram_without_priority_takes_the_track_default_or_128() {
        for (properties, expected) in [(vec![default_priority_property(9)], 9), (vec![], 128)] {
            // Arrange
            let (client, server) =
                spawn_connected_draft18_sessions("draft18-default-priority-datagram", "moqt").await;
            let (subscription, _handler) =
                subscribed_with_track_properties(&client, &server, 4, &properties).await;

            // Act: type 0x0C omits the priority and the Object ID
            server
                .publisher()
                .session
                .connection()
                .transport
                .send_datagram(BytesMut::from(&[0x0C, 4, 0, b'd'][..]))
                .unwrap();
            let object = next_datagram(&mut data_receiver(&client, &subscription).await).await;

            // Assert
            assert_eq!(object.publisher_priority, expected, "{properties:?}");
        }
    }

    #[tokio::test]
    async fn a_datagram_without_priority_takes_the_default_its_publish_announces() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-default-priority-publish", "moqt").await;
        let _publish_stream = raw_publish(&client, 6, &[default_priority_property(9)]).await;
        let subscription = accept_publish(&server).await;

        // Act
        client
            .publisher()
            .session
            .connection()
            .transport
            .send_datagram(BytesMut::from(&[0x0C, 6, 0, b'd'][..]))
            .unwrap();
        let object = next_datagram(&mut data_receiver(&server, &subscription).await).await;

        // Assert
        assert_eq!(object.publisher_priority, 9);
    }

    #[tokio::test]
    async fn a_max_cache_duration_inside_immutable_properties_reaches_the_subscription() {
        let max_cache_duration = KeyValuePair {
            key: 0x04,
            value: VariantType::Even(50),
        };
        let mut contents = BytesMut::new();
        codec::put_key_value_pairs(&mut contents, std::slice::from_ref(&max_cache_duration))
            .unwrap();
        let immutable = KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(contents.freeze()),
        };
        for properties in [vec![immutable], vec![max_cache_duration]] {
            // Arrange
            let (client, server) =
                spawn_connected_draft18_sessions("draft18-immutable-max-cache-duration", "moqt")
                    .await;

            // Act
            let (subscription, _handler) =
                subscribed_with_track_properties(&client, &server, 4, &properties).await;

            // Assert
            assert_eq!(
                subscription.track_properties().max_cache_duration(),
                Some(50),
                "{properties:?}"
            );
        }
    }

    fn properties_without_a_field() -> Vec<KeyValuePair> {
        vec![
            messages::immutable_application_property(),
            KeyValuePair {
                key: 0x38,
                value: VariantType::Even(1),
            },
        ]
    }

    #[tokio::test]
    async fn track_properties_without_a_field_reach_the_subscription_as_received() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-other-track-properties", "moqt").await;

        // Act
        let (subscription, _handler) =
            subscribed_with_track_properties(&client, &server, 4, &properties_without_a_field())
                .await;

        // Assert
        assert_eq!(
            *subscription.track_properties(),
            TrackProperties::from_pairs(properties_without_a_field())
        );
    }

    #[tokio::test]
    async fn a_subscribe_ok_carries_the_handlers_track_properties_and_nothing_else() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-send-other-track-properties", "moqt").await;
        let (_sender, mut receiver, mut handler) = raw_subscribe(&client, &server).await;
        handler.track_properties = TrackProperties::from_pairs(properties_without_a_field());

        // Act
        handler.ok(0, ContentExists::False).await.unwrap();

        // Assert: §2.5 / §12.5, no DEFAULT PUBLISHER GROUP ORDER is added
        let response = within(receiver.receive()).await.unwrap();
        let Some(messages::Message::SubscribeOk(subscribe_ok)) = response else {
            panic!("expected SUBSCRIBE_OK, got {response:?}");
        };
        assert_eq!(
            subscribe_ok.track_properties,
            TrackProperties::from_pairs(properties_without_a_field())
        );
    }

    #[tokio::test]
    async fn a_subscribe_ok_with_a_mandatory_track_property_fails_the_subscribe() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-mandatory-subscribe-ok", "moqt").await;

        // Act
        let (result, _handler) = subscribe_answered_with_track_properties(
            &client,
            &server,
            4,
            &mandatory_track_properties()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
        )
        .await;

        // Assert
        assert!(
            matches!(
                &result,
                Err(RequestFailure::Rejected {
                    code: RequestErrorCode::UnsupportedExtension,
                    ..
                })
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_publish_with_a_mandatory_track_property_is_refused() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-mandatory-publish", "moqt").await;

        // Act
        let (_sender, mut receiver) = raw_publish(
            &client,
            6,
            &mandatory_track_properties()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
        )
        .await;
        let response = within(receiver.receive()).await.unwrap();

        // Assert
        let Some(messages::Message::RequestError(error)) = response else {
            panic!("expected REQUEST_ERROR, got {response:?}");
        };
        assert_eq!(error.code, RequestErrorCode::UnsupportedExtension);
    }

    fn greased_mandatory_range_property() -> [KeyValuePair; 1] {
        [KeyValuePair {
            key: 0x401D,
            value: VariantType::Odd(Bytes::from_static(b"grease")),
        }]
    }

    #[tokio::test]
    async fn a_draft18_publish_with_a_greased_mandatory_track_property_is_refused() {
        // Arrange
        let (client, _server) =
            spawn_connected_draft18_sessions("draft18-greased-mandatory-publish", "moqt").await;

        // Act
        let (_sender, mut receiver) =
            raw_publish(&client, 6, &greased_mandatory_range_property()).await;
        let response = within(receiver.receive()).await.unwrap();

        // Assert: draft-18 exempts no value in the Mandatory range
        let Some(messages::Message::RequestError(error)) = response else {
            panic!("expected REQUEST_ERROR, got {response:?}");
        };
        assert_eq!(error.code, RequestErrorCode::UnsupportedExtension);
    }

    #[tokio::test]
    async fn a_draft23_publish_with_a_greased_mandatory_track_property_is_accepted() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-greased-mandatory-publish").await;

        // Act
        let (_sender, _receiver) =
            raw_publish(&client, 6, &greased_mandatory_range_property()).await;

        // Assert: draft-23 §3.7, a grease value is not a Mandatory Track Property
        let event = next_event(&server).await;
        assert!(matches!(event, SessionEvent::Publish(_)), "{event:?}");
    }

    #[tokio::test]
    async fn a_publish_with_malformed_immutable_properties_is_refused_before_the_application() {
        // Arrange: Immutable Properties holding Type 0x04 without its value
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-malformed-publish", "moqt").await;
        let properties = [KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(Bytes::from_static(&[0x04])),
        }];

        // Act
        let (_sender, mut receiver) = raw_publish(&client, 6, &properties).await;
        let response = within(receiver.receive()).await.unwrap();

        // Assert: §12.7, §2.4.2; the application, e.g. a relay, never sees
        // the PUBLISH, so it has no track to latch
        let Some(messages::Message::RequestError(error)) = response else {
            panic!("expected REQUEST_ERROR, got {response:?}");
        };
        assert_eq!(error.code, RequestErrorCode::MalformedTrack);
        let event = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            server.receive_event(),
        )
        .await;
        assert!(event.is_err(), "{event:?}");
    }

    #[tokio::test]
    async fn a_subscribe_refused_with_malformed_track_fails_as_malformed_track() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-subscribe-malformed-track", "moqt").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;

        // Act: the publisher, e.g. a relay that latched the track, refuses it
        handler
            .error(RequestErrorCode::MalformedTrack, "malformed".to_string())
            .await
            .unwrap();

        // Assert: §2.4.2, §10.6 MALFORMED_TRACK reaches the subscriber as such
        let result = request.await.unwrap();
        assert!(
            matches!(
                &result,
                Err(RequestFailure::Rejected {
                    code: RequestErrorCode::MalformedTrack,
                    ..
                })
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_subscribe_ok_with_malformed_immutable_properties_fails_the_subscribe() {
        let immutable = |contents: Vec<u8>| KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(Bytes::from(contents)),
        };
        for properties in [
            vec![immutable(vec![0x04])],
            vec![immutable(vec![0x0B, 0x00])],
        ] {
            // Arrange
            let (client, server) =
                spawn_connected_draft18_sessions("draft18-malformed-immutable", "moqt").await;

            // Act
            let (result, _handler) =
                subscribe_answered_with_track_properties(&client, &server, 4, &properties).await;

            // Assert: §12.7
            assert!(
                matches!(
                    &result,
                    Err(RequestFailure::Rejected {
                        code: RequestErrorCode::MalformedTrack,
                        ..
                    })
                ),
                "{properties:?}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_goaway_on_a_namespace_subscription_withdraws_its_namespaces_once() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-goaway", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        for namespace in [["live", "room"], ["live", "hall"]] {
            server
                .publisher()
                .publish_namespace(TrackNamespace::from(namespace))
                .await
                .unwrap();
            let SessionEvent::PublishNamespace(_) = next_event(&client).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
        }
        let stream = ControlChannel::of(&server.publisher().session.connection())
            .requests()
            .incoming
            .values()
            .find(|stream| {
                stream.kind
                    == super::RequestStreamKind::SubscribeNamespace(TrackNamespace::from(["live"]))
            })
            .cloned()
            .unwrap();
        let go_away = messages::encode_go_away(
            Revision::Draft18,
            &messages::GoAwayMessage {
                new_session_uri: String::new(),
                request_id: None,
            },
        )
        .unwrap();

        // Act
        stream.sender.send(&go_away).await.unwrap();
        let mut withdrawn = Vec::new();
        for _ in 0..2 {
            let event = next_event(&client).await;
            let SessionEvent::PublishNamespaceDone(done) = event else {
                panic!("expected PUBLISH_NAMESPACE_DONE, got {event:?}");
            };
            withdrawn.push(done.track_namespace.clone());
        }
        let later = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            client.receive_event(),
        )
        .await;

        // Assert
        withdrawn.sort();
        assert_eq!(
            withdrawn,
            [
                TrackNamespace::from(["live", "hall"]),
                TrackNamespace::from(["live", "room"])
            ]
        );
        assert!(later.is_err(), "no duplicate withdrawal: {later:?}");
        assert!(
            ControlChannel::of(&client.publisher().session.connection())
                .requests()
                .outgoing
                .is_empty()
        );
    }

    fn incoming_stream(session: &crate::Session, request_id: u64) -> super::RequestStream {
        ControlChannel::of(&session.publisher().session.connection())
            .requests()
            .incoming
            .get(&request_id)
            .cloned()
            .unwrap()
    }

    fn outgoing_stream(session: &crate::Session, request_id: u64) -> super::RequestStream {
        ControlChannel::of(&session.publisher().session.connection())
            .requests()
            .outgoing
            .get(&request_id)
            .cloned()
            .unwrap()
    }

    fn request_update(request_id: u64, parameters: &[parameters::Parameter]) -> BytesMut {
        let mut payload = BytesMut::new();
        codec::put_vi64(&mut payload, request_id);
        parameters::put_parameters(Revision::Draft18, &mut payload, parameters).unwrap();
        messages::frame(Revision::Draft18, messages::REQUEST_UPDATE, &payload).unwrap()
    }

    fn raw_draft18_request_ok(
        parameters: &[parameters::Parameter],
        track_properties: &[KeyValuePair],
    ) -> BytesMut {
        let mut payload = BytesMut::new();
        parameters::put_parameters(Revision::Draft18, &mut payload, parameters).unwrap();
        codec::put_key_value_pairs(&mut payload, track_properties).unwrap();
        messages::frame(Revision::Draft18, messages::REQUEST_OK, &payload).unwrap()
    }

    /// Writes `request_ok` raw where `answering` names it, and returns the code
    /// the endpoint that reads it closes the session with, `None` while the
    /// session is still open after `wait`.
    async fn close_code_over_request_ok(
        answering: &str,
        request_ok: &BytesMut,
        wait: Duration,
    ) -> Option<Option<u32>> {
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-request-ok-scope", "moqt").await;
        if answering == "REQUEST_UPDATE_OK on a PUBLISH" {
            let (sender, _receiver, _accepted) = accepted_raw_publish(&client, &server).await;
            sender.send(request_ok).await.unwrap();
            return close_code(&client, wait).await;
        }
        if answering == "REQUEST_UPDATE_OK" {
            let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
            let stream = incoming_stream(&server, subscription.request_id());
            stream.sender.send(request_ok).await.unwrap();
            return close_code(&server, wait).await;
        }
        let publisher = client.publisher();
        let subscriber = client.subscriber();
        let request = answering.to_string();
        let requesting = tokio::spawn(async move {
            match request.as_str() {
                "PUBLISH_OK" => drop(
                    publisher
                        .publish(["ns"].into(), "track".into(), PublishOption::default())
                        .await,
                ),
                "PUBLISH_NAMESPACE_OK" => drop(publisher.publish_namespace(["ns"].into()).await),
                "SUBSCRIBE_NAMESPACE_OK" => drop(
                    subscriber
                        .subscribe_namespace(["ns"].into(), NamespaceInterest::Namespaces)
                        .await,
                ),
                "TRACK_STATUS_OK" => drop(
                    subscriber
                        .track_status(["ns"].into(), "track".into(), vec![])
                        .await,
                ),
                request => panic!("unknown request {request}"),
            }
        });
        let event = next_event(&server).await;
        let request_id = match &event {
            SessionEvent::Publish(handler) => handler.request_id,
            SessionEvent::PublishNamespace(handler) => handler.request_id(),
            SessionEvent::SubscribeNameSpace(handler) => handler.request_id(),
            SessionEvent::TrackStatus(handler) => handler.request_id(),
            event => panic!("{answering}: {event:?}"),
        };
        let stream = incoming_stream(&server, request_id);
        stream.sender.send(request_ok).await.unwrap();
        let code = close_code(&server, wait).await;
        if code.is_some() {
            within(requesting).await.unwrap();
        }
        code
    }

    #[tokio::test]
    async fn track_properties_in_a_request_ok_close_the_session() {
        // Arrange
        let properties = [KeyValuePair {
            key: 0x30,
            value: VariantType::Even(1),
        }];
        let request_ok = raw_draft18_request_ok(&[], &properties);
        for answering in [
            "PUBLISH_OK",
            "PUBLISH_NAMESPACE_OK",
            "SUBSCRIBE_NAMESPACE_OK",
            "REQUEST_UPDATE_OK",
            "REQUEST_UPDATE_OK on a PUBLISH",
        ] {
            // Act
            let code = close_code_over_request_ok(answering, &request_ok, DISCONNECT_TIMEOUT).await;

            // Assert: §10.5 PROTOCOL_VIOLATION
            assert_eq!(code, Some(Some(0x3)), "{answering}");
        }
    }

    #[tokio::test]
    async fn a_parameter_its_request_ok_does_not_take_closes_the_session() {
        // Arrange
        let largest = parameters::Parameter::LargestObject(location(1, 0));
        let forward = parameters::Parameter::Forward(true);
        let priority = parameters::Parameter::SubscriberPriority(1);
        let expires = parameters::Parameter::Expires(1_000);
        for (answering, parameter) in [
            ("PUBLISH_OK", &largest),
            ("PUBLISH_NAMESPACE_OK", &expires),
            ("SUBSCRIBE_NAMESPACE_OK", &largest),
            ("TRACK_STATUS_OK", &forward),
            ("REQUEST_UPDATE_OK", &priority),
            ("REQUEST_UPDATE_OK on a PUBLISH", &forward),
        ] {
            let request_ok = raw_draft18_request_ok(std::slice::from_ref(parameter), &[]);

            // Act
            let code = close_code_over_request_ok(answering, &request_ok, DISCONNECT_TIMEOUT).await;

            // Assert: §10.2.1 PROTOCOL_VIOLATION
            assert_eq!(code, Some(Some(0x3)), "{answering} with {parameter:?}");
        }
    }

    #[tokio::test]
    async fn a_parameter_its_request_ok_takes_keeps_the_session_open() {
        // Arrange
        let largest = parameters::Parameter::LargestObject(location(1, 0));
        let expires = parameters::Parameter::Expires(1_000);
        for (answering, parameter) in [
            ("PUBLISH_OK", &expires),
            ("TRACK_STATUS_OK", &expires),
            ("TRACK_STATUS_OK", &largest),
            ("REQUEST_UPDATE_OK", &expires),
            ("REQUEST_UPDATE_OK on a PUBLISH", &largest),
        ] {
            let request_ok = raw_draft18_request_ok(std::slice::from_ref(parameter), &[]);

            // Act
            let code =
                close_code_over_request_ok(answering, &request_ok, Duration::from_millis(100))
                    .await;

            // Assert
            assert_eq!(code, None, "{answering} with {parameter:?}");
        }
    }

    #[tokio::test]
    async fn a_request_update_keeps_what_it_does_not_change() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-update", "moqt").await;
        let option = SubscribeOption {
            subscriber_priority: 7,
            filter_type: FilterType::LargestObject,
            ..SubscribeOption::default()
        };
        let subscription = subscribed(&client, &server, option).await;
        let stream = outgoing_stream(&client, subscription.request_id());
        let connection = client.publisher().session.connection();
        let update = request_update(
            connection.control.take_request_id().await,
            &[parameters::Parameter::Forward(false)],
        );

        // Act: an update that changes only FORWARD
        stream.sender.send(&update).await.unwrap();
        let event = next_event(&server).await;

        // Assert: §10.2.9 an omitted SUBSCRIPTION_FILTER leaves the filter unchanged
        let SessionEvent::SubscribeUpdate(update) = event else {
            panic!("expected SUBSCRIBE_UPDATE, got {event:?}");
        };
        assert_eq!(update.subscription_request_id(), subscription.request_id());
        assert!(!update.forward());
        assert_eq!(update.subscriber_priority(), 7);
        assert_eq!(update.filter(), None);
    }

    #[tokio::test]
    async fn a_new_group_request_belongs_to_the_update_that_carries_it() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-new-group", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = outgoing_stream(&client, subscription.request_id());
        let connection = client.publisher().session.connection();
        let asking = request_update(
            connection.control.take_request_id().await,
            &[parameters::Parameter::NewGroupRequest(4)],
        );
        let pausing = request_update(
            connection.control.take_request_id().await,
            &[parameters::Parameter::Forward(false)],
        );

        // Act
        stream.sender.send(&asking).await.unwrap();
        let asked = next_event(&server).await;
        stream.sender.send(&pausing).await.unwrap();
        let paused = next_event(&server).await;

        // Assert: §10.2.13 the request is not state a later update repeats
        let (SessionEvent::SubscribeUpdate(asked), SessionEvent::SubscribeUpdate(paused)) =
            (asked, paused)
        else {
            panic!("expected two SUBSCRIBE_UPDATEs");
        };
        assert_eq!(asked.new_group_request(), Some(4));
        assert!(asked.forward());
        assert_eq!(paused.new_group_request(), None);
    }

    #[tokio::test]
    async fn a_request_update_hands_over_the_filter_it_carries() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-filter", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = outgoing_stream(&client, subscription.request_id());
        let update = request_update(
            client
                .publisher()
                .session
                .connection()
                .control
                .take_request_id()
                .await,
            &[parameters::Parameter::SubscriptionFilter(
                FilterType::NextGroupStart,
            )],
        );

        // Act
        stream.sender.send(&update).await.unwrap();
        let event = next_event(&server).await;

        // Assert: a relative filter is left for the publisher to resolve
        let SessionEvent::SubscribeUpdate(update) = event else {
            panic!("expected SUBSCRIBE_UPDATE, got {event:?}");
        };
        assert_eq!(update.filter(), Some(FilterType::NextGroupStart));
    }

    async fn raw_subscribe(
        client: &crate::Session,
        server: &crate::Session,
    ) -> (StreamSender, MessageReceiver, SubscribeHandler) {
        let connection = client.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let receiver = MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft18));
        let subscribe = messages::encode_subscribe(
            Revision::Draft18,
            &Subscribe {
                request_id: connection.control.take_request_id().await,
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("track"),
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                forward: true,
                filter_type: FilterType::LargestObject,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
                range_filters: Default::default(),
            },
        )
        .unwrap();
        sender.send(&subscribe).await.unwrap();
        let SessionEvent::Subscribe(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE");
        };
        (sender, receiver, handler)
    }

    async fn raw_subscription(
        client: &crate::Session,
        server: &crate::Session,
    ) -> (StreamSender, MessageReceiver) {
        let (sender, mut receiver, handler) = raw_subscribe(client, server).await;
        handler.ok(0, ContentExists::False).await.unwrap();
        let response = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(response, Some(messages::Message::SubscribeOk(_))),
            "{response:?}"
        );
        (sender, receiver)
    }

    async fn requested_update(
        client: &crate::Session,
        server: &crate::Session,
        stream: &StreamSender,
    ) -> SubscribeUpdateHandler {
        let request_id = client
            .publisher()
            .session
            .connection()
            .control
            .take_request_id()
            .await;
        stream
            .send(&request_update(
                request_id,
                &[parameters::Parameter::Forward(true)],
            ))
            .await
            .unwrap();
        let event = next_event(server).await;
        let SessionEvent::SubscribeUpdate(handler) = event else {
            panic!("expected SUBSCRIBE_UPDATE, got {event:?}");
        };
        handler
    }

    #[tokio::test]
    async fn a_request_update_is_answered_with_the_largest_object_the_publisher_gives() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-largest", "moqt").await;
        let (sender, mut receiver) = raw_subscription(&client, &server).await;
        let handler = requested_update(&client, &server, &sender).await;
        let largest = location(3, 1);

        // Act
        let told = handler.ok(Some(largest));
        let response = within(receiver.receive()).await.unwrap();

        // Assert: §10.2.11 LARGEST_OBJECT
        assert_eq!(told, UpdateAnswer::Accepted { largest_told: true });
        let Some(messages::Message::RequestOk(ok)) = response else {
            panic!("expected REQUEST_OK, got {response:?}");
        };
        assert_eq!(
            ok.parameters,
            vec![parameters::Parameter::LargestObject(largest)]
        );
    }

    #[tokio::test]
    async fn a_request_update_whose_handler_is_dropped_gets_a_request_ok_without_largest_object() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-dropped", "moqt").await;
        let (sender, mut receiver) = raw_subscription(&client, &server).await;
        let handler = requested_update(&client, &server, &sender).await;

        // Act
        drop(handler);
        let response = within(receiver.receive()).await.unwrap();

        // Assert
        let Some(messages::Message::RequestOk(ok)) = response else {
            panic!("expected REQUEST_OK, got {response:?}");
        };
        assert!(ok.parameters.is_empty(), "{:?}", ok.parameters);
    }

    fn largest(group_id: u64, object_id: u64) -> Location {
        Location {
            group_id,
            object_id,
        }
    }

    async fn request_ok_largest(receiver: &mut MessageReceiver) -> Option<Location> {
        let response = within(receiver.receive()).await.unwrap();
        let Some(messages::Message::RequestOk(ok)) = response else {
            panic!("expected REQUEST_OK, got {response:?}");
        };
        ok.parameters.iter().find_map(|parameter| match parameter {
            parameters::Parameter::LargestObject(largest) => Some(*largest),
            _ => None,
        })
    }

    #[tokio::test]
    async fn a_second_request_update_is_read_while_the_first_is_unanswered() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-read-on", "moqt").await;
        let (sender, _receiver) = raw_subscription(&client, &server).await;
        let _first = requested_update(&client, &server, &sender).await;

        // Act
        let second = requested_update(&client, &server, &sender).await;

        // Assert
        assert!(second.forward());
    }

    #[tokio::test]
    async fn request_update_answers_go_out_in_the_order_the_updates_arrived() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-answer-order", "moqt").await;
        let (sender, mut receiver) = raw_subscription(&client, &server).await;
        let first = requested_update(&client, &server, &sender).await;
        let second = requested_update(&client, &server, &sender).await;

        // Act
        second.ok(Some(largest(5, 0)));
        first.ok(Some(largest(4, 0)));

        // Assert: §10.9, one answer per update in the order they arrived
        assert_eq!(request_ok_largest(&mut receiver).await, Some(largest(4, 0)));
        assert_eq!(request_ok_largest(&mut receiver).await, Some(largest(5, 0)));
    }

    #[tokio::test]
    async fn an_unanswered_request_update_gets_request_error_timeout() {
        // Arrange
        let (client, server) = in_memory_draft18_sessions().await;
        let (sender, mut receiver) = raw_subscription(&client, &server).await;
        let handler = requested_update(&client, &server, &sender).await;
        tokio::time::pause();

        // Act
        let response = receiver.receive().await.unwrap();
        tokio::time::resume();
        let late = handler.ok(Some(largest(4, 0)));

        // Assert: §10.6 TIMEOUT; §10.9.1 the update failed
        let Some(messages::Message::RequestError(error)) = response else {
            panic!("expected REQUEST_ERROR, got {response:?}");
        };
        assert_eq!(error.code, RequestErrorCode::Timeout);
        assert_eq!(late, UpdateAnswer::Failed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_update_timeout_on_an_unanswered_subscribe_does_not_answer_before_it() {
        // Arrange: the peer pipelines an update before the SUBSCRIBE is answered
        let (client, server) = in_memory_draft18_sessions().await;
        let (sender, mut receiver, subscribe) = raw_subscribe(&client, &server).await;
        let _update = requested_update(&client, &server, &sender).await;

        // Act: the update's timeout passes while the SUBSCRIBE is pending, then the SUBSCRIBE is refused
        tokio::time::sleep(CONTROL_MESSAGE_RESPONSE_TIMEOUT + Duration::from_millis(100)).await;
        subscribe
            .error(RequestErrorCode::Unauthorized, "refused".to_string())
            .await
            .unwrap();
        let first = within(receiver.receive()).await.unwrap();
        let end = within(receiver.receive()).await.unwrap();

        // Assert: only the SUBSCRIBE's answer goes out; nothing answers its update
        let Some(messages::Message::RequestError(error)) = first else {
            panic!("expected REQUEST_ERROR, got {first:?}");
        };
        assert_eq!(error.code, RequestErrorCode::Unauthorized);
        assert_eq!(error.reason, "refused");
        assert!(end.is_none(), "{end:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_update_timeout_starts_when_the_subscribe_ok_is_written() {
        // Arrange: the peer sends an update before the SUBSCRIBE is answered
        let (client, server) = in_memory_draft18_sessions().await;
        let (sender, mut receiver, subscribe) = raw_subscribe(&client, &server).await;
        let update = requested_update(&client, &server, &sender).await;

        // Act: more than the timeout passes before SUBSCRIBE_OK is written
        tokio::time::sleep(CONTROL_MESSAGE_RESPONSE_TIMEOUT + Duration::from_millis(100)).await;
        subscribe.ok(0, ContentExists::False).await.unwrap();
        let first = within(receiver.receive()).await.unwrap();
        tokio::time::sleep(CONTROL_MESSAGE_RESPONSE_TIMEOUT + Duration::from_millis(100)).await;
        let second = within(receiver.receive()).await.unwrap();

        // Assert: SUBSCRIBE_OK comes first, then the update times out from the write
        assert!(
            matches!(first, Some(messages::Message::SubscribeOk(_))),
            "{first:?}"
        );
        let Some(messages::Message::RequestError(error)) = second else {
            panic!("expected REQUEST_ERROR, got {second:?}");
        };
        assert_eq!(error.code, RequestErrorCode::Timeout);
        assert_eq!(update.ok(Some(largest(1, 0))), UpdateAnswer::Failed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_update_answered_before_the_subscribe_ok_is_answered_after_it() {
        // Arrange: the peer pipelines an update before the SUBSCRIBE is answered
        let (client, server) = in_memory_draft18_sessions().await;
        let (sender, mut receiver, subscribe) = raw_subscribe(&client, &server).await;
        let update = requested_update(&client, &server, &sender).await;

        // Act: the application answers the update while the SUBSCRIBE is still unanswered
        let told = largest(4, 0);
        assert_eq!(
            update.ok(Some(told)),
            UpdateAnswer::Accepted { largest_told: true }
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        subscribe.ok(0, ContentExists::False).await.unwrap();
        let first = within(receiver.receive()).await.unwrap();
        let second = request_ok_largest(&mut receiver).await;

        // Assert: §10.9 the update's answer follows the SUBSCRIBE's answer
        assert!(
            matches!(first, Some(messages::Message::SubscribeOk(_))),
            "{first:?}"
        );
        assert_eq!(second, Some(told));
    }

    #[tokio::test]
    async fn a_peer_reset_is_noticed_while_a_request_update_answer_is_pending() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-reset", "moqt").await;
        let (sender, _receiver) = raw_subscription(&client, &server).await;
        let _unanswered = requested_update(&client, &server, &sender).await;

        // Act
        sender.reset(0).await.unwrap();
        let event = next_event(&server).await;

        // Assert: §3.3.2 the reset withdraws the subscription
        assert!(
            matches!(event, SessionEvent::Unsubscribe(_)),
            "expected UNSUBSCRIBE, got {event:?}"
        );
    }

    #[tokio::test]
    async fn a_subscription_still_gets_publish_done_after_its_update_is_refused() {
        // Arrange: the publisher answers the update with REQUEST_ERROR (§10.9.1)
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-refused", "moqt").await;
        let (request, handler) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;
        let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
        let subscription = request.await.unwrap().unwrap();
        let subscriber = client.subscriber();
        let _unanswered =
            sent_update(subscriber.update_forward(&subscription, false), &server).await;
        let refusal = messages::encode_request_error(
            Revision::Draft18,
            RequestErrorCode::InternalError,
            "refused",
        )
        .unwrap();
        incoming_stream(&server, handler.request_id())
            .sender
            .send(&refusal)
            .await
            .unwrap();

        // Act
        server
            .publisher()
            .publish_done(
                &handler.into_subscription(track_alias),
                PublishDoneCode::UpdateFailed,
                0,
                "update failed".into(),
            )
            .await
            .unwrap();
        let event = next_event(&client).await;

        // Assert
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.status_code(), PublishDoneCode::UpdateFailed);
    }

    #[tokio::test]
    async fn a_second_publish_done_for_the_same_publish_fails() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-done-twice", "moqt").await;
        let track = published_track_between(client, server).await;
        within(track.client.publisher().publish_done(
            &track.published,
            PublishDoneCode::TrackEnded,
            0,
            String::new(),
        ))
        .await
        .unwrap();

        // Act
        let second = within(track.client.publisher().publish_done(
            &track.published,
            PublishDoneCode::TrackEnded,
            0,
            String::new(),
        ))
        .await;

        // Assert: the publish stream closed without being withdrawn
        assert!(second.is_err(), "{second:?}");
    }

    #[tokio::test]
    async fn publish_done_for_a_rejected_subscribe_fails() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-rejected-subscribe-done", "moqt").await;
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE");
        };
        within(handler.error(RequestErrorCode::Unauthorized, "not allowed".into()))
            .await
            .unwrap();
        assert!(within(request).await.unwrap().is_err());
        let subscription = subscription(handler.request_id(), 0);

        // Act
        let sent = within(server.publisher().publish_done(
            &subscription,
            PublishDoneCode::TrackEnded,
            0,
            String::new(),
        ))
        .await;

        // Assert: the request stream closed without being withdrawn
        assert!(sent.is_err(), "{sent:?}");
    }

    #[tokio::test]
    async fn the_answer_to_a_request_update_on_a_publish_keeps_the_subscription_open() {
        // Arrange: two updates; the publisher reads the second only after answering the first
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-update", "moqt").await;
        let track = published_track_between(client, server).await;
        let subscriber = track.server.subscriber();
        let first = sent_update(
            subscriber.update_forward(&track.accepted, false),
            &track.client,
        )
        .await;
        first.ok(Some(location(3, 1)));
        let _second = sent_update(
            subscriber.update_forward(&track.accepted, true),
            &track.client,
        )
        .await;

        // Act
        track
            .client
            .publisher()
            .publish_done(
                &track.published,
                PublishDoneCode::TrackEnded,
                0,
                String::new(),
            )
            .await
            .unwrap();
        let event = next_event(&track.server).await;

        // Assert: the subscriber read the REQUEST_OK before the PUBLISH_DONE
        assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");
    }

    #[tokio::test]
    async fn a_request_update_reusing_a_request_id_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-request-id", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = outgoing_stream(&client, subscription.request_id());
        let update = request_update(subscription.request_id(), &[]);

        // Act
        stream.sender.send(&update).await.unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();

        // Assert: §10.1 INVALID_REQUEST_ID
        assert_eq!(close.code, Some(0x4), "{close:?}");
    }

    #[tokio::test]
    async fn a_publish_done_from_the_subscriber_of_a_publish_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-done-from-subscriber", "moqt").await;
        let track = published_track_between(client, server).await;
        let stream = incoming_stream(&track.server, track.accepted.request_id());
        let done =
            messages::encode_publish_done(Revision::Draft18, PublishDoneCode::TrackEnded, 0, "")
                .unwrap();

        // Act: only the publisher of a track sends PUBLISH_DONE (§10.11)
        stream.sender.send(&done).await.unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, track.server.closed())
            .await
            .unwrap();

        // Assert: PROTOCOL_VIOLATION
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    #[tokio::test]
    async fn a_fin_on_a_subscribe_stream_reaches_the_publisher_as_unsubscribe() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-subscribe-fin", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = outgoing_stream(&client, subscription.request_id());

        // Act: ending a request stream terminates its subscription (§11.4.1)
        stream.sender.close().await.unwrap();
        let event = next_event(&server).await;

        // Assert
        let SessionEvent::Unsubscribe(unsubscribe) = event else {
            panic!("expected UNSUBSCRIBE, got {event:?}");
        };
        assert_eq!(unsubscribe.subscribe_id(), subscription.request_id());
    }

    async fn accepted_raw_publish(
        publisher: &crate::Session,
        subscriber: &crate::Session,
    ) -> (StreamSender, MessageReceiver, crate::Subscription) {
        let ((sender, mut receiver), accepted) =
            tokio::join!(raw_publish(publisher, 1, &[]), accept_publish(subscriber));
        let publish_ok = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(publish_ok, Some(messages::Message::RequestOk(_))),
            "{publish_ok:?}"
        );
        (sender, receiver, accepted)
    }

    async fn answer_request_update(
        sender: &StreamSender,
        receiver: &mut MessageReceiver,
        answer: BytesMut,
    ) {
        let update = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(update, Some(messages::Message::RequestUpdate(_))),
            "{update:?}"
        );
        sender.send(&answer).await.unwrap();
    }

    #[tokio::test]
    async fn a_request_update_from_the_publisher_of_a_publish_gets_request_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publisher-update", "moqt").await;
        let (sender, mut receiver, _accepted) = accepted_raw_publish(&client, &server).await;
        let request_id = client
            .publisher()
            .session
            .connection()
            .control
            .take_request_id()
            .await;

        // Act: the sender of a PUBLISH can update it (§10.9)
        sender.send(&request_update(request_id, &[])).await.unwrap();
        let answer = within(receiver.receive()).await;

        // Assert
        assert!(
            matches!(answer, Ok(Some(messages::Message::RequestOk(_)))),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn a_rejected_request_update_on_a_publish_fails_and_its_publish_done_follows() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-update-rejected", "moqt").await;
        let (sender, mut receiver, accepted) = accepted_raw_publish(&client, &server).await;
        let subscriber = server.subscriber();
        let rejection = messages::encode_request_error(
            Revision::Draft18,
            RequestErrorCode::InternalError,
            "no",
        )
        .unwrap();
        let done =
            messages::encode_publish_done(Revision::Draft18, PublishDoneCode::UpdateFailed, 0, "")
                .unwrap();

        // Act: a publisher that fails an update ends the subscription (§10.9.1)
        let (rejected, ()) = tokio::join!(
            subscriber.update_forward(&accepted, false),
            answer_request_update(&sender, &mut receiver, rejection)
        );
        sender.send(&done).await.unwrap();
        let event = next_event(&server).await;

        // Assert
        assert!(rejected.is_err());
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.status_code(), PublishDoneCode::UpdateFailed);
    }

    #[tokio::test]
    async fn a_redirect_with_a_connect_uri_answering_a_request_update_to_the_server_closes_the_session()
     {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-redirect-uri", "moqt").await;
        let (sender, mut receiver, accepted) = accepted_raw_publish(&client, &server).await;
        let subscriber = server.subscriber();
        let redirect = Redirect {
            connect_uri: "moqt://elsewhere".to_string(),
            ..Redirect::default()
        };
        let answer = messages::encode_redirect(Revision::Draft18, &redirect, "").unwrap();

        // Act
        tokio::select! {
            _ = subscriber.update_forward(&accepted, false) => {}
            () = answer_request_update(&sender, &mut receiver, answer) => {}
        }
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();

        // Assert: §10.6.1 PROTOCOL_VIOLATION
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    #[tokio::test]
    async fn a_request_update_from_the_publisher_of_a_subscribe_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-update-from-publisher", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;
        let stream = incoming_stream(&server, subscription.request_id());
        let request_id = server
            .publisher()
            .session
            .connection()
            .control
            .take_request_id()
            .await;

        // Act: only the subscriber updates a SUBSCRIBE (§10.9)
        stream
            .sender
            .send(&request_update(request_id, &[]))
            .await
            .unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, server.closed())
            .await
            .unwrap();

        // Assert: PROTOCOL_VIOLATION
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    fn rejection_code<T>(result: Result<T, RequestFailure>) -> RequestErrorCode {
        match result {
            Err(RequestFailure::Rejected { code, .. }) => code,
            Err(failure) => panic!("expected a rejection, got {failure:?}"),
            Ok(_) => panic!("expected a rejection, got an answer"),
        }
    }

    #[tokio::test]
    async fn a_track_status_is_answered_with_its_track_status_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-track-status-ok", "moqt").await;
        let largest = location(4, 2);
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .track_status(TrackNamespace::from(["ns"]), "track".into(), vec![])
                .await
        });
        let SessionEvent::TrackStatus(handler) = next_event(&server).await else {
            panic!("expected TRACK_STATUS");
        };

        // Act
        handler
            .ok(
                0,
                ContentExists::True { location: largest },
                TrackProperties::default(),
            )
            .await
            .unwrap();
        let status = within(request).await.unwrap().unwrap();

        // Assert: the Largest Object the SUBSCRIBE_OK would carry (§10.14)
        assert_eq!(
            status.content_exists,
            ContentExists::True { location: largest }
        );
    }

    #[tokio::test]
    async fn a_rejected_track_status_fails_with_its_code() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-track-status-rejected", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .track_status(TrackNamespace::from(["ns"]), "track".into(), vec![])
                .await
        });
        let SessionEvent::TrackStatus(handler) = next_event(&server).await else {
            panic!("expected TRACK_STATUS");
        };

        // Act
        handler
            .error(RequestErrorCode::TrackDoesNotExist, "no such track".into())
            .await
            .unwrap();
        let result = within(request).await.unwrap();

        // Assert
        assert_eq!(rejection_code(result), RequestErrorCode::TrackDoesNotExist);
    }

    #[tokio::test]
    async fn a_rejected_fetch_fails_with_its_code() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-fetch-rejected", "moqt").await;
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    location(1, 0),
                    FetchOption::default(),
                )
                .await
        });
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };

        // Act
        handler
            .error(RequestErrorCode::TrackDoesNotExist, "no such track".into())
            .await
            .unwrap();
        let result = within(request).await.unwrap();

        // Assert
        assert_eq!(rejection_code(result), RequestErrorCode::TrackDoesNotExist);
    }

    #[tokio::test]
    async fn a_rejected_publish_fails_with_its_code() {
        for version in [Version::Draft18, Version::Draft23] {
            for code in [
                RequestErrorCode::Unauthorized,
                RequestErrorCode::NotSupported,
            ] {
                // Arrange
                let (client, server) =
                    connected_sessions_over("publish-rejected", version, "moqt").await;
                let publisher = client.publisher();
                let request = tokio::spawn(async move {
                    publisher
                        .publish(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            PublishOption::default(),
                        )
                        .await
                });
                let SessionEvent::Publish(handler) = next_event(&server).await else {
                    panic!("expected PUBLISH");
                };

                // Act
                handler.error(code, "not allowed".into()).await.unwrap();
                let result = within(request).await.unwrap();

                // Assert
                assert_eq!(rejection_code(result), code, "{version:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_rejected_publish_namespace_fails_with_its_code() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-rejected", "moqt").await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["live", "room"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

        // Act
        handler
            .error(RequestErrorCode::Unauthorized, "not allowed".into())
            .await
            .unwrap();
        let result = within(request).await.unwrap();

        // Assert
        assert_eq!(rejection_code(result), RequestErrorCode::Unauthorized);
    }

    #[tokio::test]
    async fn the_subscriber_ending_a_publish_stream_reaches_the_publisher_as_unsubscribe() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-stream-ended", "moqt").await;
        let track = published_track_between(client, server).await;
        let stream = incoming_stream(&track.server, track.accepted.request_id());

        // Act: ending a request stream terminates its subscription (§11.4.1)
        stream.sender.close().await.unwrap();
        let event = next_event(&track.client).await;

        // Assert
        let SessionEvent::Unsubscribe(unsubscribe) = event else {
            panic!("expected UNSUBSCRIBE, got {event:?}");
        };
        assert_eq!(unsubscribe.subscribe_id(), track.published.request_id());
    }

    #[tokio::test]
    async fn a_publish_unsubscribed_right_after_its_publish_ok_is_accepted_then_unsubscribed() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-ok-then-unsubscribe", "moqt").await;
        let publisher = client.publisher();

        // Act
        let (published, ()) = within(async {
            tokio::join!(
                publisher.publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default()
                ),
                async {
                    let accepted = accept_publish(&server).await;
                    server.subscriber().unsubscribe(&accepted).await.unwrap();
                }
            )
        })
        .await;
        let published = published.unwrap().request_id();
        let event = next_event(&client).await;

        // Assert
        let SessionEvent::Unsubscribe(unsubscribe) = event else {
            panic!("expected UNSUBSCRIBE, got {event:?}");
        };
        assert_eq!(unsubscribe.subscribe_id(), published);
    }

    #[tokio::test]
    async fn cancelling_an_unanswered_publish_namespace_rejects_it_without_closing_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-cancel-unanswered-namespace", "moqt").await;
        let pending = client
            .publisher()
            .begin_publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let SessionEvent::PublishNamespace(_handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

        // Act
        server
            .publisher()
            .publish_namespace_cancel(
                TrackNamespace::from(["live", "room"]),
                RequestErrorCode::Uninterested,
                "gone".into(),
            )
            .await
            .unwrap();
        let answer = within(pending.accepted()).await;

        // Assert: a FIN before any response would be a protocol violation (§5.1)
        assert!(
            matches!(answer, Err(RequestFailure::Rejected { .. })),
            "{answer:?}"
        );
    }

    #[test]
    fn the_peer_ending_a_publish_stream_unanswered_as_it_is_withdrawn_keeps_the_session_open() {
        for_each_select_seed(|seed| async move {
            // Arrange: the server ends its half of an unanswered PUBLISH, which the client reads only as it withdraws the PUBLISH, as a FIN answering the withdrawal
            let (client, server, armed) =
                in_memory_draft18_sessions_answering_at_withdrawal().await;
            let publisher = client.publisher();
            let publishing = tokio::spawn(async move {
                publisher
                    .publish(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        PublishOption::default(),
                    )
                    .await
            });
            let SessionEvent::Publish(handler) = next_event(&server).await else {
                panic!("expected PUBLISH");
            };
            armed.store(false, Ordering::SeqCst);
            let stream = incoming_stream(&server, handler.request_id);
            stream.sender.close().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;

            // Act
            publishing.abort();
            let publisher = client.publisher();
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(TrackNamespace::from(["live"])),
                    accept_namespace(&server)
                )
            })
            .await;

            // Assert
            assert!(announced.is_ok(), "seed {seed}: {announced:?}");
        });
    }

    #[tokio::test]
    async fn the_peer_ending_a_publish_namespace_stream_cancels_the_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-stream-ended", "moqt").await;
        let pending = client
            .publisher()
            .begin_publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        handler.ok().await.unwrap();
        within(pending.accepted()).await.unwrap();
        let stream = incoming_stream(&server, handler.request_id());

        // Act: the subscriber revokes its acceptance by ending the stream (§6.2, §11.4.1)
        stream.sender.close().await.unwrap();
        let event = next_event(&client).await;

        // Assert
        let SessionEvent::PublishNamespaceCancel(cancel) = event else {
            panic!("expected PUBLISH_NAMESPACE_CANCEL, got {event:?}");
        };
        assert_eq!(
            cancel.track_namespace(),
            &TrackNamespace::from(["live", "room"])
        );
    }

    #[tokio::test]
    async fn a_request_update_on_a_track_status_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-track-status-update", "moqt").await;
        let connection = client.publisher().session.connection();
        let (send_stream, _receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let track_status = messages::encode_track_status(
            Revision::Draft18,
            &Subscribe {
                request_id: connection.control.take_request_id().await,
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("track"),
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                forward: true,
                filter_type: FilterType::LargestObject,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
                range_filters: Default::default(),
            },
        )
        .unwrap();
        sender.send(&track_status).await.unwrap();
        let SessionEvent::TrackStatus(_handler) = next_event(&server).await else {
            panic!("expected TRACK_STATUS");
        };

        // Act
        let update = request_update(connection.control.take_request_id().await, &[]);
        sender.send(&update).await.unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();

        // Assert: §10.14, the subscriber cannot send REQUEST_UPDATE
        assert_eq!(close.code, Some(0x3), "{close:?}");
    }

    #[tokio::test]
    async fn a_lost_session_does_not_cancel_its_requests() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-lost", "moqt").await;
        let subscription = subscribed(&client, &server, SubscribeOption::default()).await;

        // Act
        drop((subscription, client));
        let event = tokio::time::timeout(DISCONNECT_TIMEOUT, server.receive_event()).await;

        // Assert: the session's end is reported, not as an UNSUBSCRIBE
        assert!(
            matches!(event, Ok(Ok(SessionEvent::Disconnected()))),
            "{event:?}"
        );
    }

    async fn raw_namespace_subscription_requested(
        client: &crate::Session,
        server: &crate::Session,
        tracks: bool,
    ) -> (StreamSender, MessageReceiver, SubscribeNamespaceHandler) {
        let connection = client.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let receiver = MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft18));
        let request_id = connection.control.take_request_id().await;
        let prefix = TrackNamespace::from(["live"]);
        let request = if tracks {
            messages::encode_subscribe_tracks(
                Revision::Draft18,
                &SubscribeNamespace {
                    request_id,
                    track_namespace_prefix: prefix,
                    authorization_token: vec![],
                    trace_context: None,
                },
                &SubscribeTracksOption::default(),
            )
        } else {
            messages::encode_subscribe_namespace(
                Revision::Draft18,
                &SubscribeNamespace {
                    request_id,
                    track_namespace_prefix: prefix,
                    authorization_token: vec![],
                    trace_context: None,
                },
            )
        };
        sender.send(&request.unwrap()).await.unwrap();
        let SessionEvent::SubscribeNameSpace(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        (sender, receiver, handler)
    }

    async fn raw_namespace_subscription(
        client: &crate::Session,
        server: &crate::Session,
        tracks: bool,
    ) -> (StreamSender, MessageReceiver) {
        let (sender, mut receiver, handler) =
            raw_namespace_subscription_requested(client, server, tracks).await;
        handler.ok().await.unwrap();
        let response = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(response, Some(messages::Message::RequestOk(_))),
            "{response:?}"
        );
        (sender, receiver)
    }

    async fn held_at_namespace_step(
        steps: &TaskSteps<NamespaceAdvertiseStep>,
        wanted: NamespaceAdvertiseStep,
    ) -> tokio::task::Id {
        within(async {
            loop {
                if let Some((Some(task), _)) =
                    steps.held().into_iter().find(|(_, step)| *step == wanted)
                {
                    break task;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
    }

    #[tokio::test]
    async fn a_namespace_subscription_ended_during_the_accept_write_is_not_left_advertised() {
        // Arrange: the server subscribes under "live" and the client holds "live/room" for its accept
        let (client, server) = in_memory_draft18_sessions().await;
        let (request_sender, _receiver, handler) =
            raw_namespace_subscription_requested(&server, &client, false).await;
        let namespace = TrackNamespace::from(["live", "room"]);
        let publisher = client.publisher();
        publisher
            .publish_namespace(namespace.clone())
            .await
            .unwrap();
        let connection = client.publisher().session.connection();
        let steps = &ControlChannel::of(&connection).namespace_advertise_steps;
        steps.hold();

        // Act: the server ends the request after the NAMESPACE write but before the client records it
        let accepting = tokio::spawn(async move { handler.ok().await });
        let held = held_at_namespace_step(steps, NamespaceAdvertiseStep::AcceptInsert).await;
        request_sender.close().await.unwrap();
        let unsubscribed = next_event(&client).await;
        steps.release(held);
        accepting.await.unwrap().unwrap();
        assert!(
            matches!(unsubscribed, SessionEvent::UnsubscribeNamespace(_)),
            "{unsubscribed:?}"
        );
        let (published, ()) = within(async {
            tokio::join!(publisher.publish_namespace(namespace.clone()), async {
                let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                    panic!("expected PUBLISH_NAMESPACE");
                };
                handler.ok().await.unwrap();
            })
        })
        .await;
        assert!(published.is_ok(), "{published:?}");
        publisher
            .publish_namespace_done(namespace.clone())
            .await
            .unwrap();

        // Assert: the later PUBLISH_NAMESPACE_DONE reaches the peer
        let withdrawn = within(next_event(&server)).await;
        let SessionEvent::PublishNamespaceDone(withdrawn) = withdrawn else {
            panic!("expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
        };
        assert_eq!(withdrawn.track_namespace, namespace);
    }

    #[tokio::test]
    async fn a_namespace_published_as_the_subscription_ends_is_not_left_advertised() {
        // Arrange: the server holds an accepted namespace subscription on the client
        let (client, server) = in_memory_draft18_sessions().await;
        let (request_sender, _receiver, handler) =
            raw_namespace_subscription_requested(&server, &client, false).await;
        handler.ok().await.unwrap();
        let namespace = TrackNamespace::from(["live", "hall"]);
        let publisher = client.publisher();
        let connection = client.publisher().session.connection();
        let steps = &ControlChannel::of(&connection).namespace_advertise_steps;
        steps.hold();

        // Act: the server ends the request after the NAMESPACE write but before the client records it
        let namespace_to_publish = namespace.clone();
        let announcing = client.publisher();
        let publishing =
            tokio::spawn(async move { announcing.publish_namespace(namespace_to_publish).await });
        let held = held_at_namespace_step(steps, NamespaceAdvertiseStep::AdvertiseInsert).await;
        request_sender.close().await.unwrap();
        let unsubscribed = next_event(&client).await;
        steps.release(held);
        let published = within(publishing).await.unwrap();
        assert!(published.is_ok(), "{published:?}");
        assert!(
            matches!(unsubscribed, SessionEvent::UnsubscribeNamespace(_)),
            "{unsubscribed:?}"
        );
        let (published, ()) = within(async {
            tokio::join!(publisher.publish_namespace(namespace.clone()), async {
                let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                    panic!("expected PUBLISH_NAMESPACE");
                };
                handler.ok().await.unwrap();
            })
        })
        .await;
        assert!(published.is_ok(), "{published:?}");
        publisher
            .publish_namespace_done(namespace.clone())
            .await
            .unwrap();

        // Assert: the later PUBLISH_NAMESPACE_DONE reaches the peer
        let withdrawn = within(next_event(&server)).await;
        let SessionEvent::PublishNamespaceDone(withdrawn) = withdrawn else {
            panic!("expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
        };
        assert_eq!(withdrawn.track_namespace, namespace);
    }

    #[tokio::test]
    async fn a_namespace_published_before_the_subscribe_namespace_answer_follows_the_request_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-before-ok", "moqt").await;
        let (_sender, mut receiver, handler) =
            raw_namespace_subscription_requested(&client, &server, false).await;

        // Act
        let published = server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "room"]))
            .await;
        handler.ok().await.unwrap();
        let first = within(receiver.receive()).await.unwrap();
        let second = within(receiver.receive()).await.unwrap();

        // Assert: §10.18
        assert!(published.is_ok(), "{published:?}");
        assert!(
            matches!(first, Some(messages::Message::RequestOk(_))),
            "{first:?}"
        );
        assert_eq!(
            second,
            Some(messages::Message::Namespace(TrackNamespace::from(["room"])))
        );
    }

    #[tokio::test]
    async fn a_namespace_withdrawn_before_the_subscribe_namespace_answer_is_not_announced() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-done-before-ok", "moqt").await;
        let (_sender, mut receiver, handler) =
            raw_namespace_subscription_requested(&client, &server, false).await;
        let publisher = server.publisher();
        publisher
            .publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();

        // Act
        publisher
            .publish_namespace_done(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        handler.ok().await.unwrap();
        publisher
            .publish_namespace(TrackNamespace::from(["live", "hall"]))
            .await
            .unwrap();
        let first = within(receiver.receive()).await.unwrap();
        let second = within(receiver.receive()).await.unwrap();

        // Assert: "live/room" was withdrawn, so only "live/hall" follows the REQUEST_OK
        assert!(
            matches!(first, Some(messages::Message::RequestOk(_))),
            "{first:?}"
        );
        assert_eq!(
            second,
            Some(messages::Message::Namespace(TrackNamespace::from(["hall"])))
        );
    }

    #[tokio::test]
    async fn a_refused_subscribe_namespace_is_answered_without_the_namespaces_published_before() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-before-error", "moqt").await;
        let (_sender, mut receiver, handler) =
            raw_namespace_subscription_requested(&client, &server, false).await;
        let publisher = server.publisher();
        publisher
            .publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();

        // Act
        handler
            .error(RequestErrorCode::Unauthorized, "refused".to_string())
            .await
            .unwrap();
        let first = within(receiver.receive()).await.unwrap();
        let second = within(receiver.receive()).await.unwrap();

        // Assert: §10.18, REQUEST_ERROR and then FIN
        assert!(
            matches!(first, Some(messages::Message::RequestError(_))),
            "{first:?}"
        );
        assert_eq!(second, None);
    }

    async fn requested_namespace_update(
        client: &crate::Session,
        server: &crate::Session,
        stream: &StreamSender,
        prefix: &[&str],
    ) -> crate::namespace::SubscribeNamespaceUpdateHandler {
        let request_id = client
            .publisher()
            .session
            .connection()
            .control
            .take_request_id()
            .await;
        let prefix = TrackNamespace::from(prefix);
        stream
            .send(&request_update(
                request_id,
                &[parameters::Parameter::TrackNamespacePrefix(prefix)],
            ))
            .await
            .unwrap();
        let event = next_event(server).await;
        let SessionEvent::SubscribeNamespaceUpdate(handler) = event else {
            panic!("expected SubscribeNamespaceUpdate, got {event:?}");
        };
        handler
    }

    #[tokio::test]
    async fn an_accepted_namespace_prefix_update_announces_namespaces_under_the_new_prefix() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, false).await;
        let handler =
            requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;

        // Act
        handler.ok().await;
        let answer = within(receiver.receive()).await.unwrap();
        server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "room", "alice"]))
            .await
            .unwrap();
        let announced = within(receiver.receive()).await.unwrap();

        // Assert: §10.9.2 suffixes follow the updated prefix after the REQUEST_OK
        assert_eq!(
            handler.track_namespace_prefix(),
            &TrackNamespace::from(["live"])
        );
        assert_eq!(
            handler.new_track_namespace_prefix(),
            &TrackNamespace::from(["live", "room"])
        );
        assert_eq!(handler.interest(), NamespaceInterest::Namespaces);
        assert!(
            matches!(answer, Some(messages::Message::RequestOk(_))),
            "{answer:?}"
        );
        assert_eq!(
            announced,
            Some(messages::Message::Namespace(TrackNamespace::from([
                "alice"
            ])))
        );
    }

    #[tokio::test]
    async fn a_publish_under_an_unanswered_subscribe_tracks_waits_for_a_stream_instead_of_blocking()
    {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-blocked-before-ok", "moqt").await;
        let (_sender, mut receiver, handler) =
            raw_namespace_subscription_requested(&client, &server, true).await;
        let _streams = use_up_bidi_streams(&server).await;

        // Act
        let published = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            server.publisher().publish(
                TrackNamespace::from(["live", "room"]),
                "video".into(),
                PublishOption::default(),
            ),
        )
        .await;
        handler.ok().await.unwrap();
        let first = within(receiver.receive()).await.unwrap();

        // Assert: §6.1, the first message of the response is REQUEST_OK
        assert!(published.is_err(), "{published:?}");
        assert!(
            matches!(first, Some(messages::Message::RequestOk(_))),
            "{first:?}"
        );
    }

    #[tokio::test]
    async fn requests_waiting_for_a_stream_warn_once_each() {
        // Arrange
        let (telemetry, _guard) = capture_warnings();
        let (_client, server) =
            spawn_connected_draft18_sessions("draft18-stream-limit", "moqt").await;
        let _streams = use_up_bidi_streams(&server).await;
        let publisher = server.publisher();
        let mut subscriber = server.subscriber();
        tokio::time::pause();

        // Act
        let published = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            publisher.publish(
                TrackNamespace::from(["live"]),
                "video".into(),
                PublishOption::default(),
            ),
        )
        .await;
        let subscribed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            subscriber.subscribe(
                TrackNamespace::from(["live"]),
                "audio".into(),
                SubscribeOption::default(),
            ),
        )
        .await;

        // Assert
        assert!(published.is_err(), "{published:?}");
        assert!(subscribed.is_err(), "{subscribed:?}");
        let warnings = telemetry
            .events("request waits for a stream: the peer's bidirectional stream limit is reached");
        assert_eq!(warnings.len(), 2);
        for warning in &warnings {
            assert!(warning.field("request_id").is_some());
            assert!(warning.field("remote_address").is_some());
        }
    }

    #[tokio::test]
    async fn a_publish_blocked_after_a_prefix_update_names_the_track_under_the_new_prefix() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-blocked-update", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, true).await;
        let handler =
            requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;
        handler.ok().await;
        within(receiver.receive()).await.unwrap();
        let _streams = use_up_bidi_streams(&server).await;

        // Act
        let published = server
            .publisher()
            .publish(
                TrackNamespace::from(["live", "room", "alice"]),
                "video".into(),
                PublishOption::default(),
            )
            .await;
        let blocked = within(receiver.receive()).await.unwrap();

        // Assert: §10.9.2 / §10.20, the suffix follows the prefix the subscriber last heard of
        assert!(
            matches!(published, Err(RequestFailure::PublishBlocked)),
            "{published:?}"
        );
        assert_eq!(
            blocked,
            Some(messages::Message::PublishBlocked(
                messages::PublishBlockedMessage {
                    track_namespace_suffix: TrackNamespace::from(["alice"]),
                    track_name: TrackName::from("video"),
                }
            ))
        );
    }

    #[tokio::test]
    async fn a_track_blocked_on_a_subscribe_tracks_gets_no_publish_after_its_prefix_moves() {
        // Arrange: PUBLISH_BLOCKED for live/room/alice, then the SUBSCRIBE_TRACKS
        // moves to the empty prefix and the peer's streams are free again
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-blocked-kept", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, true).await;
        let streams = use_up_bidi_streams(&server).await;
        let publisher = server.publisher();
        let publish = || {
            publisher.publish(
                TrackNamespace::from(["live", "room", "alice"]),
                "video".into(),
                PublishOption::default(),
            )
        };
        let first = publish().await;
        let blocked = within(receiver.receive()).await.unwrap();
        let handler = requested_namespace_update(&client, &server, &sender, &[]).await;
        handler.ok().await;
        within(receiver.receive()).await.unwrap();
        drop(streams);

        // Act
        let second = within(publish()).await;
        let after =
            tokio::time::timeout(std::time::Duration::from_millis(200), receiver.receive()).await;

        // Assert: §6.1 MUST NOT, no PUBLISH and no second PUBLISH_BLOCKED for the track
        assert!(
            matches!(first, Err(RequestFailure::PublishBlocked)),
            "{first:?}"
        );
        assert!(
            matches!(blocked, Some(messages::Message::PublishBlocked(_))),
            "{blocked:?}"
        );
        assert!(
            matches!(second, Err(RequestFailure::PublishBlocked)),
            "{second:?}"
        );
        assert!(after.is_err(), "{after:?}");
    }

    #[tokio::test]
    async fn a_refused_prefix_update_of_a_subscribe_tracks_closes_its_stream() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update-refused", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, true).await;
        let handler = requested_namespace_update(&client, &server, &sender, &["other"]).await;

        // Act
        handler
            .error(RequestErrorCode::NamespacePrefixOverlap, String::new())
            .await;
        let answer = within(receiver.receive()).await.unwrap();
        let end = within(receiver.receive()).await.unwrap();
        let event = next_event(&server).await;

        // Assert: §10.2.14 PREFIX_OVERLAP, and §10.9.1 closes the stream
        assert_eq!(handler.interest(), NamespaceInterest::Tracks);
        let Some(messages::Message::RequestError(error)) = answer else {
            panic!("expected REQUEST_ERROR, got {answer:?}");
        };
        assert_eq!(error.code, RequestErrorCode::NamespacePrefixOverlap);
        assert!(end.is_none(), "{end:?}");
        let SessionEvent::UnsubscribeNamespace(unsubscribed) = event else {
            panic!("expected UnsubscribeNamespace, got {event:?}");
        };
        assert_eq!(
            unsubscribed.track_namespace_prefix,
            TrackNamespace::from(["live"])
        );
        assert_eq!(unsubscribed.interest, NamespaceInterest::Tracks);
        assert!(unsubscribed.request_id.is_some());
    }

    #[tokio::test]
    async fn a_namespace_prefix_update_handler_names_its_subscription_request() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update-request-id", "moqt").await;
        let (sender, mut receiver, subscription) =
            raw_namespace_subscription_requested(&client, &server, false).await;
        let subscription_request_id = subscription.request_id();
        subscription.ok().await.unwrap();
        let ok = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(ok, Some(messages::Message::RequestOk(_))),
            "{ok:?}"
        );

        // Act
        let update = requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;

        // Assert
        assert_eq!(update.request_id(), subscription_request_id);
        update.ok().await;
        let answer = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(answer, Some(messages::Message::RequestOk(_))),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn a_namespace_announced_while_two_subscriptions_wait_goes_to_the_accepted_one() {
        for first_is_accepted in [true, false] {
            // Arrange: two unanswered subscriptions of the same prefix
            let (client, server) = in_memory_draft18_sessions().await;
            let first = raw_namespace_subscription_requested(&client, &server, false).await;
            let second = raw_namespace_subscription_requested(&client, &server, false).await;
            let (accepted, refused) = if first_is_accepted {
                (first, second)
            } else {
                (second, first)
            };
            let (_accepted_sender, mut receiver, accepted) = accepted;

            // Act: the namespace is announced before the application accepts one
            // and refuses the other as overlapping (draft-18 §10.18)
            let _pending = server
                .publisher()
                .begin_publish_subscribed_namespace(TrackNamespace::from(["live", "room"]))
                .await
                .unwrap();
            accepted.ok().await.unwrap();
            refused
                .2
                .error(
                    RequestErrorCode::NamespacePrefixOverlap,
                    "overlap".to_string(),
                )
                .await
                .unwrap();

            // Assert
            let answer = within(receiver.receive()).await.unwrap();
            assert!(
                matches!(answer, Some(messages::Message::RequestOk(_))),
                "{answer:?}"
            );
            assert_eq!(
                within(receiver.receive()).await.unwrap(),
                Some(messages::Message::Namespace(TrackNamespace::from(["room"])))
            );
        }
    }

    #[tokio::test]
    async fn a_namespace_withdrawn_while_two_subscriptions_wait_is_announced_on_neither() {
        // Arrange
        let (client, server) = in_memory_draft18_sessions().await;
        let (_first_sender, mut receiver, first) =
            raw_namespace_subscription_requested(&client, &server, false).await;
        let _second = raw_namespace_subscription_requested(&client, &server, false).await;
        let publisher = server.publisher();
        for namespace in ["gone", "room"] {
            let _pending = publisher
                .begin_publish_subscribed_namespace(TrackNamespace::from(["live", namespace]))
                .await
                .unwrap();
        }

        // Act
        publisher
            .publish_namespace_done(TrackNamespace::from(["live", "gone"]))
            .await
            .unwrap();
        first.ok().await.unwrap();

        // Assert
        let answer = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(answer, Some(messages::Message::RequestOk(_))),
            "{answer:?}"
        );
        assert_eq!(
            within(receiver.receive()).await.unwrap(),
            Some(messages::Message::Namespace(TrackNamespace::from(["room"])))
        );
    }

    #[tokio::test]
    async fn a_namespace_announcement_on_a_shared_prefix_goes_to_the_accepted_subscription() {
        // Arrange: one accepted subscription and a second unanswered one on the same prefix
        let (client, server) = in_memory_draft18_sessions().await;
        let subscriber = client.subscriber();
        let subscribing = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(accepted) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        accepted.ok().await.unwrap();
        subscribing.await.unwrap().unwrap();
        let (_sender, _receiver, pending) =
            raw_namespace_subscription_requested(&client, &server, false).await;

        // Act: the accepted subscription hears the announcement while the second is unanswered
        let _pending = server
            .publisher()
            .begin_publish_subscribed_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let announced = next_event(&client).await;

        // Assert
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
        drop(pending);
    }

    #[tokio::test]
    async fn a_dropped_namespace_prefix_update_handler_is_answered_not_supported() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update-dropped", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, false).await;
        let handler =
            requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;

        // Act
        drop(handler);
        let answer = within(receiver.receive()).await.unwrap();
        let end = within(receiver.receive()).await.unwrap();

        // Assert: §10.6 NOT_SUPPORTED, and §10.9.1 closes the stream
        let Some(messages::Message::RequestError(error)) = answer else {
            panic!("expected REQUEST_ERROR, got {answer:?}");
        };
        assert_eq!(error.code, RequestErrorCode::NotSupported);
        assert!(end.is_none(), "{end:?}");
    }

    #[tokio::test]
    async fn a_refused_draft23_namespace_prefix_update_is_answered_before_the_stream_ends() {
        // Arrange
        let (client, server) = draft23_sessions("draft23-namespace-update-refused").await;
        let (sender, mut receiver) = raw_draft23_request(&client, |request_id| {
            let request =
                SubscribeNamespace::new(request_id, TrackNamespace::from(["live"]), vec![]);
            messages::encode_subscribe_namespace(Revision::Draft23, &request)
        })
        .await;
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        within(receiver.receive()).await.unwrap();
        let connection = client.publisher().session.connection();
        let mut payload = BytesMut::new();
        codec::put_vi64(&mut payload, connection.control.take_request_id().await);
        parameters::put_parameters(
            Revision::Draft23,
            &mut payload,
            &[parameters::Parameter::TrackNamespacePrefix(
                TrackNamespace::from(["live", "room"]),
            )],
        )
        .unwrap();
        let update =
            messages::frame(Revision::Draft23, messages::REQUEST_UPDATE, &payload).unwrap();

        // Act
        sender.send(&update).await.unwrap();
        let SessionEvent::SubscribeNamespaceUpdate(handler) = next_event(&server).await else {
            panic!("expected SubscribeNamespaceUpdate");
        };
        handler
            .error(RequestErrorCode::Unauthorized, "refused".to_string())
            .await;
        let answer = within(receiver.receive()).await.unwrap();
        let end = within(receiver.receive()).await.unwrap();

        // Assert: §9.5, REQUEST_ERROR and then FIN
        let Some(messages::Message::RequestError(error)) = answer else {
            panic!("expected REQUEST_ERROR, got {answer:?}");
        };
        assert_eq!(error.code, RequestErrorCode::Unauthorized);
        assert!(end.is_none(), "{end:?}");
    }

    #[tokio::test]
    async fn a_namespace_subscription_update_without_a_prefix_is_accepted() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update-no-prefix", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, true).await;
        let request_id = client
            .publisher()
            .session
            .connection()
            .control
            .take_request_id()
            .await;

        // Act
        sender.send(&request_update(request_id, &[])).await.unwrap();
        let answer = within(receiver.receive()).await.unwrap();

        // Assert: §10.9, a parameter the update leaves out keeps its value
        assert!(
            matches!(answer, Some(messages::Message::RequestOk(_))),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn no_namespace_done_follows_for_a_namespace_the_new_prefix_leaves_out() {
        // Arrange: "live/bob" was announced under "live"
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update-done", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, false).await;
        server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "bob"]))
            .await
            .unwrap();
        within(receiver.receive()).await.unwrap();
        let handler =
            requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;
        handler.ok().await;
        within(receiver.receive()).await.unwrap();

        // Act
        server
            .publisher()
            .publish_namespace_done(TrackNamespace::from(["live", "bob"]))
            .await
            .unwrap();
        server
            .publisher()
            .publish_namespace(TrackNamespace::from(["live", "room", "alice"]))
            .await
            .unwrap();
        let next = within(receiver.receive()).await.unwrap();

        // Assert: §10.9.2, a suffix of the new prefix cannot name "live/bob"
        assert_eq!(
            next,
            Some(messages::Message::Namespace(TrackNamespace::from([
                "alice"
            ])))
        );
    }

    #[tokio::test]
    async fn a_second_namespace_prefix_update_is_read_while_the_first_is_unanswered() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update-read-on", "moqt").await;
        let (sender, _receiver) = raw_namespace_subscription(&client, &server, false).await;
        let _first = requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;

        // Act
        let second = requested_namespace_update(&client, &server, &sender, &["live", "hall"]).await;

        // Assert: the second moves on from the prefix the first asks for
        assert_eq!(
            second.track_namespace_prefix(),
            &TrackNamespace::from(["live", "room"])
        );
        assert_eq!(
            second.new_track_namespace_prefix(),
            &TrackNamespace::from(["live", "hall"])
        );
    }

    #[tokio::test]
    async fn namespace_prefix_update_answers_go_out_in_the_order_the_updates_arrived() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update-order", "moqt").await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, false).await;
        let first = requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;
        let second = requested_namespace_update(&client, &server, &sender, &["live", "hall"]).await;

        // Act: the second is answered first
        let mut refused =
            Box::pin(second.error(RequestErrorCode::NamespacePrefixOverlap, String::new()));
        assert!(futures::poll!(&mut refused).is_pending());
        first.ok().await;
        refused.await;
        let first_answer = within(receiver.receive()).await.unwrap();
        let second_answer = within(receiver.receive()).await.unwrap();

        // Assert: §10.9, one answer per update in the order they arrived
        assert!(
            matches!(first_answer, Some(messages::Message::RequestOk(_))),
            "{first_answer:?}"
        );
        let Some(messages::Message::RequestError(error)) = second_answer else {
            panic!("expected REQUEST_ERROR, got {second_answer:?}");
        };
        assert_eq!(error.code, RequestErrorCode::NamespacePrefixOverlap);
    }

    #[tokio::test]
    async fn an_unanswered_namespace_prefix_update_gets_request_error_timeout() {
        // Arrange
        let (client, server) = in_memory_draft18_sessions().await;
        let (sender, mut receiver) = raw_namespace_subscription(&client, &server, true).await;
        let handler =
            requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;
        tokio::time::pause();

        // Act
        let answer = receiver.receive().await.unwrap();
        let end = receiver.receive().await.unwrap();
        tokio::time::resume();
        let event = next_event(&server).await;
        let late = handler.ok().await;

        // Assert: §10.6 TIMEOUT; §10.9.1 the failed update closes the stream
        let Some(messages::Message::RequestError(error)) = answer else {
            panic!("expected REQUEST_ERROR, got {answer:?}");
        };
        assert_eq!(error.code, RequestErrorCode::Timeout);
        assert!(end.is_none(), "{end:?}");
        let SessionEvent::UnsubscribeNamespace(unsubscribed) = event else {
            panic!("expected UnsubscribeNamespace, got {event:?}");
        };
        assert_eq!(
            unsubscribed.track_namespace_prefix,
            TrackNamespace::from(["live"])
        );
        assert_eq!(late, PrefixUpdateAnswer::Failed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespace_prefix_update_timeout_on_an_unanswered_subscription_does_not_answer_before_it()
     {
        // Arrange: the peer sends a prefix update before the namespace subscription is answered
        let (client, server) = in_memory_draft18_sessions().await;
        let (sender, mut receiver, subscribe) =
            raw_namespace_subscription_requested(&client, &server, false).await;
        let _update =
            requested_namespace_update(&client, &server, &sender, &["live", "room"]).await;

        // Act: the update's timeout passes while the subscription is pending, then it is refused
        tokio::time::sleep(CONTROL_MESSAGE_RESPONSE_TIMEOUT + Duration::from_millis(100)).await;
        subscribe
            .error(RequestErrorCode::Unauthorized, "refused".to_string())
            .await
            .unwrap();
        let first = within(receiver.receive()).await.unwrap();
        let end = within(receiver.receive()).await.unwrap();

        // Assert: only the subscription's answer goes out; nothing answers its update
        let Some(messages::Message::RequestError(error)) = first else {
            panic!("expected REQUEST_ERROR, got {first:?}");
        };
        assert_eq!(error.code, RequestErrorCode::Unauthorized);
        assert_eq!(error.reason, "refused");
        assert!(end.is_none(), "{end:?}");
    }

    #[tokio::test]
    async fn a_publish_namespace_is_accepted() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-namespace", "moqt").await;
        let pending = client
            .publisher()
            .begin_publish_namespace(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

        // Act
        handler.ok().await.unwrap();

        // Assert
        within(pending.accepted()).await.unwrap();
    }

    #[tokio::test]
    async fn a_request_update_of_a_publish_namespace_is_answered_with_request_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-update", "moqt").await;
        let connection = client.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let mut receiver = MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft18));
        let publish_namespace = messages::encode_publish_namespace(
            Revision::Draft18,
            &PublishNamespace {
                request_id: connection.control.take_request_id().await,
                track_namespace: TrackNamespace::from(["live"]),
                authorization_token: vec![],
                trace_context: None,
            },
        )
        .unwrap();
        sender.send(&publish_namespace).await.unwrap();
        accept_namespace(&server).await;
        let accepted = within(receiver.receive()).await.unwrap();
        assert!(
            matches!(accepted, Some(messages::Message::RequestOk(_))),
            "{accepted:?}"
        );
        let update = request_update(connection.control.take_request_id().await, &[]);

        // Act
        sender.send(&update).await.unwrap();
        let response = within(receiver.receive()).await;

        // Assert: §10.9
        assert!(
            matches!(response, Ok(Some(messages::Message::RequestOk(_)))),
            "{response:?}"
        );
    }

    #[tokio::test]
    async fn request_streams_wait_for_the_application_to_read_its_events() {
        // Arrange: nothing reads the server's events. The first requests are
        // cancelled unanswered, which gives the client back their streams, so
        // the stream limit does not hold back the next ones.
        const REQUESTS_PER_ROUND: usize = MAX_UNREAD_EVENTS * 2 / 3;
        let (client, server) =
            spawn_connected_draft18_sessions("unread-events-draft18", "moqt").await;
        let events = &server.publisher().session.event_sender;
        let request_track_status = || -> Vec<_> {
            (0..REQUESTS_PER_ROUND)
                .map(|_| {
                    let subscriber = client.subscriber();
                    tokio::spawn(async move {
                        subscriber
                            .track_status(TrackNamespace::from(["ns"]), "track".into(), vec![])
                            .await
                    })
                })
                .collect()
        };
        let cancelled = request_track_status();
        within(async {
            while events.unread() < REQUESTS_PER_ROUND {
                tokio::task::yield_now().await;
            }
        })
        .await;
        for request in cancelled {
            request.abort();
            let _ = request.await;
        }

        // Act
        let _pending = request_track_status();
        let unread = unread_events_at_the_limit(&server).await;
        let mut read = 0;
        within(async {
            while read < 2 * REQUESTS_PER_ROUND {
                if let SessionEvent::TrackStatus(_) = next_event(&server).await {
                    read += 1;
                }
            }
        })
        .await;

        // Assert: the rest arrives once the application reads
        assert_eq!((unread, read), (MAX_UNREAD_EVENTS, 2 * REQUESTS_PER_ROUND));
    }

    #[tokio::test]
    async fn messages_on_one_request_stream_wait_for_the_application_to_read_its_events() {
        // Arrange: nothing reads the client's events
        const NAMESPACES: usize = 2 * MAX_UNREAD_EVENTS;
        let (client, server) =
            spawn_connected_draft18_sessions("unread-events-one-stream", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["live"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let publisher = server.publisher();

        // Act: every NAMESPACE arrives on the SUBSCRIBE_NAMESPACE stream
        for index in 0..NAMESPACES {
            publisher
                .publish_namespace(TrackNamespace::from([
                    "live".to_string(),
                    index.to_string(),
                ]))
                .await
                .unwrap();
        }
        let unread = unread_events_at_the_limit(&client).await;
        let mut read = 0;
        within(async {
            while read < NAMESPACES {
                if let SessionEvent::PublishNamespace(_) = next_event(&client).await {
                    read += 1;
                }
            }
        })
        .await;

        // Assert: the rest arrives once the application reads
        assert_eq!((unread, read), (MAX_UNREAD_EVENTS, NAMESPACES));
    }
}
