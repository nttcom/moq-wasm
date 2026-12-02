//! draft-18 (docs/spec/draft-ietf-moq-transport-18.txt). Each endpoint
//! keeps a unidirectional control stream (SETUP, then GOAWAY); every
//! request opens its own bidirectional stream, which carries the response
//! and ends with the request: cancelling a request resets its stream
//! (§3.3, §3.3.2).

pub(crate) mod codec;
pub(crate) mod error_codes;
pub(crate) mod message_stream;
pub(crate) mod messages;
pub(crate) mod objects;
pub(crate) mod parameters;
pub(crate) mod request_streams;
pub(crate) mod setup;

use std::{
    collections::{HashMap, HashSet},
    mem,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::BytesMut;

use crate::{
    RequestFailure,
    modules::{
        executor,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::group_order::GroupOrder, subscribe_update::SubscribeUpdate,
                },
                enums::{RequestId, ResponseMessage},
                error_codes::DataStreamResetCode,
                handler::publish_done_handler::PublishDoneHandler,
                namespace_interest::NamespaceInterest,
            },
            data_plane::stream::stream_sender::StreamSender,
            domains::{connection::Connection, session_context::SessionContext},
            version::{
                self, Notification, OutgoingRequest, OutgoingResponse, RequestIdReservation,
                UpdateAnswer,
                track_subscriptions::{self, FullTrackName, TrackSubscriptions},
                update_answer::{UpdateOutcome, UpdateWaiters},
            },
        },
        transport::{
            transport_connection::{BoxedReceiveStream, BoxedSendStream},
            transport_send_stream::TransportSendError,
        },
    },
};

use message_stream::{MessageDecoder, MessageReceiver};

/// What the request tasks need beyond the connection, known once the
/// control receiver starts.
struct Binding {
    session: Weak<SessionContext>,
    publish_done_sender: tokio::sync::mpsc::UnboundedSender<PublishDoneHandler>,
}

/// A request task's connection and the session it belongs to.
pub(crate) struct Scope {
    pub(crate) session: Arc<SessionContext>,
    pub(crate) connection: Arc<Connection>,
}

impl Scope {
    /// `None` once the connection or its session is gone.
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

/// What a request stream was opened for; decides which message a
/// notification becomes and which event the end of the stream raises.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RequestStreamKind {
    Subscribe,
    TrackStatus,
    Fetch,
    Publish,
    PublishNamespace(Vec<String>),
    SubscribeNamespace(Vec<String>),
    /// Reaches the application as a namespace subscription for
    /// `NamespaceInterest::Tracks`.
    SubscribeTracks(Vec<String>),
}

impl RequestStreamKind {
    /// The prefix of a SUBSCRIBE_NAMESPACE `namespace` falls under; only that
    /// request takes NAMESPACE and NAMESPACE_DONE (§10.16, §10.17).
    fn namespace_prefix_of(&self, namespace: &[String]) -> Option<&[String]> {
        match self {
            Self::SubscribeNamespace(prefix) if namespace.starts_with(prefix) => Some(prefix),
            _ => None,
        }
    }

    /// A namespace subscription moved to `prefix` (§10.9.2).
    pub(crate) fn with_namespace_prefix(&self, prefix: Vec<String>) -> Self {
        match self {
            Self::SubscribeNamespace(_) => Self::SubscribeNamespace(prefix),
            Self::SubscribeTracks(_) => Self::SubscribeTracks(prefix),
            _ => unreachable!("only namespace subscriptions take a TRACK_NAMESPACE_PREFIX"),
        }
    }
}

#[derive(Debug, Clone)]
struct RequestStream {
    kind: RequestStreamKind,
    sender: Arc<StreamSender>,
    /// For a subscription: the priority its objects inherit when they omit
    /// one, from its SUBSCRIBE_OK or PUBLISH (§12.4).
    default_publisher_priority: u8,
    /// For a FETCH the peer sent: how far its response has come.
    fetch: ServedFetch,
    /// Notified when this side cancels the request: the task reading the
    /// stream then stops the peer's half with STOP_SENDING (§3.3.2).
    reader_stop: Arc<tokio::sync::Notify>,
    /// For a SUBSCRIBE_NAMESPACE the peer sent, until it is answered: the
    /// namespaces to send as NAMESPACE after its REQUEST_OK, as the first
    /// message of the response is REQUEST_OK or REQUEST_ERROR (§10.18).
    held_namespaces: Option<HashSet<Vec<String>>>,
    update_waiters: Arc<UpdateWaiters>,
    /// For a SUBSCRIBE_TRACKS the peer sent: the tracks PUBLISH_BLOCKED went
    /// out for on it. No PUBLISH for them follows while the stream lives
    /// (§6.1), whatever prefix it moves to (§10.9.2).
    blocked_tracks: HashSet<(Vec<String>, String)>,
    /// For a SUBSCRIBE_NAMESPACE this side sent: the namespaces it announced.
    announced: Arc<AnnouncedNamespaces>,
    /// For a request the peer sent: whether this side's first response went
    /// out. No PUBLISH_BLOCKED precedes a SUBSCRIBE_TRACKS' REQUEST_OK
    /// (§6.1), and `cancel_incoming` keeps the response from being reset.
    accepted: bool,
}

impl RequestStream {
    fn new(kind: RequestStreamKind, sender: Arc<StreamSender>) -> Self {
        Self {
            kind,
            sender,
            default_publisher_priority: messages::DEFAULT_PUBLISHER_PRIORITY,
            fetch: ServedFetch::Open,
            reader_stop: Arc::default(),
            held_namespaces: None,
            update_waiters: Arc::default(),
            blocked_tracks: HashSet::new(),
            announced: Arc::default(),
            accepted: false,
        }
    }
}

/// The namespaces a SUBSCRIBE_NAMESPACE this side sent announced and no
/// NAMESPACE_DONE withdrew, with the Request ID each reached the application
/// under. Each change raises its event under the lock, so once the request
/// ended, the PUBLISH_NAMESPACE_DONEs its end raises are exactly for the
/// Request IDs `end` returned.
#[derive(Debug, Default)]
pub(super) struct AnnouncedNamespaces(std::sync::Mutex<Announced>);

#[derive(Debug, Default)]
struct Announced {
    namespaces: HashMap<Vec<String>, RequestId>,
    ended: bool,
}

impl AnnouncedNamespaces {
    /// Records `namespace` under the Request ID `announce` raises it with,
    /// unless it is recorded already. Returns `false` once the request ended.
    pub(super) fn announce(
        &self,
        namespace: Vec<String>,
        announce: impl FnOnce() -> RequestId,
    ) -> bool {
        let mut announced = self.lock();
        if announced.ended {
            return false;
        }
        announced
            .namespaces
            .entry(namespace)
            .or_insert_with(announce);
        true
    }

    /// Forgets `namespace` and passes its Request ID to `withdraw`. Returns
    /// `None` once the request ended, and `Some(false)` when `namespace` was
    /// not announced.
    pub(super) fn withdraw(
        &self,
        namespace: &[String],
        withdraw: impl FnOnce(RequestId),
    ) -> Option<bool> {
        let mut announced = self.lock();
        if announced.ended {
            return None;
        }
        let request_id = announced.namespaces.remove(namespace);
        request_id.map(withdraw);
        Some(request_id.is_some())
    }

    /// Ends the request and returns the Request IDs of the namespaces it
    /// still announces, which `withdraw_all` withdraws.
    fn end(&self) -> Vec<RequestId> {
        let mut announced = self.lock();
        announced.ended = true;
        announced.namespaces.values().copied().collect()
    }

    /// Also ends the request.
    pub(super) fn withdraw_all(&self, mut withdraw: impl FnMut(Vec<String>, RequestId)) {
        let mut announced = self.lock();
        announced.ended = true;
        for (namespace, request_id) in announced.namespaces.drain() {
            withdraw(namespace, request_id);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Announced> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// How far this side has served a FETCH the peer sent. §5.2: a publisher
/// destroys the state of a FETCH after closing its response stream, so once
/// both FETCH_OK is sent and the response stream has ended, the transitions
/// return `None`: the entry goes and the request stream ends with FIN. The
/// response stream, once opened, is reset with the request stream when the
/// FETCH is cancelled (§5.2), and, still open, when it is rejected. `R` is the response stream, a parameter so
/// the transitions can be checked without a transport.
#[derive(Debug, Clone, Default)]
enum ServedFetch<R = Arc<StreamSender>> {
    /// Neither FETCH_OK sent nor a response stream opened.
    #[default]
    Open,
    /// The response stream is open; FETCH_OK not sent yet.
    ResponseAttached(R),
    /// FETCH_OK sent; the response stream, if opened, has not ended.
    OkSent { response: Option<R> },
    /// The response stream ended (FIN or reset); FETCH_OK not sent yet. A
    /// cancel still resets the stream it holds.
    ResponseEnded { response: Option<R> },
}

impl<R> ServedFetch<R> {
    fn attach(self, response: R) -> Self {
        match self {
            Self::Open | Self::ResponseAttached(_) => Self::ResponseAttached(response),
            Self::OkSent { .. } => Self::OkSent {
                response: Some(response),
            },
            Self::ResponseEnded { .. } => Self::ResponseEnded {
                response: Some(response),
            },
        }
    }

    fn ok_sent(self) -> Option<Self> {
        match self {
            Self::Open => Some(Self::OkSent { response: None }),
            Self::ResponseAttached(response) => Some(Self::OkSent {
                response: Some(response),
            }),
            Self::OkSent { .. } => Some(self),
            Self::ResponseEnded { .. } => None,
        }
    }

    fn response_ended(self) -> Option<Self> {
        match self {
            Self::Open => Some(Self::ResponseEnded { response: None }),
            Self::ResponseAttached(response) => Some(Self::ResponseEnded {
                response: Some(response),
            }),
            Self::ResponseEnded { .. } => Some(self),
            Self::OkSent { .. } => None,
        }
    }

    fn response(&self) -> Option<&R> {
        match self {
            Self::Open => None,
            Self::ResponseAttached(response) => Some(response),
            Self::OkSent { response } | Self::ResponseEnded { response } => response.as_ref(),
        }
    }
}

#[derive(Default)]
struct Requests {
    /// Streams of requests this endpoint sent.
    outgoing: HashMap<RequestId, RequestStream>,
    /// Streams of requests the peer sent.
    incoming: HashMap<RequestId, RequestStream>,
    peer_request_ids: HashSet<RequestId>,
    /// The peer's requests whose event was handed to the application.
    delivered: HashSet<RequestId>,
    /// Namespaces sent as NAMESPACE, with the SUBSCRIBE_NAMESPACE stream
    /// that carried them.
    advertised: HashMap<Vec<String>, RequestId>,
    /// Subscriptions this side publishes that the subscriber ended before
    /// PUBLISH_DONE: the PUBLISH_DONE that later ends one has nothing to end.
    withdrawn: HashSet<RequestId>,
    /// Taking a SUBSCRIBE or PUBLISH stream out of `outgoing` or `incoming`
    /// ends its subscription here.
    subscriptions: TrackSubscriptions,
}

/// Request IDs this side makes up for events that need no response (a
/// NAMESPACE raised as PUBLISH_NAMESPACE) count down from here, far above
/// any the peer would use, so they cannot collide with real ones.
const FIRST_SYNTHETIC_REQUEST_ID: RequestId = u64::MAX;

pub(crate) struct ControlChannel {
    control: StreamSender,
    /// The Request ID of this side's next request (§10.1).
    next_request_id: tokio::sync::Mutex<RequestId>,
    /// The Request ID after the last one this side wrote.
    pub(super) written_request_id_end: AtomicU64,
    synthetic_request_id: AtomicU64,
    /// The parity of the peer's Request IDs (§10.1).
    peer_parity: u64,
    requests: std::sync::Mutex<Requests>,
    /// Notified after a peer request's event is handed over.
    request_delivered: tokio::sync::Notify,
    /// The peer's SETUP declared the TRACE_CONTEXT Setup Option.
    pub(super) peer_reads_trace_context: bool,
    /// Held while a NAMESPACE or NAMESPACE_DONE is built and sent, and while
    /// a namespace subscription moves to a new prefix and is answered, so
    /// each suffix is relative to the prefix the subscriber last heard of
    /// (§10.9.2).
    namespace_writes: tokio::sync::Mutex<()>,
    binding: std::sync::OnceLock<Binding>,
}

fn cancelled() -> u64 {
    error_codes::stream_reset_code_to_wire(DataStreamResetCode::Cancelled)
}

/// Cancels the peer's request. Once it is answered, this side's half ends
/// with FIN, as a reset would discard a response the peer has not read yet;
/// STOP_SENDING alone cancels it (§3.3.2).
async fn cancel_incoming(stream: Option<RequestStream>) -> Result<(), TransportSendError> {
    match stream {
        Some(stream) if stream.accepted => {
            stream.reader_stop.notify_one();
            stream.sender.close().await
        }
        stream => cancel(stream).await,
    }
}

/// Withdraws a request (§3.3.2): this side's half of its stream is reset,
/// and the peer's half stopped with STOP_SENDING, which a FETCH requires
/// (§5.2).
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
        control: StreamSender,
        first_request_id: RequestId,
        peer_reads_trace_context: bool,
    ) -> Self {
        Self {
            control,
            peer_reads_trace_context,
            next_request_id: tokio::sync::Mutex::new(first_request_id),
            written_request_id_end: AtomicU64::new(first_request_id),
            synthetic_request_id: AtomicU64::new(FIRST_SYNTHETIC_REQUEST_ID),
            peer_parity: 1 - first_request_id,
            requests: std::sync::Mutex::new(Requests::default()),
            request_delivered: tokio::sync::Notify::new(),
            namespace_writes: tokio::sync::Mutex::new(()),
            binding: std::sync::OnceLock::new(),
        }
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
        publish_done_sender: tokio::sync::mpsc::UnboundedSender<PublishDoneHandler>,
    ) {
        let _ = self.binding.set(Binding {
            session,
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

    /// draft-18 has no Maximum Request ID (the QUIC stream limit bounds
    /// requests instead), so the reservation never waits on the peer.
    pub(super) async fn reserve_request_id(&self) -> RequestIdReservation<'_> {
        RequestIdReservation(tokio::sync::MutexGuard::map(
            self.next_request_id.lock().await,
            |next| next,
        ))
    }

    /// Call once the request of `reservation` is written or answered here.
    fn consume(&self, reservation: RequestIdReservation<'_>) {
        let RequestIdReservation(mut next_request_id) = reservation;
        *next_request_id += 2;
        self.written_request_id_end
            .store(*next_request_id, Ordering::Relaxed);
    }

    /// The Request ID after the largest one the peer has used, for GOAWAY.
    fn next_peer_request_id(&self) -> RequestId {
        self.requests()
            .peer_request_ids
            .iter()
            .max()
            .map_or(self.peer_parity, |largest| largest + 2)
    }

    /// Registers the peer's request and runs `emit`, which hands its event
    /// over, under one lock, so a request `wait_delivered` holds back is
    /// handed over after it.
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
        requests.delivered.insert(request_id);
        emit();
        drop(requests);
        self.request_delivered.notify_waiters();
    }

    /// Resolves once the event of the peer's request `request_id` was handed
    /// over, or after the control message timeout. Each request has its own
    /// stream, so a Joining FETCH can arrive before the SUBSCRIBE it joins;
    /// the FETCH waits for it (§10.12.2).
    async fn wait_delivered(&self, request_id: RequestId) {
        let delivered = async {
            loop {
                let notified = self.request_delivered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.requests().delivered.contains(&request_id) {
                    return;
                }
                notified.await;
            }
        };
        let _ = executor::timeout(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT, delivered).await;
    }

    /// `false` for a Request ID of the wrong parity or one already used
    /// (§10.1).
    fn accept_peer_request_id(&self, request_id: RequestId) -> bool {
        request_id % 2 == self.peer_parity && self.requests().peer_request_ids.insert(request_id)
    }

    fn synthetic_request_id(&self) -> RequestId {
        self.synthetic_request_id.fetch_sub(1, Ordering::SeqCst)
    }

    fn is_synthetic(&self, request_id: RequestId) -> bool {
        request_id > self.synthetic_request_id.load(Ordering::SeqCst)
    }

    fn forget_advertised(&self, subscription_request_id: RequestId) {
        self.requests()
            .advertised
            .retain(|_, request_id| *request_id != subscription_request_id);
    }

    /// The peer's SUBSCRIBE_NAMESPACE `namespace` falls under, with the
    /// length of its prefix.
    fn namespace_subscription(
        &self,
        namespace: &[String],
    ) -> Option<(RequestId, RequestStream, usize)> {
        self.requests()
            .incoming
            .iter()
            .find_map(|(request_id, stream)| {
                let prefix = stream.kind.namespace_prefix_of(namespace)?;
                Some((*request_id, stream.clone(), prefix.len()))
            })
    }

    /// The namespaces held for the peer's unanswered SUBSCRIBE_NAMESPACE
    /// `namespace` falls under.
    fn held_namespaces<'a>(
        requests: &'a mut Requests,
        namespace: &[String],
    ) -> Option<&'a mut HashSet<Vec<String>>> {
        requests
            .incoming
            .values_mut()
            .find(|stream| stream.kind.namespace_prefix_of(namespace).is_some())?
            .held_namespaces
            .as_mut()
    }

    /// REQUEST_OK for the peer's SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS
    /// `request_id`, then a NAMESPACE for each namespace held for it.
    async fn accept_namespace_subscription(
        &self,
        request_id: RequestId,
    ) -> Result<(), TransportSendError> {
        let _namespace_writes = self.namespace_writes.lock().await;
        let message = messages::encode_empty_request_ok();
        self.send_on_incoming(request_id, message, false).await?;
        let held = self
            .requests()
            .incoming
            .get_mut(&request_id)
            .and_then(|stream| Some((stream.held_namespaces.take()?, stream.clone())));
        let Some((held_namespaces, stream)) = held else {
            return Ok(());
        };
        for namespace in held_namespaces {
            let Some(prefix) = stream.kind.namespace_prefix_of(&namespace) else {
                continue;
            };
            let message =
                messages::encode_namespace(messages::NAMESPACE, &namespace[prefix.len()..])
                    .map_err(encode_error)?;
            stream.sender.send(&message).await?;
            self.requests().advertised.insert(namespace, request_id);
        }
        Ok(())
    }

    /// draft-14 announces a namespace to a namespace subscriber with
    /// PUBLISH_NAMESPACE; draft-18 sends NAMESPACE on the subscription's
    /// stream instead (§6.1), once: a namespace the subscription already
    /// heard of is not sent again. The announcement is accepted at once, as
    /// no response follows. While the SUBSCRIBE_NAMESPACE is unanswered, the
    /// NAMESPACE is held and sent after its REQUEST_OK (§10.18). `None` when
    /// the peer has no SUBSCRIBE_NAMESPACE for it, so it goes as
    /// PUBLISH_NAMESPACE.
    async fn advertise_namespace(
        &self,
        request_id: RequestId,
        namespace: &[String],
    ) -> Result<Option<PendingResponse>, RequestFailure> {
        let _namespace_writes = self.namespace_writes.lock().await;
        let Some((subscription_request_id, stream, prefix_len)) =
            self.namespace_subscription(namespace)
        else {
            return Ok(None);
        };
        let accepted = PendingResponse::resolved(ResponseMessage::PublishNamespaceOk(request_id));
        if self.requests().advertised.get(namespace) == Some(&subscription_request_id) {
            return Ok(Some(accepted));
        }
        if let Some(held_namespaces) = Self::held_namespaces(&mut self.requests(), namespace) {
            held_namespaces.insert(namespace.to_vec());
            return Ok(Some(accepted));
        }
        let message = messages::encode_namespace(messages::NAMESPACE, &namespace[prefix_len..])
            .map_err(|_| RequestFailure::ProtocolViolation("namespace could not be encoded"))?;
        stream.sender.send(&message).await?;
        self.requests()
            .advertised
            .insert(namespace.to_vec(), subscription_request_id);
        Ok(Some(accepted))
    }

    /// §10.9.2: the peer's SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS
    /// `request_id`, of `kind`, moves to `prefix` and is answered with
    /// REQUEST_OK on `sender`. A namespace announced under the old prefix that
    /// the new one leaves out is forgotten, as no NAMESPACE_DONE could name it.
    /// Returns the subscription's new kind.
    async fn move_namespace_subscription(
        &self,
        request_id: RequestId,
        kind: &RequestStreamKind,
        prefix: Vec<String>,
        sender: &StreamSender,
    ) -> RequestStreamKind {
        let moved = kind.with_namespace_prefix(prefix);
        let _namespace_writes = self.namespace_writes.lock().await;
        {
            let mut requests = self.requests();
            if let Some(stream) = requests.incoming.get_mut(&request_id) {
                stream.kind = moved.clone();
            }
            requests.advertised.retain(|namespace, subscription| {
                *subscription != request_id || moved.namespace_prefix_of(namespace).is_some()
            });
        }
        if let Ok(message) = messages::encode_empty_request_ok()
            && let Err(error) = sender.send(&message).await
        {
            tracing::debug!(%error, "could not answer REQUEST_UPDATE");
        }
        moved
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

    /// Applies `progress` to the FETCH the peer sent as `request_id`, and
    /// ends its request stream with FIN once it returns `None` (both
    /// FETCH_OK and the end of the response stream are done).
    async fn advance_fetch(
        &self,
        request_id: RequestId,
        progress: impl FnOnce(ServedFetch) -> Option<ServedFetch>,
    ) -> Result<(), TransportSendError> {
        let ended = {
            let mut requests = self.requests();
            let Some(stream) = requests.incoming.get_mut(&request_id) else {
                return Ok(());
            };
            if let Some(fetch) = progress(mem::take(&mut stream.fetch)) {
                stream.fetch = fetch;
                return Ok(());
            }
            requests.incoming.remove(&request_id)
        };
        match ended {
            Some(stream) => stream.sender.close().await,
            None => Ok(()),
        }
    }

    pub(super) async fn fetch_response_stopped(
        connection: &Arc<Connection>,
        request_id: RequestId,
    ) {
        if let Some(scope) = Scope::of(&Arc::downgrade(connection)) {
            request_streams::fetch_cancelled(&scope, request_id).await;
        }
    }

    pub(super) async fn fetch_response_ended(
        &self,
        request_id: RequestId,
    ) -> Result<(), TransportSendError> {
        self.advance_fetch(request_id, ServedFetch::response_ended)
            .await
    }

    pub(super) fn attach_fetch_response(
        &self,
        request_id: RequestId,
        response: &Arc<StreamSender>,
    ) -> bool {
        match self.requests().incoming.get_mut(&request_id) {
            Some(stream) if stream.kind == RequestStreamKind::Fetch => {
                stream.fetch = mem::take(&mut stream.fetch).attach(response.clone());
                true
            }
            _ => false,
        }
    }

    /// §5.2: the publisher of a cancelled FETCH resets its request stream
    /// and its response stream. `false` when the FETCH the peer sent as
    /// `request_id` had ended already.
    async fn reset_cancelled_fetch(&self, request_id: RequestId) -> bool {
        let Some(stream) = self.take_incoming(request_id) else {
            return false;
        };
        let response = stream.fetch.response().cloned();
        if let Err(error) = cancel(Some(stream)).await {
            tracing::debug!(%error, "could not reset the request stream of a cancelled FETCH");
        }
        if let Some(response) = response
            && let Err(error) = response.reset(cancelled()).await
        {
            tracing::debug!(%error, "could not reset the response stream of a cancelled FETCH");
        }
        true
    }

    fn take_incoming(&self, request_id: RequestId) -> Option<RequestStream> {
        let mut requests = self.requests();
        let stream = requests.incoming.remove(&request_id)?;
        requests.subscriptions.ended(request_id);
        Some(stream)
    }

    fn take_outgoing(&self, request_id: RequestId) -> Option<RequestStream> {
        let mut requests = self.requests();
        let stream = requests.outgoing.remove(&request_id)?;
        requests.subscriptions.ended(request_id);
        Some(stream)
    }

    /// Takes the stream of the peer's request `request_id`, which the peer
    /// ended; a SUBSCRIBE among them is remembered as withdrawn.
    fn take_ended_incoming(&self, request_id: RequestId) -> Option<RequestStream> {
        let mut requests = self.requests();
        let stream = requests.incoming.remove(&request_id)?;
        requests.subscriptions.ended(request_id);
        if stream.kind == RequestStreamKind::Subscribe {
            requests.withdrawn.insert(request_id);
        }
        Some(stream)
    }

    /// Takes the stream of this side's request `request_id`, which the peer
    /// ended; a PUBLISH among them is remembered as withdrawn.
    fn take_ended_outgoing(&self, request_id: RequestId) -> Option<RequestStream> {
        let mut requests = self.requests();
        let stream = requests.outgoing.remove(&request_id)?;
        requests.subscriptions.ended(request_id);
        if stream.kind == RequestStreamKind::Publish {
            requests.withdrawn.insert(request_id);
        }
        Some(stream)
    }

    /// Whether this side's SUBSCRIBE `request_id` still counts on its
    /// SUBSCRIBE_OK; `false` once the peer's PUBLISH of its track replaced it.
    fn subscribe_answered(&self, request_id: RequestId) -> bool {
        self.requests()
            .subscriptions
            .subscribe_ok_received(request_id)
    }

    /// Withdraws this side's SUBSCRIBE `request_id` of `track` for the peer's
    /// PUBLISH of it (§5.1) by resetting its stream, which fails the caller
    /// with `Withdrawn`. A SUBSCRIBE still being written withdraws itself
    /// once written (`send_request`).
    async fn withdraw_replaced_subscribe(&self, request_id: RequestId, track: &FullTrackName) {
        track_subscriptions::log_withdrawn(request_id, track);
        if let Err(error) = cancel(self.take_outgoing(request_id)).await {
            tracing::debug!(request_id, %error, "could not reset a withdrawn SUBSCRIBE");
        }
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

    /// The stream of a PUBLISH. §6.1: one for a track the peer's
    /// SUBSCRIBE_TRACKS covers does not wait for the peer's stream limit;
    /// when it allows none, PUBLISH_BLOCKED goes on that SUBSCRIBE_TRACKS
    /// instead, its suffix relative to the prefix the peer last heard of
    /// (§10.9.2). A track PUBLISH_BLOCKED went out for gets no PUBLISH while
    /// that SUBSCRIBE_TRACKS lives (§6.1 MUST NOT).
    async fn open_publish_stream(
        &self,
        connection: &Connection,
        track_namespace: &[String],
        track_name: &str,
    ) -> Result<(BoxedSendStream, BoxedReceiveStream), RequestFailure> {
        let namespace_writes = self.namespace_writes.lock().await;
        if self.is_publish_blocked(track_namespace, track_name) {
            tracing::debug!("PUBLISH_BLOCKED went out for the track; not sending its PUBLISH");
            return Err(RequestFailure::PublishBlocked);
        }
        let Some(blocked) = self.publish_blocked_for(track_namespace, track_name) else {
            drop(namespace_writes);
            return match connection.transport.open_bi().await {
                Ok(streams) => Ok(streams),
                Err(_) => Err(connection.session_closed().await),
            };
        };
        let (subscribe_tracks_id, subscribe_tracks, publish_blocked) =
            blocked.map_err(|error| {
                tracing::error!(%error, "PUBLISH_BLOCKED could not be encoded");
                RequestFailure::ProtocolViolation("request could not be encoded")
            })?;
        let opened = match connection.transport.try_open_bi().await {
            Ok(opened) => opened,
            Err(_) => return Err(connection.session_closed().await),
        };
        match opened {
            Some(streams) => Ok(streams),
            None => {
                tracing::info!("no stream for a PUBLISH; sending PUBLISH_BLOCKED");
                if let Some(stream) = self.requests().incoming.get_mut(&subscribe_tracks_id) {
                    stream
                        .blocked_tracks
                        .insert((track_namespace.to_vec(), track_name.to_string()));
                }
                subscribe_tracks.send(&publish_blocked).await?;
                Err(RequestFailure::PublishBlocked)
            }
        }
    }

    /// Whether PUBLISH_BLOCKED went out for the track on a SUBSCRIBE_TRACKS
    /// of the peer that is still open.
    fn is_publish_blocked(&self, track_namespace: &[String], track_name: &str) -> bool {
        let track = (track_namespace.to_vec(), track_name.to_string());
        self.requests()
            .incoming
            .values()
            .any(|stream| stream.blocked_tracks.contains(&track))
    }

    /// The PUBLISH_BLOCKED for a track the peer's accepted SUBSCRIBE_TRACKS
    /// covers, with the Request ID and stream of that SUBSCRIBE_TRACKS.
    fn publish_blocked_for(
        &self,
        track_namespace: &[String],
        track_name: &str,
    ) -> Option<anyhow::Result<(RequestId, Arc<StreamSender>, BytesMut)>> {
        let (request_id, sender, prefix_len) = self
            .requests()
            .incoming
            .iter()
            .filter_map(|(request_id, stream)| match &stream.kind {
                RequestStreamKind::SubscribeTracks(prefix)
                    if stream.accepted && track_namespace.starts_with(prefix) =>
                {
                    Some((*request_id, stream.sender.clone(), prefix.len()))
                }
                _ => None,
            })
            .max_by_key(|(_, _, prefix_len)| *prefix_len)?;
        Some(
            messages::encode_publish_blocked(&track_namespace[prefix_len..], track_name)
                .map(|message| (request_id, sender, message)),
        )
    }

    // On wasm32 the browser transport is !Send, but the context is shared with
    // the native build, where the tasks run on a multi-threaded executor.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    /// Writes the request before releasing `reservation`, so the Request ID
    /// stays unused when the request is not written.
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
        let subscription = request.subscription();
        let published_track = match &request {
            OutgoingRequest::Publish(publish) => Some((
                publish.track_namespace_tuple.clone(),
                publish.track_name.clone(),
            )),
            _ => None,
        };
        let subscribed_only = matches!(request, OutgoingRequest::SubscribedNamespace(_));
        let (request_id, kind, message, group_order) = match request {
            OutgoingRequest::Subscribe(subscribe) => (
                subscribe.request_id,
                RequestStreamKind::Subscribe,
                messages::encode_subscribe(&subscribe).map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::TrackStatus(track_status) => (
                track_status.request_id,
                RequestStreamKind::TrackStatus,
                messages::encode_track_status(&track_status).map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::Fetch(fetch) => (
                fetch.request_id,
                RequestStreamKind::Fetch,
                messages::encode_fetch(&fetch).map_err(encoding_failed)?,
                Some(fetch.group_order),
            ),
            OutgoingRequest::Publish(publish) => (
                publish.request_id,
                RequestStreamKind::Publish,
                messages::encode_publish(&publish).map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::PublishNamespace(publish_namespace)
            | OutgoingRequest::SubscribedNamespace(publish_namespace) => (
                publish_namespace.request_id,
                RequestStreamKind::PublishNamespace(publish_namespace.track_namespace.clone()),
                messages::encode_publish_namespace(&publish_namespace).map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::SubscribeNamespace(subscribe_namespace) => (
                subscribe_namespace.request_id,
                RequestStreamKind::SubscribeNamespace(
                    subscribe_namespace.track_namespace_prefix.clone(),
                ),
                messages::encode_subscribe_namespace(&subscribe_namespace)
                    .map_err(encoding_failed)?,
                None,
            ),
            OutgoingRequest::SubscribeTracks(subscribe_tracks) => (
                subscribe_tracks.request_id,
                RequestStreamKind::SubscribeTracks(subscribe_tracks.track_namespace_prefix.clone()),
                messages::encode_subscribe_tracks(&messages::SubscribeTracksMessage {
                    request_id: subscribe_tracks.request_id,
                    track_namespace_prefix: subscribe_tracks.track_namespace_prefix,
                    authorization_tokens: subscribe_tracks.authorization_token,
                    forward: true,
                    trace_context: subscribe_tracks.trace_context,
                })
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
            match self
                .advertise_namespace(request_id, track_namespace)
                .await?
            {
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
                self.open_publish_stream(connection, &track_namespace, &track_name)
                    .await?
            }
            None => match connection.transport.open_bi().await {
                Ok(streams) => streams,
                Err(_) => return Err(connection.session_closed().await),
            },
        };
        let sender = Arc::new(StreamSender::new(send_stream));
        debug_assert_eq!(request_id, reservation.request_id());
        sender.send(&message).await?;
        self.consume(reservation);
        let stream = RequestStream::new(kind, sender);
        let replaced = {
            let mut requests = self.requests();
            let replaced = claim.is_some() && !requests.subscriptions.holds(request_id);
            if !replaced {
                requests.outgoing.insert(request_id, stream.clone());
            }
            replaced
        };
        if replaced {
            // The peer's PUBLISH of the track replaced this SUBSCRIBE while
            // it was written.
            cancel(Some(stream)).await?;
            return Err(RequestFailure::Withdrawn);
        }
        if let Some(claim) = &mut claim {
            claim.request_id = None;
        }
        let (response_sender, receiver) = tokio::sync::oneshot::channel();
        let (handed_over, released) = tokio::sync::oneshot::channel();
        request_streams::OutgoingRequestTask {
            connection: Arc::downgrade(connection),
            request_id,
            stream,
            receiver: MessageReceiver::new(receive_stream, MessageDecoder),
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

    /// Sends REQUEST_UPDATE on the stream of the subscription it updates
    /// (§10.9.1).
    pub(super) async fn send_subscribe_update(
        &self,
        reservation: RequestIdReservation<'_>,
        update: SubscribeUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        debug_assert_eq!(update.request_id, reservation.request_id());
        let message =
            messages::encode_request_update(update.request_id, &update).map_err(encode_error)?;
        self.send_request_update(reservation, update.subscription_request_id, message)
            .await
    }

    pub(super) async fn send_new_group_request(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: RequestId,
        new_group_request: u64,
    ) -> Result<(), TransportSendError> {
        let message =
            messages::encode_new_group_request(reservation.request_id(), new_group_request)
                .map_err(encode_error)?;
        self.send_request_update(reservation, subscription_request_id, message)
            .await
            .map(drop)
    }

    /// The stream is the one this endpoint opened for its SUBSCRIBE or the
    /// one the peer opened for its PUBLISH.
    async fn send_request_update(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: RequestId,
        message: BytesMut,
    ) -> Result<UpdateAnswer, TransportSendError> {
        let stream = {
            let requests = self.requests();
            requests
                .outgoing
                .get(&subscription_request_id)
                .or_else(|| requests.incoming.get(&subscription_request_id))
                .cloned()
        };
        let Some(stream) = stream else {
            return Err(TransportSendError::ClosedStream);
        };
        // The waiter is queued only once the stream is held, so a caller
        // dropped while waiting for it leaves no waiter behind.
        let queued = stream.sender.queue(message).await;
        let update = stream.update_waiters.enqueue();
        let write = queued.write();
        self.consume(reservation);
        if let Err(error) = write.await {
            update.withdraw_unwritten();
            return Err(error);
        }
        Ok(update.written())
    }

    /// Hands the peer's REQUEST_OK or REQUEST_ERROR on `request_id`'s stream
    /// to the oldest REQUEST_UPDATE this side sent on it. A peer that
    /// coalesced several updates into one REQUEST_ERROR then ends the
    /// subscription (§10.9.1), which fails the updates still waiting.
    fn answer_update(&self, request_id: RequestId, outcome: UpdateOutcome) {
        let waiters = {
            let requests = self.requests();
            requests
                .outgoing
                .get(&request_id)
                .or_else(|| requests.incoming.get(&request_id))
                .map(|stream| stream.update_waiters.clone())
        };
        if let Some(waiters) = waiters {
            waiters.answer_front(outcome);
        }
    }

    /// A response to a synthetic Request ID goes nowhere.
    async fn send_on_incoming(
        &self,
        request_id: RequestId,
        message: anyhow::Result<BytesMut>,
        ends_request: bool,
    ) -> Result<(), TransportSendError> {
        if self.is_synthetic(request_id) {
            return Ok(());
        }
        let message = message.map_err(encode_error)?;
        let stream = if ends_request {
            self.take_incoming(request_id)
        } else {
            self.requests().incoming.get(&request_id).cloned()
        };
        let Some(stream) = stream else {
            tracing::debug!(request_id, "no open request stream for the response");
            return Err(TransportSendError::ClosedStream);
        };
        // Only a REQUEST_ERROR ends a FETCH here. Its response stream, still
        // open, is reset before the error goes out, so no object follows it
        // and the requester's STOP_SENDING has no stream left to reset (§5.2).
        if ends_request
            && let ServedFetch::ResponseAttached(response) = &stream.fetch
            && let Err(error) = response.reset(cancelled()).await
        {
            tracing::debug!(%error, request_id, "could not reset the response stream of a rejected FETCH");
        }
        stream.sender.send(&message).await?;
        if ends_request {
            stream.sender.close().await?;
        } else if let Some(open) = self.requests().incoming.get_mut(&request_id) {
            open.accepted = true;
        }
        Ok(())
    }

    pub(super) async fn respond(
        &self,
        response: OutgoingResponse,
    ) -> Result<(), TransportSendError> {
        match response {
            OutgoingResponse::SubscribeOk(ok) => {
                let message = messages::encode_subscribe_ok(&ok);
                self.send_on_incoming(ok.request_id, message, false).await
            }
            OutgoingResponse::TrackStatusOk(ok) => {
                let message = messages::encode_track_status_ok(&ok);
                // §10.14: the stream ends with the response.
                self.send_on_incoming(ok.request_id, message, true).await
            }
            OutgoingResponse::PublishOk(ok) => {
                let message = messages::encode_publish_ok(&ok);
                self.send_on_incoming(ok.request_id, message, false).await
            }
            OutgoingResponse::FetchOk(ok) => {
                let message = messages::encode_fetch_ok(&ok);
                self.send_on_incoming(ok.request_id, message, false).await?;
                self.advance_fetch(ok.request_id, ServedFetch::ok_sent)
                    .await
            }
            OutgoingResponse::PublishNamespaceOk(ok) => {
                let message = messages::encode_empty_request_ok();
                self.send_on_incoming(ok.request_id, message, false).await
            }
            OutgoingResponse::SubscribeNamespaceOk(ok) => {
                self.accept_namespace_subscription(ok.request_id).await
            }
            OutgoingResponse::Error {
                request_id,
                code,
                reason_phrase,
                ..
            } => {
                let message = messages::encode_request_error(code, &reason_phrase);
                // §3.3.2: a rejection ends with FIN.
                self.send_on_incoming(request_id, message, true).await
            }
        }
    }

    /// Returns the Request IDs of the namespaces the withdrawn subscriptions
    /// still announced; each gets a PUBLISH_NAMESPACE_DONE event and no other
    /// (§10.18).
    pub(super) async fn unsubscribe_namespace(
        &self,
        track_namespace_prefix: Vec<String>,
        interest: NamespaceInterest,
    ) -> Result<Vec<RequestId>, TransportSendError> {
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
                .filter_map(|kind| Self::take_by_kind(&mut requests.outgoing, kind))
                .collect()
        };
        let mut ended = Vec::new();
        for stream in streams {
            ended.extend(stream.announced.end());
            match cancel(Some(stream)).await {
                // The lost connection ended the request already.
                Ok(()) | Err(TransportSendError::ConnectionLost { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(ended)
    }

    pub(super) async fn notify(
        &self,
        notification: Notification,
    ) -> Result<(), TransportSendError> {
        match notification {
            Notification::Unsubscribe(unsubscribe) => {
                // Either our SUBSCRIBE or a subscription the peer's PUBLISH
                // started.
                match self.take_outgoing(unsubscribe.request_id) {
                    Some(stream) => cancel(Some(stream)).await,
                    None => cancel_incoming(self.take_incoming(unsubscribe.request_id)).await,
                }
            }
            Notification::PublishDone {
                request_id,
                code,
                stream_count,
                reason,
            } => {
                // Either a SUBSCRIBE the peer sent or our PUBLISH.
                let stream = self
                    .take_incoming(request_id)
                    .or_else(|| self.take_outgoing(request_id));
                let Some(stream) = stream else {
                    if self.requests().withdrawn.remove(&request_id) {
                        return Ok(());
                    }
                    return Err(TransportSendError::ClosedStream);
                };
                let message = messages::encode_publish_done(code, stream_count, &reason)
                    .map_err(encode_error)?;
                let sent = match stream.sender.send(&message).await {
                    Ok(()) => stream.sender.close().await,
                    error => error,
                };
                match sent {
                    // §5.1.1: STOP_SENDING ended the subscription already.
                    Err(TransportSendError::Stopped { .. }) => Ok(()),
                    sent => sent,
                }
            }
            Notification::FetchCancel(fetch_cancel) => {
                cancel(self.take_outgoing(fetch_cancel.request_id)).await
            }
            Notification::PublishNamespaceDone(done) => {
                let _namespace_writes = self.namespace_writes.lock().await;
                if let Some(held_namespaces) =
                    Self::held_namespaces(&mut self.requests(), &done.track_namespace)
                    && held_namespaces.remove(&done.track_namespace)
                {
                    return Ok(());
                }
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
                            messages::NAMESPACE_DONE,
                            &done.track_namespace[prefix.len()..],
                        )
                        .map_err(encode_error)?;
                        stream.sender.send(&message).await?;
                    }
                    return Ok(());
                }
                // One PUBLISH_NAMESPACE_DONE withdraws every PUBLISH_NAMESPACE of the namespace.
                let kind = RequestStreamKind::PublishNamespace(done.track_namespace);
                let streams = Self::take_all_by_kind(&mut self.requests().outgoing, &kind);
                if streams.is_empty() {
                    // draft-18 withdraws a namespace only on the request that
                    // told of it (§6.2, §10.17).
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
                cancel_incoming(stream).await
            }
            Notification::UnsubscribeNamespace {
                track_namespace_prefix,
                interest,
            } => self
                .unsubscribe_namespace(track_namespace_prefix, interest)
                .await
                .map(drop),
            Notification::GoAway(go_away) => {
                let message = messages::encode_go_away(&messages::GoAwayMessage {
                    new_session_uri: go_away.new_session_uri,
                    request_id: Some(self.next_peer_request_id()),
                })
                .map_err(encode_error)?;
                self.control.send(&message).await
            }
            // draft-18 bounds requests with the QUIC stream limit instead.
            Notification::MaxRequestId(_) | Notification::RequestsBlocked(_) => Ok(()),
        }
    }
}

/// This side's hold on a track for a SUBSCRIBE or PUBLISH being written,
/// released on drop until `request_id` is cleared once the request's stream
/// is registered; taking that stream then releases it.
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

/// §5.2: a subscriber keeps the state of a FETCH until its response stream
/// ends with FIN or a reset. Ends the request stream of a FETCH this side
/// sent with FIN then, or cancels it (`cancel`) when the reader of the
/// response stream is dropped first.
#[derive(Debug)]
pub(crate) struct FetchRequestEnd {
    connection: Weak<Connection>,
    request_id: RequestId,
    response_ended: bool,
}

impl FetchRequestEnd {
    pub(super) fn new(connection: Weak<Connection>, request_id: RequestId) -> Self {
        Self {
            connection,
            request_id,
            response_ended: false,
        }
    }

    pub(crate) fn response_ended(mut self) {
        self.response_ended = true;
    }
}

impl Drop for FetchRequestEnd {
    fn drop(&mut self) {
        end_outgoing(&self.connection, self.request_id, self.response_ended);
    }
}

/// Ends the stream of the request this side sent as `request_id`, if it is
/// still open: with FIN when `finished`, otherwise with a reset that cancels
/// the request (§3.3.2). Called from `Drop`, so it does not wait and, outside
/// a runtime, leaves the stream to its own drop.
fn end_outgoing(connection: &Weak<Connection>, request_id: RequestId, finished: bool) {
    let Some(connection) = connection.upgrade() else {
        return;
    };
    let Some(stream) = ControlChannel::of(&connection).take_outgoing(request_id) else {
        return;
    };
    executor::try_spawn("end draft-18 request", async move {
        let ended = if finished {
            stream.sender.close().await
        } else {
            cancel(Some(stream)).await
        };
        if let Err(error) = ended {
            tracing::debug!(%error, "could not end a request stream");
        }
    });
}

pub(crate) struct PendingResponse {
    receiver: tokio::sync::oneshot::Receiver<Option<ResponseMessage>>,
    /// Moves into the `ReceivedResponse`; see `ReceivedResponse::_handed_over`.
    handed_over: Option<tokio::sync::oneshot::Sender<()>>,
    cancel: RequestCancel,
}

/// A request this side sent on its own stream.
struct SentRequest {
    connection: Weak<Connection>,
    request_id: RequestId,
}

impl SentRequest {
    /// Withdraws the request; `track_alias`, of a SUBSCRIBE_OK the caller
    /// got, goes with it.
    fn cancel(self, track_alias: Option<u64>) {
        end_outgoing(&self.connection, self.request_id, false);
        if let Some(track_alias) = track_alias
            && let Some(scope) = Scope::of(&self.connection)
        {
            executor::try_spawn("abandon draft-18 track alias", async move {
                abandon_track_alias(&scope, self.request_id, track_alias).await;
            });
        }
    }
}

/// Withdraws the Track Alias of a SUBSCRIBE_OK the caller dropped before
/// `accept`, as draft-14's `handle_late_response` does: later objects on it
/// are discarded, and a receiver the caller registered is removed.
async fn abandon_track_alias(scope: &Scope, request_id: RequestId, track_alias: u64) {
    scope
        .session
        .cancel_unclaimed_track_alias(&scope.connection, track_alias)
        .await;
    scope
        .session
        .cancel_subscription(&scope.connection, request_id)
        .await;
}

/// Where the caller of a request this side sent is.
enum CallerState {
    /// `PendingResponse` waits for the response.
    AwaitingResponse(SentRequest),
    /// `ReceivedResponse` holds a success response not yet accepted, with
    /// the Track Alias of a SUBSCRIBE_OK.
    Delivered(SentRequest, Option<u64>),
    /// Answered without asking the peer, rejected, or accepted.
    Ended,
}

/// Resets the request stream when dropped `AwaitingResponse` or
/// `Delivered`; that withdraws the request (§3.3.2).
struct RequestCancel(CallerState);

impl RequestCancel {
    fn take(&mut self) -> CallerState {
        mem::replace(&mut self.0, CallerState::Ended)
    }

    /// The caller took a response: a success one is `Delivered` until
    /// `accept`, an error one cancels the request.
    fn deliver(&mut self, response: &ResponseMessage) -> Self {
        match self.take() {
            CallerState::AwaitingResponse(request) if is_success(response) => {
                let track_alias = match response {
                    ResponseMessage::SubscribeOk(ok) => Some(ok.track_alias),
                    _ => None,
                };
                Self(CallerState::Delivered(request, track_alias))
            }
            CallerState::AwaitingResponse(request) => {
                request.cancel(None);
                Self(CallerState::Ended)
            }
            state => Self(state),
        }
    }

    fn accept(&mut self) {
        self.take();
    }
}

impl Drop for RequestCancel {
    fn drop(&mut self) {
        match self.take() {
            CallerState::AwaitingResponse(request) => request.cancel(None),
            CallerState::Delivered(request, track_alias) => request.cancel(track_alias),
            CallerState::Ended => {}
        }
    }
}

/// A response the caller never took is withdrawn as one it took and dropped.
impl Drop for PendingResponse {
    fn drop(&mut self) {
        if let Ok(Some(response)) = self.receiver.try_recv() {
            drop(self.cancel.deliver(&response));
        }
    }
}

impl PendingResponse {
    /// A response known without asking the peer.
    fn resolved(response: ResponseMessage) -> Self {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let _ = sender.send(Some(response));
        Self {
            receiver,
            handed_over: None,
            cancel: RequestCancel(CallerState::Ended),
        }
    }

    /// Waits at most `CONTROL_MESSAGE_RESPONSE_TIMEOUT`; a timeout or an
    /// error response resets the request stream.
    pub(super) async fn response(mut self) -> Result<ReceivedResponse, RequestFailure> {
        match executor::timeout(
            version::CONTROL_MESSAGE_RESPONSE_TIMEOUT,
            &mut self.receiver,
        )
        .await
        {
            Ok(Ok(Some(message))) => {
                let cancel = self.cancel.deliver(&message);
                Ok(ReceivedResponse {
                    message,
                    cancel,
                    _handed_over: self.handed_over.take(),
                })
            }
            Ok(Ok(None)) => Err(RequestFailure::Withdrawn),
            Ok(Err(_)) => Err(RequestFailure::SessionClosed(None)),
            Err(_) => Err(RequestFailure::Timeout),
        }
    }
}

/// A response whose request stream is reset when this is dropped before
/// `accept`, as for one the caller stopped waiting for.
pub(crate) struct ReceivedResponse {
    message: ResponseMessage,
    cancel: RequestCancel,
    /// Dropped with the response; never sent. After a SUBSCRIBE_OK, the
    /// request stream's task reads the next message only then, so a
    /// PUBLISH_DONE right behind it finds the receiver the caller registers
    /// before `accept`.
    _handed_over: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ReceivedResponse {
    pub(super) fn message(&self) -> &ResponseMessage {
        &self.message
    }

    pub(super) fn accept(mut self) -> ResponseMessage {
        self.cancel.accept();
        self.message
    }
}

fn is_success(response: &ResponseMessage) -> bool {
    !matches!(
        response,
        ResponseMessage::SubscribeError(..)
            | ResponseMessage::PublishError(..)
            | ResponseMessage::FetchError(..)
            | ResponseMessage::TrackStatusError(..)
            | ResponseMessage::PublishNamespaceError(..)
            | ResponseMessage::SubscribeNameSpaceError(..)
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::{Bytes, BytesMut};
    use futures::FutureExt;

    use super::{
        CallerState, Connection, ControlChannel, PendingResponse, RequestCancel, RequestStream,
        RequestStreamKind, Scope, SentRequest, SessionContext, codec,
        message_stream::{MessageDecoder, MessageReceiver},
        messages, parameters,
        request_streams::OutgoingRequestTask,
    };

    use crate::{
        RequestErrorCode, RequestFailure, SessionEvent, TrackProperties, TrackWriter,
        fetch::{
            Fetch, FetchDataReceiver, FetchDataSender, FetchHandler, FetchOption, FetchParams,
            UnknownRange,
        },
        modules::{
            moqt::{
                control_plane::{
                    control_messages::messages::{
                        fetch::Fetch as FetchMessage, parameters::group_order::GroupOrder,
                        publish_namespace::PublishNamespace, subscribe::Subscribe,
                        subscribe_ok::SubscribeOk,
                    },
                    enums::ResponseMessage,
                },
                domains::{
                    connection::IncomingObjectNotification, session_events::MAX_UNREAD_EVENTS,
                },
            },
            moqt::{data_plane::stream::stream_sender::StreamSender, version::Version},
            test_support::{
                DISCONNECT_TIMEOUT, HANDSHAKE_TIMEOUT, StallingSendStream, accept_namespace,
                accept_publish, data_receiver, datagram_object, in_memory_draft18_sessions,
                location, mandatory_track_properties, next_datagram, next_event, next_subgroup,
                notify_datagram, published_track_between, read_fetch_objects, sent_update,
                spawn_connected_draft18_sessions, subscribed_track_reader,
                unread_events_at_the_limit, use_up_bidi_streams, within,
            },
            transport::transport_send_stream::TransportSendError,
        },
        namespace::{NamespaceInterest, PrefixUpdateAnswer, SubscribeNamespaceHandler},
        object::{
            ContentExists, DataReceiver, ForwardingPreference, KeyValuePair, Location, Object,
            ObjectStatus, Subgroup, VariantType,
        },
        publish::{PublishDoneCode, PublishOption},
        subscribe::{
            FilterType, SubscribeHandler, SubscribeOption, SubscribeUpdateHandler, UpdateAnswer,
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
                                "ns".into(),
                                format!("track-{index}"),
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
                            "ns".into(),
                            format!("track-{index}"),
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

    /// A client's channel with an outgoing subscription whose request stream
    /// is `stream`.
    fn channel_with_subscription(stream: &StallingSendStream) -> ControlChannel {
        let channel = ControlChannel::new(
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
        let message = messages::encode_new_group_request(reservation.request_id(), 1).unwrap();
        let mut send =
            Box::pin(channel.send_new_group_request(reservation, SUBSCRIPTION_REQUEST_ID, 1));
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
        let reservation = channel.reserve_request_id().await;
        let cancelled = channel.send_new_group_request(reservation, SUBSCRIPTION_REQUEST_ID, 1);
        assert!(cancelled.now_or_never().is_none());
        drop(held);
        stream.release.notify_one();
        let reservation = within(channel.reserve_request_id()).await;
        let message = messages::encode_new_group_request(reservation.request_id(), 1).unwrap();
        let update =
            within(channel.send_request_update(reservation, SUBSCRIPTION_REQUEST_ID, message))
                .await
                .unwrap();

        // Act
        channel.answer_update(SUBSCRIPTION_REQUEST_ID, Ok(()));

        // Assert
        let mut answer = update.0.expect("a draft-18 update has an answer");
        assert_eq!(answer.try_recv(), Ok(Ok(())));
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

    /// The SUBSCRIBE_OK of request 0 on `track_alias`.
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

    /// Waits until objects on `track_alias` are discarded, which the
    /// cleanup spawned on dropping a request does.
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

    /// A `RequestCancel` awaiting the response of a SUBSCRIBE registered as
    /// `client`'s outgoing request 0.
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
        let delivered = cancel.deliver(&ResponseMessage::SubscribeError(
            0,
            RequestErrorCode::InternalError,
            String::new(),
        ));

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

    /// Spawns a SUBSCRIBE from `client` and returns it with the handler
    /// `server` receives.
    async fn subscribe_requested(
        client: &crate::Session,
        server: &crate::Session,
        option: SubscribeOption,
    ) -> (
        tokio::task::JoinHandle<Result<crate::Subscription, RequestFailure>>,
        SubscribeHandler,
    ) {
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe("ns".into(), "track".into(), option)
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE");
        };
        (request, handler)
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
            let first = reader.next_object().await.unwrap().unwrap();
            let second = reader.next_object().await.unwrap().unwrap();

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
        let publish_done =
            messages::encode_publish_done(PublishDoneCode::TrackEnded, 0, "done").unwrap();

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
                "live//room".into(),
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
        let namespace = vec!["n"; 33].join("/");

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
                    "ns".into(),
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

    /// More FETCHes than the 1000 concurrent bidirectional streams a
    /// connection allows.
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
                        "ns".into(),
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
                subscriber.subscribe("ns".into(), "track".into(), SubscribeOption::default()),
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

    /// A FETCH from `client` that `server` answers with FETCH_OK and a
    /// response stream it keeps open.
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
                    "ns".into(),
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
        let reported = sender.report_unknown_range(unknown_through).await.unwrap();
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
                    last: unknown_through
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
            .report_unknown_range(location(0, u64::MAX))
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
                    "ns".into(),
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
            let request_ok = messages::encode_empty_request_ok().unwrap();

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
                matches!(refused, Ok(TransportSendError::Stopped { code: 0x1 })),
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

    /// Notifies `seen` when an event with `message` is logged on the test's
    /// thread, where a `#[tokio::test]` runs every task the session spawns.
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

    /// The returned Notify fires once the publisher reads a FETCH requester's FIN,
    /// as long as the returned guard lives.
    fn requester_fin_read() -> (Arc<tokio::sync::Notify>, tracing::subscriber::DefaultGuard) {
        let fin_read = Arc::new(tokio::sync::Notify::new());
        let logging = crate::modules::test_support::set_default_subscriber(
            tracing_subscriber::layer::SubscriberExt::with(
                tracing_subscriber::registry(),
                LoggedMessage {
                    message: "FETCH requester finished its request stream",
                    seen: fin_read.clone(),
                },
            ),
        );
        (fin_read, logging)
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
                .send(&messages::encode_empty_request_ok().unwrap())
                .await;

            // Assert: §5.2 the publisher resets the request and response streams
            assert_fetch_cancelled_with_reset_request_stream(scheme, event, request_reply);
            assert!(
                matches!(&response, Ok(Err(error)) if error.to_string().contains("reset")),
                "{scheme}: {response:?}"
            );
        }
    }

    /// A FETCH whose requester has sent STOP_SENDING on the response stream
    /// alone; returns the publisher's data sender and its request stream.
    async fn fetch_with_stopped_response_stream(
        client: &crate::Session,
        server: &crate::Session,
    ) -> (FetchDataSender, super::RequestStream) {
        let (_subscriber, receiver, handler, sender) =
            fetch_with_open_response(client, server).await;
        // Taken out of the registry, so dropping the receiver leaves the request stream alone.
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
                .send(&messages::encode_empty_request_ok().unwrap())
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
                .send(&messages::encode_empty_request_ok().unwrap())
                .await;

            // Assert: §5.2
            assert!(closed.is_err(), "{scheme}: {closed:?}");
            assert_fetch_cancelled_with_reset_request_stream(scheme, event, request_reply);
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
        let fetch = messages::encode_fetch(&FetchMessage {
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
        })
        .unwrap();
        fetch_sender.send(&fetch).await.unwrap();
        let before_subscribe = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            server.receive_event(),
        )
        .await;
        let (subscribe_stream, _subscribe_reply) = connection.transport.open_bi().await.unwrap();
        let subscribe_sender = StreamSender::new(subscribe_stream);
        let subscribe = messages::encode_subscribe(&Subscribe {
            request_id: subscribe_id,
            track_namespace: vec!["ns".to_string()],
            track_name: "track".to_string(),
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: true,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
        })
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

    #[tokio::test]
    async fn a_fin_after_a_fetch_does_not_cancel_it() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-fetch-fin", "moqt").await;
        let connection = client.publisher().session.connection();
        let (send_stream, _receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let fetch = messages::encode_fetch(&FetchMessage {
            request_id: connection.control.take_request_id().await,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            fetch_params: FetchParams::Standalone {
                track_namespace: vec!["ns".to_string()],
                track_name: "track".to_string(),
                start_location: location(0, 0),
                end_location: location(1, 0),
            },
            authorization_tokens: vec![],
            fill_timeout: None,
            trace_context: None,
        })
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
        let fetch = messages::encode_fetch(&FetchMessage {
            request_id: connection.control.take_request_id().await,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            fetch_params: FetchParams::Standalone {
                track_namespace: vec!["ns".to_string()],
                track_name: "track".to_string(),
                start_location: location(0, 0),
                end_location: location(1, 0),
            },
            authorization_tokens: vec![],
            fill_timeout: Some(0),
            trace_context: None,
        })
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
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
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
            .begin_publish_subscribed_namespace("live/room".into())
            .await;
        let announced = next_event(&client).await;

        // Assert
        assert!(sent.is_ok());
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(announced.track_namespace, "live/room");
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
            .begin_publish_subscribed_namespace("live/room".into())
            .await;
        let _marker = server
            .publisher()
            .begin_publish_namespace("marker".into())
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
        assert_eq!(next.track_namespace, "marker");
    }

    #[tokio::test]
    async fn a_namespace_subscriber_hears_namespaces_as_publish_namespace() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-namespaces", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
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
            .publish_namespace("live/room".into())
            .await
            .unwrap();
        let announced = next_event(&client).await;
        server
            .publisher()
            .publish_namespace_done("live/room".into())
            .await
            .unwrap();
        let withdrawn = next_event(&client).await;

        // Assert: NAMESPACE / NAMESPACE_DONE arrive as draft-14's events
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(announced.track_namespace, "live/room");
        announced.ok().await.unwrap();
        let SessionEvent::PublishNamespaceDone(withdrawn) = withdrawn else {
            panic!("expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
        };
        assert_eq!(withdrawn.track_namespace, "live/room");
    }

    #[tokio::test]
    async fn a_subscribe_namespace_to_the_empty_prefix_hears_every_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-empty-namespace-prefix", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(String::new(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        let prefix = handler.track_namespace_prefix_tuple.clone();
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Act
        let mut announced = Vec::new();
        for namespace in ["live/room", "other"] {
            server
                .publisher()
                .publish_namespace(namespace.into())
                .await
                .unwrap();
            let SessionEvent::PublishNamespace(handler) = next_event(&client).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
            announced.push(handler.track_namespace.clone());
        }

        // Assert
        assert!(prefix.is_empty(), "{prefix:?}");
        assert_eq!(announced, ["live/room", "other"]);
    }

    #[tokio::test]
    async fn publish_namespace_done_withdraws_every_request_of_its_namespace() {
        // Arrange: the namespace was published twice, on two requests
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-done-every-request", "moqt").await;
        let mut announced = Vec::new();
        for _ in 0..2 {
            let publisher = client.publisher();
            let request =
                tokio::spawn(async move { publisher.publish_namespace("live/room".into()).await });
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
            .publish_namespace_done("live/room".into())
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
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let mut announced = Vec::new();
        for namespace in ["live/room", "live/hall"] {
            server
                .publisher()
                .publish_namespace(namespace.into())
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
            .publish_namespace_done("live/room".into())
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
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let publisher = server.publisher();
        publisher
            .publish_namespace("live/room".into())
            .await
            .unwrap();
        let SessionEvent::PublishNamespace(room) = next_event(&client).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        publisher
            .publish_namespace("live/late".into())
            .await
            .unwrap();

        // Act
        let ended = client
            .subscriber()
            .unsubscribe_namespace("live".into())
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
    async fn namespaces_announced_as_namespace_each_keep_their_own_request_id() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-local-namespace-request-ids", "moqt").await;
        let subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        let publisher = server.publisher();

        // Act
        for namespace in ["live/room", "live/hall"] {
            publisher.publish_namespace(namespace.into()).await.unwrap();
        }

        // Assert
        assert!(publisher.session.publishes_namespace("live/room"));
        assert!(publisher.session.publishes_namespace("live/hall"));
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
            .publish_namespace("live//room".into())
            .await;
        server
            .publisher()
            .publish_namespace("live/room".into())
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
        assert_eq!(announced.track_namespace, "live/room");
    }

    /// Sends SUBSCRIBE_TRACKS for `prefix` on a request stream `client`
    /// opens by hand, and returns the stream with the handler `server`
    /// receives.
    async fn subscribe_tracks_requested(
        client: &crate::Session,
        server: &crate::Session,
        prefix: &str,
        forward: bool,
    ) -> (StreamSender, MessageReceiver, SubscribeNamespaceHandler) {
        let connection = client.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let message = messages::encode_subscribe_tracks(&messages::SubscribeTracksMessage {
            request_id: connection.control.take_request_id().await,
            track_namespace_prefix: vec![prefix.to_string()],
            authorization_tokens: vec![],
            forward,
            trace_context: None,
        })
        .unwrap();
        sender.send(&message).await.unwrap();
        let event = next_event(server).await;
        let SessionEvent::SubscribeNameSpace(handler) = event else {
            panic!("expected SUBSCRIBE_NAMESPACE, got {event:?}");
        };
        (
            sender,
            MessageReceiver::new(receive_stream, MessageDecoder),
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
            assert_eq!(handler.track_namespace_prefix, "live");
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
        let announcing =
            tokio::spawn(async move { publisher.publish_namespace("live/room".into()).await });
        let announced = next_event(&client).await;

        // Assert: a SUBSCRIBE_TRACKS takes no NAMESPACE (§10.16), so the
        // namespace goes as its own request
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(announced.track_namespace, "live/room");
        announced.ok().await.unwrap();
        assert!(announcing.await.unwrap().is_ok());
    }

    /// Calls `subscribe_namespace("live", interest)` on `client`; returns
    /// the pending call and the `count` handlers `server` receives.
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
                .subscribe_namespace("live".into(), interest)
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
        assert_eq!(withdrawn.track_namespace_prefix, "live");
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

        // Act
        client
            .subscriber()
            .unsubscribe_namespace("live".into())
            .await
            .unwrap();
        let mut withdrawn = Vec::new();
        for _ in 0..2 {
            let event = next_event(&server).await;
            let SessionEvent::UnsubscribeNamespace(handler) = event else {
                panic!("expected a namespace subscription withdrawn, got {event:?}");
            };
            withdrawn.push(handler.interest);
        }

        // Assert
        assert_eq!(
            interests(&withdrawn),
            interests(&[NamespaceInterest::Namespaces, NamespaceInterest::Tracks])
        );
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
            subscribed.push(handlers[0].interest);
        }

        // Act
        client
            .subscriber()
            .unsubscribe_namespace("live".into())
            .await
            .unwrap();
        let mut withdrawn = Vec::new();
        for _ in 0..2 {
            let event = next_event(&server).await;
            let SessionEvent::UnsubscribeNamespace(handler) = event else {
                panic!("expected a namespace subscription withdrawn, got {event:?}");
            };
            withdrawn.push(handler.interest);
        }

        // Assert: §6.1, each kind is its own request on the same prefix
        let both = interests(&[NamespaceInterest::Namespaces, NamespaceInterest::Tracks]);
        assert_eq!(interests(&subscribed), both);
        assert_eq!(interests(&withdrawn), both);
    }

    /// `server`'s response stream of the SUBSCRIBE_TRACKS for "live" that
    /// `client` sent and `server` accepted.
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
                stream.kind == super::RequestStreamKind::SubscribeTracks(vec!["live".into()])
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
            .send(&messages::encode_publish_blocked(&["room".to_string()], "video").unwrap())
            .await
            .unwrap();
        let event = next_event(&client).await;

        // Assert: §10.20, the suffix follows the SUBSCRIBE_TRACKS prefix
        let SessionEvent::PublishBlocked(blocked) = event else {
            panic!("expected PUBLISH_BLOCKED, got {event:?}");
        };
        assert_eq!(blocked.track_namespace_prefix, "live");
        assert_eq!(blocked.track_namespace, "live/room");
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
            .send(&messages::encode_publish_blocked(&["room".to_string()], "video").unwrap())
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
                    "live/room".into(),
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
            assert_eq!(blocked.track_namespace_prefix, "live", "{scheme}");
            assert_eq!(blocked.track_namespace, "live/room", "{scheme}");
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
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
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
            .publish_namespace("live/room".into())
            .await
            .unwrap();
        let announced = next_event(&client).await;

        // Assert
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(announced.track_namespace, "live/room");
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
            .send(&messages::encode_empty_request_ok().unwrap())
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

    /// Ends a SUBSCRIBE from the client with `end`, run by the server on the
    /// request stream before any response, and returns the SUBSCRIBE's
    /// result and both sessions.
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
                let empty_subscribe_ok = messages::frame(messages::SUBSCRIBE_OK, &[]).unwrap();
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
        let go_away = messages::encode_go_away(&messages::GoAwayMessage {
            new_session_uri: String::new(),
            request_id: None,
        })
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
        messages::encode_go_away(&messages::GoAwayMessage {
            new_session_uri: new_session_uri.to_string(),
            request_id: None,
        })
        .unwrap()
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

    /// §12.4 DEFAULT PUBLISHER PRIORITY.
    fn default_priority_property(priority: u64) -> KeyValuePair {
        KeyValuePair {
            key: 0x0E,
            value: VariantType::Even(priority),
        }
    }

    /// A SUBSCRIBE from `client` that `server` answers itself with a
    /// SUBSCRIBE_OK for `track_alias` carrying `track_properties`. Hold the
    /// returned handler: dropping it unanswered sends REQUEST_ERROR.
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
        parameters::put_parameters(&mut payload, &[]).unwrap();
        codec::put_key_value_pairs(&mut payload, track_properties).unwrap();
        stream
            .sender
            .send(&messages::frame(messages::SUBSCRIBE_OK, &payload).unwrap())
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

    /// A PUBLISH of track `ns/track` that `publisher` sends with
    /// `track_properties`; returns the stream its answer arrives on.
    async fn raw_publish(
        publisher: &crate::Session,
        track_alias: u64,
        track_properties: &[KeyValuePair],
    ) -> (StreamSender, MessageReceiver) {
        let connection = publisher.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let mut payload = BytesMut::new();
        codec::put_vi64(&mut payload, connection.control.take_request_id().await);
        codec::put_full_track_name(&mut payload, &["ns".to_string()], "track").unwrap();
        codec::put_vi64(&mut payload, track_alias);
        parameters::put_parameters(&mut payload, &[]).unwrap();
        codec::put_key_value_pairs(&mut payload, track_properties).unwrap();
        let sender = StreamSender::new(send_stream);
        sender
            .send(&messages::frame(messages::PUBLISH, &payload).unwrap())
            .await
            .unwrap();
        (sender, MessageReceiver::new(receive_stream, MessageDecoder))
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

    /// Track Properties moqt has no field for: Immutable Properties holding
    /// an application property, and an application property (§2.5).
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
        // Type 0x04 without its value; Immutable Properties (0x0B) of one
        // empty Immutable Properties.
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
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();
        for namespace in ["live/room", "live/hall"] {
            server
                .publisher()
                .publish_namespace(namespace.into())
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
                stream.kind == super::RequestStreamKind::SubscribeNamespace(vec!["live".into()])
            })
            .cloned()
            .unwrap();
        let go_away = messages::encode_go_away(&messages::GoAwayMessage {
            new_session_uri: String::new(),
            request_id: None,
        })
        .unwrap();

        // Act
        stream.sender.send(&go_away).await.unwrap();
        let mut withdrawn = Vec::new();
        for _ in 0..2 {
            let event = next_event(&client).await;
            let SessionEvent::PublishNamespaceDone(done) = event else {
                panic!("expected PUBLISH_NAMESPACE_DONE, got {event:?}");
            };
            withdrawn.push(done.track_namespace.to_string());
        }
        let later = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            client.receive_event(),
        )
        .await;

        // Assert
        withdrawn.sort();
        assert_eq!(withdrawn, ["live/hall", "live/room"]);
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
        parameters::put_parameters(&mut payload, parameters).unwrap();
        messages::frame(messages::REQUEST_UPDATE, &payload).unwrap()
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

    /// A SUBSCRIBE `client` sends on a stream it reads itself; returns the
    /// stream and the unanswered handler `server` receives.
    async fn raw_subscribe(
        client: &crate::Session,
        server: &crate::Session,
    ) -> (StreamSender, MessageReceiver, SubscribeHandler) {
        let connection = client.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let receiver = MessageReceiver::new(receive_stream, MessageDecoder);
        let subscribe = messages::encode_subscribe(&Subscribe {
            request_id: connection.control.take_request_id().await,
            track_namespace: vec!["ns".to_string()],
            track_name: "track".to_string(),
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: true,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
        })
        .unwrap();
        sender.send(&subscribe).await.unwrap();
        let SessionEvent::Subscribe(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE");
        };
        (sender, receiver, handler)
    }

    /// A SUBSCRIBE `client` sends on a stream it reads itself, answered by
    /// `server`; returns the stream after its SUBSCRIBE_OK.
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
        let done = messages::encode_publish_done(PublishDoneCode::TrackEnded, 0, "").unwrap();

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

    /// The raw stream of a PUBLISH, read past its PUBLISH_OK.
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
        let rejection =
            messages::encode_request_error(RequestErrorCode::InternalError, "no").unwrap();
        let done = messages::encode_publish_done(PublishDoneCode::UpdateFailed, 0, "").unwrap();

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
                .track_status("ns".into(), "track".into(), vec![])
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
                .track_status("ns".into(), "track".into(), vec![])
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
                    "ns".into(),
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
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-publish-rejected", "moqt").await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
                .publish("ns".into(), "track".into(), PublishOption::default())
                .await
        });
        let SessionEvent::Publish(handler) = next_event(&server).await else {
            panic!("expected PUBLISH");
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
    async fn a_rejected_publish_namespace_fails_with_its_code() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-rejected", "moqt").await;
        let publisher = client.publisher();
        let request =
            tokio::spawn(async move { publisher.publish_namespace("live/room".into()).await });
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
                publisher.publish("ns".into(), "track".into(), PublishOption::default()),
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
            .begin_publish_namespace("live/room".into())
            .await
            .unwrap();
        let SessionEvent::PublishNamespace(_handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

        // Act
        server
            .publisher()
            .publish_namespace_cancel(
                "live/room".into(),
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

    #[tokio::test]
    async fn the_peer_ending_a_publish_namespace_stream_cancels_the_namespace() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-namespace-stream-ended", "moqt").await;
        let pending = client
            .publisher()
            .begin_publish_namespace("live/room".into())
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
        assert_eq!(cancel.track_namespace(), "live/room");
    }

    #[tokio::test]
    async fn a_request_update_on_a_track_status_closes_the_session() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("draft18-track-status-update", "moqt").await;
        let connection = client.publisher().session.connection();
        let (send_stream, _receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let track_status = messages::encode_track_status(&Subscribe {
            request_id: connection.control.take_request_id().await,
            track_namespace: vec!["ns".to_string()],
            track_name: "track".to_string(),
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: true,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
        })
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

    /// A SUBSCRIBE_NAMESPACE for "live" that `client` sends on a stream it
    /// reads itself, or a SUBSCRIBE_TRACKS with `tracks`; returns the stream
    /// and the unanswered handler `server` receives.
    async fn raw_namespace_subscription_requested(
        client: &crate::Session,
        server: &crate::Session,
        tracks: bool,
    ) -> (StreamSender, MessageReceiver, SubscribeNamespaceHandler) {
        let connection = client.publisher().session.connection();
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let receiver = MessageReceiver::new(receive_stream, MessageDecoder);
        let request_id = connection.control.take_request_id().await;
        let prefix = vec!["live".to_string()];
        let request = if tracks {
            messages::encode_subscribe_tracks(&messages::SubscribeTracksMessage {
                request_id,
                track_namespace_prefix: prefix,
                authorization_tokens: vec![],
                forward: true,
                trace_context: None,
            })
        } else {
            messages::encode_subscribe_namespace(&crate::modules::moqt::control_plane::control_messages::messages::subscribe_namespace::SubscribeNamespace {
                request_id,
                track_namespace_prefix: prefix,
                authorization_token: vec![],
                trace_context: None,
            })
        };
        sender.send(&request.unwrap()).await.unwrap();
        let SessionEvent::SubscribeNameSpace(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        (sender, receiver, handler)
    }

    /// `raw_namespace_subscription_requested`, after `server` accepted it.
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
            .publish_namespace("live/room".into())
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
            Some(messages::Message::Namespace(vec!["room".to_string()]))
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
            .publish_namespace("live/room".into())
            .await
            .unwrap();

        // Act
        publisher
            .publish_namespace_done("live/room".into())
            .await
            .unwrap();
        handler.ok().await.unwrap();
        publisher
            .publish_namespace("live/hall".into())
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
            Some(messages::Message::Namespace(vec!["hall".to_string()]))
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
            .publish_namespace("live/room".into())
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

    /// Sends a REQUEST_UPDATE moving the subscription on `stream` to
    /// `prefix` and returns the handler `server` receives for it.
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
        let prefix = prefix.iter().map(|field| field.to_string()).collect();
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
            .publish_namespace("live/room/alice".into())
            .await
            .unwrap();
        let announced = within(receiver.receive()).await.unwrap();

        // Assert: §10.9.2 suffixes follow the updated prefix after the REQUEST_OK
        assert_eq!(handler.track_namespace_prefix(), "live");
        assert_eq!(handler.new_track_namespace_prefix(), "live/room");
        assert_eq!(handler.new_track_namespace_prefix_tuple(), ["live", "room"]);
        assert_eq!(handler.interest(), NamespaceInterest::Namespaces);
        assert!(
            matches!(answer, Some(messages::Message::RequestOk(_))),
            "{answer:?}"
        );
        assert_eq!(
            announced,
            Some(messages::Message::Namespace(vec!["alice".to_string()]))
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
                "live/room".into(),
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
                "live/room/alice".into(),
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
                    track_namespace_suffix: vec!["alice".to_string()],
                    track_name: "video".to_string(),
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
                "live/room/alice".into(),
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
        assert_eq!(unsubscribed.track_namespace_prefix, "live");
        assert_eq!(unsubscribed.interest, NamespaceInterest::Tracks);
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
            .publish_namespace("live/bob".into())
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
            .publish_namespace_done("live/bob".into())
            .await
            .unwrap();
        server
            .publisher()
            .publish_namespace("live/room/alice".into())
            .await
            .unwrap();
        let next = within(receiver.receive()).await.unwrap();

        // Assert: §10.9.2, a suffix of the new prefix cannot name "live/bob"
        assert_eq!(
            next,
            Some(messages::Message::Namespace(vec!["alice".to_string()]))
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
        assert_eq!(second.track_namespace_prefix(), "live/room");
        assert_eq!(second.new_track_namespace_prefix(), "live/hall");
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
        assert_eq!(unsubscribed.track_namespace_prefix, "live");
        assert_eq!(late, PrefixUpdateAnswer::Failed);
    }

    #[tokio::test]
    async fn a_publish_namespace_is_accepted() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("draft18-namespace", "moqt").await;
        let pending = client
            .publisher()
            .begin_publish_namespace("live/room".into())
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
        let mut receiver = MessageReceiver::new(receive_stream, MessageDecoder);
        let publish_namespace = messages::encode_publish_namespace(&PublishNamespace {
            request_id: connection.control.take_request_id().await,
            track_namespace: vec!["live".to_string()],
            authorization_token: vec![],
            trace_context: None,
        })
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
                            .track_status("ns".into(), "track".into(), vec![])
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
                .subscribe_namespace("live".into(), NamespaceInterest::Namespaces)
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
                .publish_namespace(format!("live/{index}"))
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

    mod properties {
        use std::collections::HashMap;

        use proptest::{collection::vec, prelude::*};

        use super::super::{AnnouncedNamespaces, ServedFetch};

        /// What a SUBSCRIBE_NAMESPACE stream hears or does, on one of three
        /// namespaces.
        #[derive(Debug, Clone, Copy)]
        enum NamespaceOp {
            Namespace(u8),
            NamespaceDone(u8),
            /// This side unsubscribes.
            End,
            /// The stream ends.
            WithdrawAll,
        }

        fn namespace_ops() -> impl Strategy<Value = Vec<NamespaceOp>> {
            let op = prop_oneof![
                3 => (0..3u8).prop_map(NamespaceOp::Namespace),
                2 => (0..3u8).prop_map(NamespaceOp::NamespaceDone),
                1 => Just(NamespaceOp::End),
                1 => Just(NamespaceOp::WithdrawAll),
            ];
            vec(op, 0..16)
        }

        proptest! {
            /// `AnnouncedNamespaces` raises events like a map of announced
            /// namespaces until the request ends; afterwards it raises none,
            /// and withdrawing them all raises a withdrawal for exactly the
            /// Request IDs `end` reported.
            #[test]
            fn after_the_end_only_the_reported_namespaces_are_withdrawn(ops in namespace_ops()) {
                // Arrange
                let announced = AnnouncedNamespaces::default();
                let mut model: HashMap<Vec<String>, u64> = HashMap::new();
                let (mut ended, mut next_request_id) = (false, 0);
                let mut reported: Option<Vec<u64>> = None;

                for op in ops {
                    let mut raised = Vec::new();

                    // Act
                    match op {
                        NamespaceOp::Namespace(n) => {
                            let namespace = vec![n.to_string()];
                            let accepted = announced.announce(namespace.clone(), || {
                                next_request_id += 1;
                                raised.push(next_request_id);
                                next_request_id
                            });
                            // Assert
                            prop_assert_eq!(accepted, !ended);
                            if !ended && !model.contains_key(&namespace) {
                                model.insert(namespace, next_request_id);
                            }
                        }
                        NamespaceOp::NamespaceDone(n) => {
                            let namespace = vec![n.to_string()];
                            let withdrawn = announced.withdraw(&namespace, |request_id| raised.push(request_id));
                            // Assert
                            let expected = (!ended).then(|| model.remove(&namespace));
                            prop_assert_eq!(withdrawn, expected.map(|id| id.is_some()));
                            prop_assert_eq!(&raised, &expected.flatten().into_iter().collect::<Vec<_>>());
                        }
                        NamespaceOp::End => {
                            let mut ids = announced.end();
                            ids.sort_unstable();
                            reported.get_or_insert(ids);
                            ended = true;
                        }
                        NamespaceOp::WithdrawAll => {
                            announced.withdraw_all(|_, request_id| raised.push(request_id));
                            raised.sort_unstable();
                            // Assert
                            let mut expected: Vec<u64> = model.drain().map(|(_, id)| id).collect();
                            expected.sort_unstable();
                            prop_assert_eq!(&raised, &expected);
                            if let Some(reported) = reported.take() {
                                prop_assert_eq!(&raised, &reported);
                            }
                            reported = Some(Vec::new());
                            ended = true;
                        }
                    }
                    // Assert: no announcement once ended
                    if ended {
                        prop_assert!(matches!(op, NamespaceOp::WithdrawAll) || raised.is_empty());
                    }
                }
            }
        }

        /// Steps of serving a FETCH; `Attach` carries a stand-in for the
        /// response stream.
        #[derive(Debug, Clone, Copy)]
        enum Op {
            Attach(u8),
            OkSent,
            ResponseEnded,
        }

        fn ops() -> impl Strategy<Value = Vec<Op>> {
            let op = prop_oneof![
                (0..4u8).prop_map(Op::Attach),
                Just(Op::OkSent),
                Just(Op::ResponseEnded),
            ];
            vec(op, 0..12)
        }

        proptest! {
            /// `ServedFetch` follows the flags it stands for: the FETCH ends
            /// exactly when FETCH_OK is sent and the response stream has
            /// ended, in either order and with repeats
            /// (`requestFinOnlyAfterResponse`), and the response stream to
            /// reset on cancel is the last one attached.
            #[test]
            fn ends_once_both_ok_and_response_are_done(ops in ops()) {
                // Arrange
                let mut fetch = Some(ServedFetch::<u8>::Open);
                let (mut ok_sent, mut response_ended, mut response) = (false, false, None);

                for op in ops {
                    let Some(current) = fetch.take() else {
                        break;
                    };

                    // Act
                    fetch = match op {
                        Op::Attach(stream) => {
                            response = Some(stream);
                            Some(current.attach(stream))
                        }
                        Op::OkSent => {
                            ok_sent = true;
                            current.ok_sent()
                        }
                        Op::ResponseEnded => {
                            response_ended = true;
                            current.response_ended()
                        }
                    };

                    // Assert
                    prop_assert_eq!(fetch.is_none(), ok_sent && response_ended);
                    if let Some(fetch) = &fetch {
                        prop_assert_eq!(fetch.response(), response.as_ref());
                    }
                }
            }
        }
    }
}
