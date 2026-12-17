use std::{
    collections::BTreeMap,
    fmt,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use bytes::BytesMut;
use futures::task::AtomicWaker;
use serde_json::Value;
use tokio::{
    io::ReadBuf,
    sync::{oneshot, watch},
};

use crate::{
    RequestFailure, Session, SessionEvent, TerminationErrorCode,
    modules::{
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::group_order::GroupOrder, subscribe::Subscribe,
                },
                enums::ResponseMessage,
                error_codes::RequestErrorCode,
            },
            domains::{
                connection::{Connection, LogicalId, SinkKind},
                pending_publish_namespace::PendingPublishNamespace,
                publisher::send_publish_namespace,
                session_context::PublishedNamespaceRecord,
            },
            names::{TrackName, TrackNamespace},
            version::{
                DraftPendingResponse, OutgoingRequest, PendingResponse, ReceivedResponse,
                draft18::{ControlChannel, RequestStream, cancelled, messages},
            },
        },
        test_support::{
            in_memory_draft18_sessions, in_memory_draft18_sessions_wrapping,
            model_traces::{Trace, action, boolean, map, nondet, tag, traces, uint, var},
            next_event, notify_datagram, subscribe_namespace_accepted, subscription, within,
        },
        transport::{
            application_protocol::NegotiatedProtocol,
            read_error::ReadError,
            transport_addresses::TransportAddresses,
            transport_connection::{
                BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery,
                TransportClose, TransportConnection,
            },
            transport_receive_stream::TransportReceiveStream,
            transport_send_stream::{TransportSendError, TransportSendStream},
            transport_stats::TransportStats,
        },
    },
    namespace::NamespaceInterest,
    object::ContentExists,
    subscribe::{FilterType, SubscribeHandler},
};

const SETTLED: Duration = Duration::from_millis(1);
const COVERED: &str = "covered";
const UNCOVERED: &str = "uncovered";
const REFUSAL: RequestErrorCode = RequestErrorCode::Unauthorized;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Peer {
    SubscribeOk,
    RequestError,
    Fin,
    Reset,
    Garbage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Half {
    Open,
    Fin,
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Caller {
    Waiting,
    Got,
    Installing,
    Accepted,
    Dropped,
    Done,
    Unsubscribed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    None,
    Accepted,
    Rejected,
    SessionClosed,
}

#[derive(Debug)]
struct ModelState {
    action: String,
    ns: Option<String>,
    local: Option<bool>,
    p: Option<Peer>,
    next_id: u64,
    /// The Request ID `send_publish_namespace` returned for each namespace.
    announces: BTreeMap<String, Option<u64>>,
    published: BTreeMap<u64, String>,
    entry: bool,
    half: Half,
    ends: usize,
    response_waiting: bool,
    caller: Caller,
    outcome: Outcome,
    sink: Option<SinkKind>,
    violation_close: bool,
}

/// Part A of the model.
struct Announcer {
    client: Session,
    _server: Session,
    connection: Arc<Connection>,
    first_request_id: u64,
    sent: BTreeMap<String, (TrackNamespace, PendingPublishNamespace)>,
}

impl Announcer {
    async fn new() -> Self {
        let (client, server) = in_memory_draft18_sessions().await;
        subscribe_namespace_accepted(&server, &client, &[COVERED], NamespaceInterest::Namespaces)
            .await;
        let connection = client.context().connection();
        let first_request_id = next_request_id(&connection);
        Self {
            client,
            _server: server,
            connection,
            first_request_id,
            sent: BTreeMap::new(),
        }
    }

    fn wire_id(&self, model_id: u64) -> u64 {
        self.first_request_id + 2 * model_id
    }

    async fn send(&mut self, ns: &str, local: bool) {
        let prefix = if local { COVERED } else { UNCOVERED };
        let namespace = TrackNamespace::from([prefix, ns]);
        let pending = within(send_publish_namespace(
            &self.connection,
            namespace.clone(),
            OutgoingRequest::PublishNamespace,
        ))
        .await
        .expect("the PUBLISH_NAMESPACE is sent");
        self.sent.insert(ns.to_owned(), (namespace, pending));
    }

    fn record(&mut self, ns: &str) {
        let (namespace, pending) = self.sent.get_mut(ns).expect("sent before it is recorded");
        let request_id = self.connection.logical_request_id(pending.request_id);
        pending.recorded(PublishedNamespaceRecord::insert(
            self.client.context(),
            None,
            request_id,
            namespace.clone(),
        ));
    }

    fn check(&self, model: &ModelState) {
        assert_eq!(
            next_request_id(&self.connection),
            self.wire_id(model.next_id),
            "next Request ID"
        );
        for (ns, id) in &model.announces {
            let sent = self.sent.get(ns).map(|(_, pending)| pending.request_id);
            assert_eq!(sent, id.map(|id| self.wire_id(id)), "Request ID of {ns}");
        }
        let expected: BTreeMap<LogicalId, TrackNamespace> = model
            .published
            .iter()
            .map(|(id, ns)| {
                let request_id = self.connection.logical_request_id(self.wire_id(*id));
                (request_id, self.sent[ns].0.clone())
            })
            .collect();
        assert_eq!(
            self.client.context().published_namespaces(),
            expected,
            "published namespaces"
        );
    }
}

fn next_request_id(connection: &Connection) -> u64 {
    *ControlChannel::of(connection)
        .next_request_id
        .try_lock()
        .expect("no Request ID is reserved between steps")
}

type Registering = Pin<Box<dyn Future<Output = Result<LogicalId, TerminationErrorCode>>>>;

enum Hold {
    Pending(PendingResponse),
    Received(ReceivedResponse),
    Registering {
        registering: Registering,
        release: oneshot::Sender<()>,
    },
    Nothing,
}

/// Part B of the model.
struct Subscribing {
    client: Session,
    _server: Session,
    connection: Arc<Connection>,
    request_id: u64,
    track_alias: u64,
    peer: SubscribeHandler,
    peer_stream: RequestStream,
    task_ended: watch::Receiver<bool>,
    stream: Arc<RecordedStream>,
    hold: Hold,
    caller: Caller,
    outcome: Outcome,
}

impl Subscribing {
    async fn new() -> Self {
        let stream = Arc::new(RecordedStream::default());
        let recorded = stream.clone();
        let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
            Box::new(RecordingTransport {
                inner,
                stream: recorded,
            })
        })
        .await;
        let connection = client.context().connection();
        stream.armed.store(true, Ordering::SeqCst);
        let reservation = within(connection.reserve_request_id()).await.unwrap();
        let request_id = reservation.request_id();
        let request = OutgoingRequest::Subscribe(Subscribe {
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
        });
        let pending = within(connection.send_request(reservation, request))
            .await
            .expect("the SUBSCRIBE is sent");
        let SessionEvent::Subscribe(peer) = next_event(&server).await else {
            panic!("expected the SUBSCRIBE at the peer");
        };
        let peer_stream = ControlChannel::of(&server.context().connection())
            .requests()
            .incoming[&peer.request_id()]
            .clone();
        let task_ended = ControlChannel::of(&connection).requests().outgoing[&request_id]
            .peer_ended
            .subscribe();
        let track_alias = peer.allocate_track_alias();
        settle().await;
        Self {
            client,
            _server: server,
            connection,
            request_id,
            track_alias,
            peer,
            peer_stream,
            task_ended,
            stream,
            hold: Hold::Pending(pending),
            caller: Caller::Waiting,
            outcome: Outcome::None,
        }
    }

    /// Failures are ignored: once this side cancelled the request, the peer
    /// may have ended its half already.
    async fn peer_responds(&self, peer: Peer) {
        let sender = &self.peer_stream.sender;
        match peer {
            Peer::SubscribeOk => {
                let _ = self
                    .peer
                    .ok_with_track_alias(self.track_alias, 0, ContentExists::False)
                    .await;
            }
            Peer::RequestError => {
                let _ = self.peer.error(REFUSAL, "refused".into()).await;
            }
            Peer::Fin => {
                let _ = sender.close().await;
            }
            Peer::Reset => {
                let _ = sender.reset(cancelled()).await;
            }
            Peer::Garbage => {
                let undecodable = messages::frame(messages::SUBSCRIBE_OK, &[]).unwrap();
                let _ = sender.send(&undecodable).await;
            }
        }
    }

    async fn caller_receives(&mut self) {
        let Hold::Pending(pending) = std::mem::replace(&mut self.hold, Hold::Nothing) else {
            panic!("callerReceive holds PendingResponse");
        };
        match within(pending.response()).await {
            Ok(received) => match received.message() {
                ResponseMessage::SubscribeOk(_) => {
                    self.hold = Hold::Received(received);
                    self.caller = Caller::Got;
                }
                ResponseMessage::SubscribeError(_) => {
                    received.accept();
                    self.caller = Caller::Done;
                    self.outcome = Outcome::Rejected;
                }
                other => panic!("unexpected response {other:?}"),
            },
            Err(RequestFailure::SessionClosed(_)) => {
                self.caller = Caller::Done;
                self.outcome = Outcome::SessionClosed;
            }
            Err(error) => panic!("unexpected failure {error:?}"),
        }
    }

    fn caller_drops(&mut self) {
        match std::mem::replace(&mut self.hold, Hold::Nothing) {
            Hold::Pending(pending) => drop(pending),
            Hold::Received(received) => drop(received),
            Hold::Registering {
                registering,
                release,
            } => {
                drop(registering);
                drop(release);
            }
            Hold::Nothing => panic!("callerDrop needs something to drop"),
        }
        self.caller = Caller::Dropped;
    }

    async fn caller_installs(&mut self) {
        let Hold::Received(received) = std::mem::replace(&mut self.hold, Hold::Nothing) else {
            panic!("callerInstall holds ReceivedResponse");
        };
        let context = self.client.context().clone();
        let (release, released) = oneshot::channel::<()>();
        let (held_sender, held) = oneshot::channel();
        let holder = context.clone();
        tokio::spawn(async move {
            let _receiver_map = holder.receiver_map.lock().await;
            let _ = held_sender.send(());
            let _ = released.await;
        });
        within(held).await.unwrap();
        let connection = self.connection.clone();
        let (request_id, track_alias) = (self.request_id, self.track_alias);
        let mut registering: Registering = Box::pin(async move {
            let registered = context
                .register_data_receiver(&connection, request_id, track_alias)
                .await;
            received.accept();
            registered
        });
        assert!(
            futures::poll!(registering.as_mut()).is_pending(),
            "register_data_receiver waits for receiver_map"
        );
        self.hold = Hold::Registering {
            registering,
            release,
        };
        self.caller = Caller::Installing;
    }

    async fn caller_accepts(&mut self) {
        let Hold::Registering {
            registering,
            release,
        } = std::mem::replace(&mut self.hold, Hold::Nothing)
        else {
            panic!("callerAccept is inside register_data_receiver");
        };
        drop(release);
        within(registering)
            .await
            .expect("the receiver is registered");
        self.caller = Caller::Accepted;
        self.outcome = Outcome::Accepted;
    }

    async fn app_unsubscribes(&mut self) {
        let request_id = self.connection.logical_request_id(self.request_id).get();
        within(
            self.client
                .subscriber()
                .unsubscribe(&subscription(request_id, self.track_alias)),
        )
        .await
        .expect("UNSUBSCRIBE");
        self.caller = Caller::Unsubscribed;
    }

    async fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "peerRespond" => {
                self.peer_responds(after.p.expect("peerRespond picks p"))
                    .await
            }
            "peerObject" => {
                notify_datagram(self.client.context(), self.track_alias).await;
            }
            "taskReads" => self.stream.open(),
            "taskStopped" => assert!(
                *self.task_ended.borrow(),
                "the cancel stopped the task before it read"
            ),
            "callerReceive" => self.caller_receives().await,
            "callerDrop" => self.caller_drops(),
            "callerInstall" => self.caller_installs().await,
            "callerAccept" => self.caller_accepts().await,
            "appUnsubscribe" => self.app_unsubscribes().await,
            "peerEnds" => {
                let _ = self.peer_stream.sender.close().await;
            }
            other => panic!("unknown action {other}"),
        }
    }

    fn check(&self, model: &ModelState) {
        let entry = ControlChannel::of(&self.connection)
            .requests()
            .outgoing
            .contains_key(&self.request_id);
        assert_eq!(entry, model.entry, "outgoing entry");
        let ends = self.stream.ends.lock().unwrap().clone();
        assert_eq!(ends.len(), model.ends, "ends of this side's half");
        assert_eq!(
            ends.first().copied().unwrap_or(Half::Open),
            model.half,
            "this side's half"
        );
        assert_eq!(self.caller, model.caller, "caller");
        assert_eq!(self.outcome, model.outcome, "outcome");
        if let Hold::Pending(PendingResponse {
            draft: DraftPendingResponse::Draft18(pending),
            ..
        }) = &self.hold
        {
            assert_eq!(
                !pending.receiver.is_empty(),
                model.response_waiting,
                "a response waits for the caller"
            );
        }
        match self.connection.object_sinks.try_lock() {
            Ok(sinks) => assert_eq!(sinks.kind(self.track_alias), model.sink, "sink"),
            Err(_) => assert!(
                model.caller == Caller::Installing && model.sink == Some(SinkKind::Receiver),
                "only register_data_receiver holds the sinks across steps"
            ),
        }
        assert_eq!(
            self.connection.closed_locally(),
            model.violation_close,
            "closed for a protocol violation"
        );
    }
}

/// Records how the first request stream opened after `armed` ends, and holds
/// what arrives on it until `open`.
#[derive(Debug, Default)]
struct RecordedStream {
    armed: AtomicBool,
    ends: Mutex<Vec<Half>>,
    opened: AtomicBool,
    reader: AtomicWaker,
}

impl RecordedStream {
    fn open(&self) {
        self.opened.store(true, Ordering::SeqCst);
        self.reader.wake();
    }

    fn end(&self, half: Half) {
        self.ends.lock().unwrap().push(half);
    }
}

#[derive(Debug)]
struct RecordingTransport {
    inner: BoxedConnection,
    stream: Arc<RecordedStream>,
}

#[async_trait]
impl TransportConnection for RecordingTransport {
    async fn closed(&self) -> TransportClose {
        self.inner.closed().await
    }

    fn close(&self, code: u32, reason: &str) {
        self.inner.close(code, reason);
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.open_bi().await?;
        if !self.stream.armed.swap(false, Ordering::SeqCst) {
            return Ok((send, receive));
        }
        Ok((
            Box::new(RecordedSend {
                inner: send,
                stream: self.stream.clone(),
            }),
            Box::new(HeldReceive {
                inner: receive,
                stream: self.stream.clone(),
            }),
        ))
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        self.inner.try_open_bi().await
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner.accept_bi().await
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        self.inner.open_uni().await
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        self.inner.accept_uni().await
    }

    fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
        self.inner.send_datagram(bytes)
    }

    async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
        self.inner.receive_datagram().await
    }

    fn stats(&self) -> TransportStats {
        self.inner.stats()
    }

    fn addresses(&self) -> TransportAddresses {
        self.inner.addresses()
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        self.inner.negotiated_protocol()
    }
}

struct RecordedSend {
    inner: BoxedSendStream,
    stream: Arc<RecordedStream>,
}

impl fmt::Debug for RecordedSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordedSend").finish_non_exhaustive()
    }
}

#[async_trait]
impl TransportSendStream for RecordedSend {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.inner.send(buffer).await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        self.stream.end(Half::Fin);
        self.inner.close()
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        self.stream.end(Half::Reset);
        self.inner.reset(error_code).await
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        self.inner.set_priority(priority)
    }

    fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
        self.inner.poll_stopped(cx)
    }

    fn is_stopped(&mut self) -> bool {
        self.inner.is_stopped()
    }
}

#[derive(Debug)]
struct HeldReceive {
    inner: BoxedReceiveStream,
    stream: Arc<RecordedStream>,
}

impl TransportReceiveStream for HeldReceive {
    fn poll_read<'a, 'b>(
        &mut self,
        cx: &mut Context<'a>,
        buf: &mut ReadBuf<'b>,
    ) -> Poll<Result<(), ReadError>> {
        if !self.stream.opened.load(Ordering::SeqCst) {
            self.stream.reader.register(cx.waker());
            if !self.stream.opened.load(Ordering::SeqCst) {
                return Poll::Pending;
            }
        }
        self.inner.poll_read(cx, buf)
    }

    fn stop(&mut self, error_code: u64) {
        self.inner.stop(error_code);
    }
}

async fn settle() {
    tokio::time::sleep(SETTLED).await;
}

fn announce(value: &Value) -> Option<u64> {
    match tag(value) {
        "NIdle" => None,
        "NSent" | "NRecorded" => Some(uint(&value["value"])),
        other => panic!("unknown Announce {other}"),
    }
}

fn peer(value: &Value) -> Peer {
    match tag(value) {
        "POk" => Peer::SubscribeOk,
        "PError" => Peer::RequestError,
        "PFinNoResponse" => Peer::Fin,
        "PResetNoResponse" => Peer::Reset,
        "PGarbage" => Peer::Garbage,
        other => panic!("unknown Peer {other}"),
    }
}

fn half(value: &Value) -> Half {
    match tag(value) {
        "HOpen" => Half::Open,
        "HFin" => Half::Fin,
        "HReset" => Half::Reset,
        other => panic!("unknown Half {other}"),
    }
}

fn caller(value: &Value) -> Caller {
    match tag(value) {
        "CWaiting" => Caller::Waiting,
        "CGot" => Caller::Got,
        "CInstalling" => Caller::Installing,
        "CAccepted" => Caller::Accepted,
        "CDropped" => Caller::Dropped,
        "CDone" => Caller::Done,
        "CUnsubscribed" => Caller::Unsubscribed,
        other => panic!("unknown Caller {other}"),
    }
}

fn outcome(value: &Value) -> Outcome {
    match tag(value) {
        "ONone" => Outcome::None,
        "OOk" => Outcome::Accepted,
        "ORejected" => Outcome::Rejected,
        "OSessionClosed" => Outcome::SessionClosed,
        other => panic!("unknown Outcome {other}"),
    }
}

fn sink(value: &Value) -> Option<SinkKind> {
    match tag(value) {
        "SinkNone" => None,
        "SinkBuffer" => Some(SinkKind::Buffer),
        "SinkReceiver" => Some(SinkKind::Receiver),
        "SinkCancelled" => Some(SinkKind::Cancelled),
        other => panic!("unknown Sink {other}"),
    }
}

fn name(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    ModelState {
        action: action(state).to_owned(),
        ns: nondet(state, "ns").map(name),
        local: nondet(state, "local").map(boolean),
        p: nondet(state, "p").map(peer),
        next_id: uint(&s["nextId"]),
        announces: map(&s["announces"])
            .map(|(ns, value)| (name(ns), announce(value)))
            .collect(),
        published: map(&s["published"])
            .map(|(id, ns)| (uint(id), name(ns)))
            .collect(),
        entry: boolean(&s["entry"]),
        half: half(&s["half"]),
        ends: usize::try_from(uint(&s["ends"])).unwrap(),
        response_waiting: matches!(tag(&s["slot"]), "SlotOk" | "SlotError"),
        caller: caller(&s["caller"]),
        outcome: outcome(&s["outcome"]),
        sink: sink(&s["sink"]),
        violation_close: boolean(&s["violationClose"]),
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut announcer = Announcer::new().await;
    let mut subscribing = Subscribing::new().await;
    announcer.check(&states[0]);
    subscribing.check(&states[0]);
    for (step, after) in states.iter().enumerate().skip(1) {
        eprintln!("{} step {step}: {}", trace.path.display(), after.action);
        match after.action.as_str() {
            "announceSend" => {
                let ns = after.ns.as_deref().expect("announceSend picks ns");
                announcer
                    .send(ns, after.local.expect("announceSend picks local"))
                    .await;
            }
            "announceRecord" => {
                announcer.record(after.ns.as_deref().expect("announceRecord picks ns"))
            }
            _ => subscribing.step(after).await,
        }
        settle().await;
        announcer.check(after);
        subscribing.check(after);
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
