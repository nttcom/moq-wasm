//! Replays `docs/architecture/moqt/models/fetch_data_receiver.qnt`.
//!
//! A real in-memory client session sends a FETCH and accepts its receiver.
//! The client transport hands the session scripted fetch streams with the
//! exact bytes of the model's actions, so the decoder's own errors and
//! positions are observed. Each connection's outgoing request stream records
//! whether it ends with FIN or a reset.

use std::{
    collections::VecDeque,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use serde_json::Value;
use tokio::{
    io::ReadBuf,
    sync::{Mutex as AsyncMutex, mpsc},
    task::JoinHandle,
};
use tracing::Span;

use super::*;
use crate::{
    RequestErrorCode, Session, SessionEvent, TrackName, TrackNamespace,
    fetch::{FetchOption, FetchParams},
    modules::{
        moqt::{
            domains::{
                connection::{Connection, Lineage},
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver, SessionEventSender},
            },
            runtime::tasks::connection_tasks::ConnectionTasks,
            version::{ControlReceiver, FetchEncoder, Version},
        },
        test_support::{
            HANDSHAKE_TIMEOUT, SETTLED, connect_in_memory, in_memory_transports,
            model_traces::{Trace, action, boolean, int, nondet, traces, uint, var},
            settle, within,
        },
        transport::{
            read_error::ReadError,
            transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
            transport_receive_stream::TransportReceiveStream,
            transport_send_stream::{TransportSendError, TransportSendStream},
        },
    },
    object::{
        ExtensionHeaders, ForwardingPreference, Location, MalformedTrackError, Object,
        ObjectStatus, StreamReceiveError,
    },
};

use crate::modules::test_support::connection_wrapper::ConnectionWrapper;

const TRACK_NAMESPACE: [&str; 1] = ["ns"];
const TRACK_NAME: &str = "track";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedEnd {
    Close,
    Reset(u64),
}

#[derive(Debug)]
struct ScriptedReadState {
    events: VecDeque<ReadEvent>,
    eof: bool,
    waker: Option<Waker>,
    bytes_read: usize,
    header_len: usize,
    body_polled: bool,
}

#[derive(Debug)]
enum ReadEvent {
    Bytes(Vec<u8>),
    End,
    Error(ReadError),
}

#[derive(Debug, Clone)]
struct ScriptedStreamState {
    state: Arc<Mutex<ScriptedReadState>>,
}

impl ScriptedStreamState {
    fn new(header: Vec<u8>) -> Self {
        let header_len = header.len();
        Self {
            state: Arc::new(Mutex::new(ScriptedReadState {
                events: VecDeque::from([ReadEvent::Bytes(header)]),
                eof: false,
                waker: None,
                bytes_read: 0,
                header_len,
                body_polled: false,
            })),
        }
    }

    fn push(&self, event: ReadEvent) {
        let mut state = self.state.lock().unwrap();
        state.events.push_back(event);
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn push_bytes(&self, bytes: Vec<u8>) {
        self.push(ReadEvent::Bytes(bytes));
    }

    fn push_error(&self, error: ReadError) {
        self.push(ReadEvent::Error(error));
    }

    fn push_end(&self) {
        self.push(ReadEvent::End);
    }

    fn body_polled(&self) -> bool {
        self.state.lock().unwrap().body_polled
    }

    fn stream(&self) -> BoxedReceiveStream {
        Box::new(ScriptedReceiveStream {
            state: self.state.clone(),
        })
    }
}

#[derive(Debug)]
struct ScriptedReceiveStream {
    state: Arc<Mutex<ScriptedReadState>>,
}

impl TransportReceiveStream for ScriptedReceiveStream {
    fn poll_read<'a, 'b>(
        &mut self,
        cx: &mut Context<'a>,
        buf: &mut ReadBuf<'b>,
    ) -> Poll<Result<(), ReadError>> {
        let mut state = self.state.lock().unwrap();
        let Some(event) = state.events.pop_front() else {
            if state.eof {
                return Poll::Ready(Ok(()));
            }
            if state.bytes_read >= state.header_len {
                state.body_polled = true;
            }
            state.waker = Some(cx.waker().clone());
            return Poll::Pending;
        };
        match event {
            ReadEvent::Bytes(bytes) => {
                let n = bytes.len().min(buf.remaining());
                buf.put_slice(&bytes[..n]);
                state.bytes_read += n;
                if n < bytes.len() {
                    state
                        .events
                        .push_front(ReadEvent::Bytes(bytes[n..].to_vec()));
                }
                Poll::Ready(Ok(()))
            }
            ReadEvent::End => {
                state.eof = true;
                Poll::Ready(Ok(()))
            }
            ReadEvent::Error(error) => Poll::Ready(Err(error)),
        }
    }

    fn stop(&mut self, _error_code: u64) {}
}

struct RecordingSendStream {
    inner: BoxedSendStream,
    ends: Arc<Mutex<Vec<RecordedEnd>>>,
}

impl fmt::Debug for RecordingSendStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordingSendStream")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl TransportSendStream for RecordingSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.inner.send(buffer).await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        self.ends.lock().unwrap().push(RecordedEnd::Close);
        self.inner.close()
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        self.ends
            .lock()
            .unwrap()
            .push(RecordedEnd::Reset(error_code));
        self.inner.reset(error_code).await
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        self.inner.set_priority(priority)
    }

    fn poll_stopped<'a>(&mut self, cx: &mut Context<'a>) -> Poll<Option<u64>> {
        self.inner.poll_stopped(cx)
    }

    fn is_stopped(&mut self) -> bool {
        self.inner.is_stopped()
    }
}

struct ScriptedTransport {
    inner: BoxedConnection,
    accepts: AsyncMutex<mpsc::UnboundedReceiver<BoxedReceiveStream>>,
    ends: Arc<Mutex<Vec<RecordedEnd>>>,
    scripted: Arc<AtomicBool>,
}

impl fmt::Debug for ScriptedTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptedTransport").finish_non_exhaustive()
    }
}

#[async_trait]
impl ConnectionWrapper for ScriptedTransport {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        if !self.scripted.load(Ordering::SeqCst) {
            return self.inner.accept_uni().await;
        }
        let mut accepts = self.accepts.lock().await;
        accepts
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("scripted accept_uni closed"))
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.open_bi().await?;
        Ok((
            Box::new(RecordingSendStream {
                inner: send,
                ends: self.ends.clone(),
            }),
            receive,
        ))
    }
}

#[derive(Debug, Clone, Copy)]
struct FetchPlan {
    ok: bool,
}

#[derive(Debug, Clone)]
struct ObservedFetch {
    generation: u64,
    start: Location,
    end: Location,
}

struct ConnectionFixture {
    version: Version,
    generation: u64,
    connection: Option<Arc<Connection>>,
    plan: Arc<Mutex<FetchPlan>>,
    fetches: Arc<Mutex<Vec<ObservedFetch>>>,
    delivered: Arc<Mutex<Option<ScriptedStreamState>>>,
    ends: Arc<Mutex<Vec<RecordedEnd>>>,
    _server_task: JoinHandle<()>,
}

async fn create_connection(
    version: Version,
    generation: u64,
    lineage: Lineage,
    event_sender: SessionEventSender,
) -> (Connection, ControlReceiver, ConnectionFixture) {
    let (client, server) = in_memory_transports(version, |source| source).await;
    let (accept_tx, accept_rx) = mpsc::unbounded_channel();
    let ends = Arc::new(Mutex::new(Vec::new()));
    let scripted = Arc::new(AtomicBool::new(false));
    let transport: BoxedConnection = Box::new(ScriptedTransport {
        inner: client,
        accepts: AsyncMutex::new(accept_rx),
        ends: ends.clone(),
        scripted: scripted.clone(),
    });
    let plan = Arc::new(Mutex::new(FetchPlan { ok: true }));
    let fetches = Arc::new(Mutex::new(Vec::new()));
    let delivered = Arc::new(Mutex::new(None));
    let ((control, control_receiver), server_session) =
        within(connect_in_memory(&transport, server, version)).await;
    scripted.store(true, Ordering::SeqCst);
    let connection = Connection::new(transport, control, false, lineage, event_sender);
    let server_plan = plan.clone();
    let server_fetches = fetches.clone();
    let server_delivered = delivered.clone();
    let server_task = tokio::spawn(async move {
        loop {
            let Ok(event) = server_session.receive_event().await else {
                break;
            };
            let SessionEvent::Fetch(handler) = event else {
                continue;
            };
            let FetchParams::Standalone {
                start_location,
                end_location,
                ..
            } = handler.fetch.fetch_params
            else {
                panic!("the model's FETCH is standalone");
            };
            let ok = server_plan.lock().unwrap().ok;
            server_fetches.lock().unwrap().push(ObservedFetch {
                generation,
                start: start_location,
                end: end_location,
            });
            if ok {
                let header = version.encode_fetch_header(0).unwrap().to_vec();
                let state = ScriptedStreamState::new(header);
                *server_delivered.lock().unwrap() = Some(state.clone());
                accept_tx
                    .send(state.stream())
                    .expect("the scripted stream channel");
                let _ = handler.ok(false, end_location).await;
            } else {
                let _ = handler
                    .error(RequestErrorCode::InternalError, "refused".to_string())
                    .await;
            }
        }
    });
    (
        connection,
        control_receiver,
        ConnectionFixture {
            version,
            generation,
            connection: None,
            plan,
            fetches,
            delivered,
            ends,
            _server_task: server_task,
        },
    )
}

fn scenario(index: i64) -> (i64, i64, i64, i64) {
    match index {
        0 => (0, 0, 1, 2),
        1 => (1, 2, 1, 2),
        2 => (2, 0, 1, 0),
        3 => (1, 0, 1, 0),
        other => panic!("unknown scenario {other}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelResume {
    start_g: i64,
    start_o: i64,
    prev_arrival: i64,
    generation: i64,
    failed: bool,
    last_g: i64,
    last_o: i64,
    returned_count: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct ModelState {
    action: String,
    phase: String,
    carry: bool,
    has_request_end: bool,
    session_gen: i64,
    arrival_gen: i64,
    ledger: bool,
    request_end: String,
    dropped: bool,
    range_g: i64,
    range_o: i64,
    end_g: i64,
    end_o: i64,
    rem_g: i64,
    rem_o: i64,
    last_g: i64,
    last_o: i64,
    returned_count: i64,
    in_g: i64,
    in_o: i64,
    in_count: i64,
    resume_log: Vec<ModelResume>,
    resumable_closed: bool,
}

fn model_state(state: &Value) -> ModelState {
    let resume_log = var(state, "resumeLog")
        .as_array()
        .expect("the resume log")
        .iter()
        .map(|entry| ModelResume {
            start_g: int(&entry["startG"]),
            start_o: int(&entry["startO"]),
            prev_arrival: int(&entry["prevArrival"]),
            generation: int(&entry["gen"]),
            failed: boolean(&entry["failed"]),
            last_g: int(&entry["lastG"]),
            last_o: int(&entry["lastO"]),
            returned_count: int(&entry["returnedCount"]),
        })
        .collect();
    ModelState {
        action: action(state).to_owned(),
        phase: var(state, "phase").as_str().unwrap().to_owned(),
        carry: boolean(var(state, "carry")),
        has_request_end: boolean(var(state, "hasRequestEnd")),
        session_gen: int(var(state, "sessionGen")),
        arrival_gen: int(var(state, "arrivalGen")),
        ledger: boolean(var(state, "ledger")),
        request_end: var(state, "requestEnd").as_str().unwrap().to_owned(),
        dropped: boolean(var(state, "dropped")),
        range_g: int(var(state, "rangeG")),
        range_o: int(var(state, "rangeO")),
        end_g: int(var(state, "endG")),
        end_o: int(var(state, "endO")),
        rem_g: int(var(state, "remG")),
        rem_o: int(var(state, "remO")),
        last_g: int(var(state, "lastG")),
        last_o: int(var(state, "lastO")),
        returned_count: int(var(state, "returnedCount")),
        in_g: int(var(state, "inG")),
        in_o: int(var(state, "inO")),
        in_count: int(var(state, "inCount")),
        resume_log,
        resumable_closed: boolean(var(state, "resumableClosed")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedState {
    phase: String,
    carry: bool,
    has_request_end: bool,
    session_gen: i64,
    arrival_gen: i64,
    ledger: bool,
    request_end: String,
    dropped: bool,
    range_g: i64,
    range_o: i64,
    end_g: i64,
    end_o: i64,
    rem_g: i64,
    rem_o: i64,
    last_g: i64,
    last_o: i64,
    returned_count: i64,
    in_g: i64,
    in_o: i64,
    in_count: i64,
    resume_log: Vec<ModelResume>,
    resumable_closed: bool,
}

impl ObservedState {
    fn matches_model(&self, model: &ModelState) -> bool {
        self.phase == model.phase
            && self.carry == model.carry
            && self.has_request_end == model.has_request_end
            && self.session_gen == model.session_gen
            && self.arrival_gen == model.arrival_gen
            && self.ledger == model.ledger
            && self.request_end == model.request_end
            && self.dropped == model.dropped
            && self.range_g == model.range_g
            && self.range_o == model.range_o
            && self.end_g == model.end_g
            && self.end_o == model.end_o
            && self.rem_g == model.rem_g
            && self.rem_o == model.rem_o
            && self.last_g == model.last_g
            && self.last_o == model.last_o
            && self.returned_count == model.returned_count
            && self.in_g == model.in_g
            && self.in_o == model.in_o
            && self.in_count == model.in_count
            && self.resume_log == model.resume_log
            && self.resumable_closed == model.resumable_closed
    }
}

fn loc_g(location: Option<Location>) -> i64 {
    location.map_or(-1, |location| i64::try_from(location.group_id).unwrap())
}

fn loc_o(location: Option<Location>) -> i64 {
    location.map_or(-1, |location| i64::try_from(location.object_id).unwrap())
}

struct Driver {
    session: Option<Session>,
    context: Option<Arc<SessionContext>>,
    connections: Vec<ConnectionFixture>,
    current_connection: usize,
    base_lineage: Option<Lineage>,
    _connection_tasks: Vec<ConnectionTasks>,
    _event_receivers: Vec<SessionEventReceiver>,

    receiver: Option<FetchDataReceiver>,
    encoder: Option<FetchEncoder>,
    current_stream: Option<ScriptedStreamState>,

    phase: String,
    request_end: String,
    pending_connection: Option<usize>,
    dropped: bool,
    range: Option<Location>,
    end: Option<Location>,
    last: Option<Location>,
    returned_count: u64,
    in_location: Option<Location>,
    in_count: u64,
    resume_log: Vec<ModelResume>,
    resumable_closed: bool,

    last_carry: bool,
    last_has_request_end: bool,
    last_arrival: u64,
    last_ledger: bool,
    last_rem: Location,
}

impl Driver {
    fn new() -> Self {
        Self {
            session: None,
            context: None,
            connections: Vec::new(),
            current_connection: 0,
            base_lineage: None,
            _connection_tasks: Vec::new(),
            _event_receivers: Vec::new(),
            receiver: None,
            encoder: None,
            current_stream: None,
            phase: "unconfigured".to_owned(),
            request_end: "none".to_owned(),
            pending_connection: None,
            dropped: false,
            range: None,
            end: None,
            last: None,
            returned_count: 0,
            in_location: None,
            in_count: 0,
            resume_log: Vec::new(),
            resumable_closed: false,
            last_carry: false,
            last_has_request_end: false,
            last_arrival: 0,
            last_ledger: false,
            last_rem: Location {
                group_id: 0,
                object_id: 0,
            },
        }
    }

    fn session_context(&self) -> &Arc<SessionContext> {
        self.context.as_ref().expect("a configured session")
    }

    fn observe(&self) -> ObservedState {
        let (carry, has_request_end, arrival_gen, ledger, rem) = match &self.receiver {
            Some(receiver) => {
                let carry = receiver.carry.is_some();
                let rem = match &receiver.carry {
                    Some(carry) => carry.remainder.start,
                    None => self.range.unwrap_or(Location {
                        group_id: 0,
                        object_id: 0,
                    }),
                };
                (
                    carry,
                    receiver.version() == Version::Draft18,
                    i64::try_from(receiver.arrival_generation).unwrap(),
                    receiver.ledger.is_some(),
                    rem,
                )
            }
            None => (
                self.last_carry,
                self.last_has_request_end,
                i64::try_from(self.last_arrival).unwrap(),
                self.last_ledger,
                self.last_rem,
            ),
        };
        let session_gen = self.session.as_ref().map_or(0, |session| {
            i64::try_from(session.context().connection().generation).unwrap()
        });
        ObservedState {
            phase: self.phase.clone(),
            carry,
            has_request_end,
            session_gen,
            arrival_gen,
            ledger,
            request_end: self.request_end.clone(),
            dropped: self.dropped,
            range_g: self
                .range
                .map_or(0, |location| i64::try_from(location.group_id).unwrap()),
            range_o: self
                .range
                .map_or(0, |location| i64::try_from(location.object_id).unwrap()),
            end_g: self
                .end
                .map_or(0, |location| i64::try_from(location.group_id).unwrap()),
            end_o: self
                .end
                .map_or(0, |location| i64::try_from(location.object_id).unwrap()),
            rem_g: i64::try_from(rem.group_id).unwrap(),
            rem_o: i64::try_from(rem.object_id).unwrap(),
            last_g: loc_g(self.last),
            last_o: loc_o(self.last),
            returned_count: i64::try_from(self.returned_count).unwrap(),
            in_g: loc_g(self.in_location),
            in_o: loc_o(self.in_location),
            in_count: i64::try_from(self.in_count).unwrap(),
            resume_log: self.resume_log.clone(),
            resumable_closed: self.resumable_closed,
        }
    }

    fn push_bytes(&self, bytes: Vec<u8>) {
        self.current_stream
            .as_ref()
            .expect("a current reader stream")
            .push_bytes(bytes);
    }

    async fn wait_for_end(
        &self,
        connection: usize,
        from: usize,
        expected: fn(RecordedEnd) -> bool,
    ) -> RecordedEnd {
        for _ in 0..500 {
            if let Some(end) = self.connections[connection]
                .ends
                .lock()
                .unwrap()
                .get(from)
                .copied()
                && expected(end)
            {
                return end;
            }
            settle().await;
        }
        panic!("the request stream of connection {connection} did not end as expected");
    }

    async fn create_extra_connection(&mut self, version: Version, generation: u64) -> usize {
        let lineage = self.base_lineage.as_ref().expect("a base lineage").next();
        assert_eq!(lineage.generation, generation);
        let (sender, receiver) = session_events::channel();
        let (connection, control_receiver, fixture) =
            create_connection(version, generation, lineage, sender).await;
        let connection = Arc::new(connection);
        let context = self.context.as_ref().expect("a session context");
        let tasks = ConnectionTasks::run(context, &connection, control_receiver, &Span::current());
        self._connection_tasks.push(tasks);
        self._event_receivers.push(receiver);
        context.move_to(connection.clone());
        let mut fixture = fixture;
        fixture.connection = Some(connection);
        self.connections.push(fixture);
        self.connections.len() - 1
    }

    async fn ensure_connection_version(&mut self, generation: u64, version: Version) -> usize {
        let current = &self.connections[self.current_connection];
        if current.generation == generation && current.version == version {
            return self.current_connection;
        }
        if let Some(index) = self
            .connections
            .iter()
            .position(|fixture| fixture.generation == generation && fixture.version == version)
        {
            let connection = self.connections[index]
                .connection
                .clone()
                .expect("a connection handle");
            let context = self.context.as_ref().expect("a session context");
            context.move_to(connection);
            return index;
        }
        let index = self.create_extra_connection(version, generation).await;
        self.current_connection = index;
        index
    }

    async fn setup(
        &mut self,
        use_carry: bool,
        with_request_end: bool,
        scenario: (i64, i64, i64, i64),
    ) {
        let (start_g, start_o, end_g, end_o) = scenario;
        let version = if with_request_end {
            Version::Draft18
        } else {
            Version::Draft14
        };
        let (event_sender, event_receiver) = session_events::channel();
        let lineage = Lineage::first(use_carry);
        self.base_lineage = Some(lineage.clone());
        let (connection, control_receiver, fixture) =
            create_connection(version, 0, lineage, event_sender.clone()).await;
        let context = SessionContext::new(connection, event_sender, use_carry);
        let session = Session::new(
            control_receiver,
            context,
            event_receiver,
            None,
            None,
            Span::current(),
        );
        self.context = Some(session.context().clone());
        self.connections.push(fixture);
        self.current_connection = 0;
        self.connections[0].connection = Some(session.context().connection());
        self.session = Some(session);
        self.connections[0].plan.lock().unwrap().ok = true;
        let fetch = async {
            let mut subscriber = self.session.as_ref().unwrap().subscriber();
            subscriber
                .fetch(
                    TrackNamespace::from(TRACK_NAMESPACE),
                    TrackName::from(TRACK_NAME),
                    Location {
                        group_id: u64::try_from(start_g).unwrap(),
                        object_id: u64::try_from(start_o).unwrap(),
                    },
                    Location {
                        group_id: u64::try_from(end_g).unwrap(),
                        object_id: u64::try_from(end_o).unwrap(),
                    },
                    FetchOption::default(),
                )
                .await
        };
        let handle = within(fetch).await.expect("the FETCH is answered");
        let mut subscriber = self.session.as_ref().unwrap().subscriber();
        let receiver = subscriber
            .accept_fetch_receiver(&handle)
            .await
            .expect("the fetch stream is accepted");
        let stream = self.connections[0]
            .delivered
            .lock()
            .unwrap()
            .take()
            .expect("the scripted fetch stream");
        let observed = self.connections[0]
            .fetches
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("the server saw the FETCH");
        self.range = Some(observed.start);
        self.end = Some(observed.end);
        self.encoder = Some(FetchEncoder::new(version));
        self.current_stream = Some(stream);
        self.request_end = if receiver.request_end.is_some() {
            self.pending_connection = Some(0);
            "pending".to_owned()
        } else {
            self.pending_connection = None;
            "none".to_owned()
        };
        self.phase = "reading".to_owned();
        self.receiver = Some(receiver);
    }

    async fn step(&mut self, state: &Value) {
        let after = model_state(state);
        match after.action.as_str() {
            "init" | "stutter" => {}
            "setup" => {
                let index =
                    i64::try_from(uint(nondet(state, "i").expect("setup scenario"))).unwrap();
                let use_carry = boolean(nondet(state, "useCarry").expect("setup useCarry"));
                let with_request_end =
                    boolean(nondet(state, "withRequestEnd").expect("setup withRequestEnd"));
                self.setup(use_carry, with_request_end, scenario(index))
                    .await;
            }
            "migrate" => {
                let version = self.receiver.as_ref().unwrap().version();
                let generation = self.session_context().connection().generation + 1;
                let index = self.create_extra_connection(version, generation).await;
                self.current_connection = index;
            }
            "object" => {
                let g = uint(nondet(state, "g").expect("object g"));
                let o = uint(nondet(state, "o").expect("object o"));
                let bad = boolean(nondet(state, "bad").expect("object bad"));
                self.object(g, o, bad).await;
            }
            "unknownRange" => {
                let g = uint(nondet(state, "g").expect("unknownRange g"));
                let o = uint(nondet(state, "o").expect("unknownRange o"));
                self.unknown_range(g, o).await;
            }
            "endStream" => self.end_stream().await,
            "closedError" => {
                let rest_fails =
                    boolean(nondet(state, "restFails").expect("closedError restFails"));
                let resume_has_request_end = boolean(
                    nondet(state, "resumeHasRequestEnd").expect("closedError resumeHasRequestEnd"),
                );
                self.closed_error(rest_fails, resume_has_request_end).await;
            }
            "otherError" => self.other_error().await,
            "dropReceiver" => self.drop_receiver().await,
            other => panic!("unknown action {other}"),
        }
    }

    async fn object(&mut self, g: u64, o: u64, bad: bool) {
        let location = Location {
            group_id: g,
            object_id: o,
        };
        let extension_headers = if bad {
            ExtensionHeaders::from_immutable_extensions(vec![Bytes::from_static(&[0x0B, 0x00])])
        } else {
            ExtensionHeaders::default()
        };
        let object = Object {
            location,
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers,
            payload: Bytes::from_static(b"x"),
            ends_group: false,
        };
        let bytes = self
            .encoder
            .as_mut()
            .expect("an encoder")
            .object(&object)
            .unwrap()
            .expect("a fetch object");
        self.push_bytes(bytes.to_vec());
        let mut receiver = self.receiver.take().expect("a receiver");
        let result = within(receiver.receive()).await;
        self.receiver = Some(receiver);
        self.in_location = Some(location);
        self.in_count += 1;
        match result {
            Ok(Fetch::Object(received)) => {
                assert!(!bad, "a bad object was delivered");
                assert_eq!(received.location, location);
                self.returned_count += 1;
                self.last = Some(location);
            }
            Err(StreamReceiveError::MalformedTrack(error)) if bad => {
                let malformed = match error {
                    MalformedTrackError::MalformedImmutableProperties { location }
                    | MalformedTrackError::ConflictingDuplicate { location } => location,
                    other => panic!("unexpected malformed track {other:?}"),
                };
                assert_eq!(malformed, location);
            }
            other => panic!("unexpected object result {other:?}"),
        }
    }

    async fn unknown_range(&mut self, g: u64, o: u64) {
        let last = Location {
            group_id: g,
            object_id: o,
        };
        let bytes = self
            .encoder
            .as_mut()
            .expect("an encoder")
            .end_of_unknown_range(last)
            .expect("an encodable unknown range");
        self.push_bytes(bytes.to_vec());
        let mut receiver = self.receiver.take().expect("a receiver");
        let result = within(receiver.receive()).await;
        self.receiver = Some(receiver);
        assert!(
            matches!(result, Ok(Fetch::UnknownRange { last: got }) if got == last),
            "{result:?}"
        );
        self.in_location = Some(last);
        self.in_count += 1;
    }

    async fn end_stream(&mut self) {
        let before_end = self
            .pending_connection
            .map(|index| (index, self.connections[index].ends.lock().unwrap().len()));
        self.current_stream.as_ref().unwrap().push_end();
        let mut receiver = self.receiver.take().expect("a receiver");
        let result = within(receiver.receive()).await;
        self.receiver = Some(receiver);
        assert!(matches!(result, Ok(Fetch::End)), "{result:?}");
        self.phase = "ended".to_owned();
        if let Some((index, from)) = before_end {
            self.wait_for_end(index, from, |end| end == RecordedEnd::Close)
                .await;
            self.request_end = "finished".to_owned();
            self.pending_connection = None;
        }
    }

    async fn other_error(&mut self) {
        let before_end = self
            .pending_connection
            .map(|index| (index, self.connections[index].ends.lock().unwrap().len()));
        let version = self.receiver.as_ref().unwrap().version();
        match version {
            Version::Draft14 => self.push_bytes(vec![0, 0, 0, 0, 0, 0, 7]),
            Version::Draft18 => self.push_bytes(vec![0x80, 0x80]),
        }
        let mut receiver = self.receiver.take().expect("a receiver");
        let result = within(receiver.receive()).await;
        self.receiver = Some(receiver);
        assert!(
            matches!(result, Err(StreamReceiveError::Decode(_))),
            "{result:?}"
        );
        self.phase = "failed".to_owned();
        if let Some((index, from)) = before_end {
            self.wait_for_end(index, from, |end| end == RecordedEnd::Close)
                .await;
            self.request_end = "finished".to_owned();
            self.pending_connection = None;
        }
    }

    async fn closed_error(&mut self, rest_fails: bool, resume_has_request_end: bool) {
        let resumable = {
            let receiver = self.receiver.as_ref().expect("a receiver");
            receiver.carry.as_ref().is_some_and(|carry| {
                self.session_context().connection().generation != receiver.arrival_generation
                    && !carry.rest_is_empty()
            })
        };
        if resumable {
            self.resumable_closed = true;
        }
        let old_arrival = self.receiver.as_ref().unwrap().arrival_generation;
        let old_last = self.last;
        let old_returned = i64::try_from(self.returned_count).unwrap();
        let before_end = self
            .pending_connection
            .map(|index| (index, self.connections[index].ends.lock().unwrap().len()));
        if resumable {
            let generation = self.session_context().connection().generation;
            let desired = if resume_has_request_end {
                Version::Draft18
            } else {
                Version::Draft14
            };
            if !rest_fails {
                let index = self.ensure_connection_version(generation, desired).await;
                self.current_connection = index;
            }
            let current = self.current_connection;
            self.connections[current].plan.lock().unwrap().ok = !rest_fails;
            *self.connections[current].delivered.lock().unwrap() = None;
        }
        let fetch_counts: Vec<usize> = self
            .connections
            .iter()
            .map(|fixture| fixture.fetches.lock().unwrap().len())
            .collect();
        self.current_stream
            .as_ref()
            .unwrap()
            .push_error(ReadError::Reset(0));
        let mut receiver = self.receiver.take().expect("a receiver");
        let mut resumed = false;
        if resumable && !rest_fails {
            let delivered = self.connections[self.current_connection].delivered.clone();
            let mut future = Box::pin(receiver.receive());
            let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
            loop {
                tokio::select! {
                    biased;
                    result = &mut future => {
                        panic!("the resumed receive returned {result:?}");
                    }
                    _ = tokio::time::sleep(SETTLED) => {
                        if let Some(state) = &*delivered.lock().unwrap()
                            && state.body_polled()
                        {
                            resumed = true;
                            break;
                        }
                        if tokio::time::Instant::now() >= deadline {
                            panic!("the resumed receiver did not wait on its new stream");
                        }
                    }
                }
            }
            drop(future);
        } else {
            let result = within(receiver.receive()).await;
            match result {
                Err(StreamReceiveError::Closed(_)) => {}
                other => panic!("expected a Closed error, got {other:?}"),
            }
        }
        self.receiver = Some(receiver);
        let new_fetches: Vec<ObservedFetch> = self
            .connections
            .iter()
            .enumerate()
            .flat_map(|(index, fixture)| {
                fixture.fetches.lock().unwrap()[fetch_counts[index]..].to_vec()
            })
            .collect();
        if let Some(fetch) = new_fetches.first() {
            assert_eq!(new_fetches.len(), 1, "one resumed FETCH");
            self.resume_log.push(ModelResume {
                start_g: i64::try_from(fetch.start.group_id).unwrap(),
                start_o: i64::try_from(fetch.start.object_id).unwrap(),
                prev_arrival: i64::try_from(old_arrival).unwrap(),
                generation: i64::try_from(fetch.generation).unwrap(),
                failed: !resumed,
                last_g: loc_g(old_last),
                last_o: loc_o(old_last),
                returned_count: old_returned,
            });
        }
        if resumed {
            let stream = self.connections[self.current_connection]
                .delivered
                .lock()
                .unwrap()
                .take()
                .expect("the resumed scripted stream");
            let version = self.receiver.as_ref().unwrap().version();
            self.encoder = Some(FetchEncoder::new(version));
            self.current_stream = Some(stream);
            self.phase = "reading".to_owned();
            if self.receiver.as_ref().unwrap().request_end.is_some() {
                self.request_end = "pending".to_owned();
                self.pending_connection = Some(self.current_connection);
            } else {
                self.request_end = "none".to_owned();
                self.pending_connection = None;
            }
            return;
        }
        self.phase = "failed".to_owned();
        if let Some((index, from)) = before_end {
            self.wait_for_end(index, from, |end| end == RecordedEnd::Close)
                .await;
            self.request_end = "finished".to_owned();
            self.pending_connection = None;
        }
        // The new stream, if any failure sent a FETCH, is not kept.
        if resumable {
            self.connections[self.current_connection]
                .delivered
                .lock()
                .unwrap()
                .take();
        }
    }

    async fn drop_receiver(&mut self) {
        let before_end = self
            .pending_connection
            .map(|index| (index, self.connections[index].ends.lock().unwrap().len()));
        let receiver = self.receiver.take().expect("a receiver");
        self.last_carry = receiver.carry.is_some();
        self.last_has_request_end = receiver.version() == Version::Draft18;
        self.last_arrival = receiver.arrival_generation;
        self.last_ledger = receiver.ledger.is_some();
        self.last_rem = match &receiver.carry {
            Some(carry) => carry.remainder.start,
            None => self.range.unwrap_or(Location {
                group_id: 0,
                object_id: 0,
            }),
        };
        drop(receiver);
        self.dropped = true;
        if self.phase == "reading" {
            self.phase = "dropped".to_owned();
        }
        if let Some((index, from)) = before_end {
            self.wait_for_end(index, from, |end| matches!(end, RecordedEnd::Reset(_)))
                .await;
            self.request_end = "cancelled".to_owned();
            self.pending_connection = None;
        }
        self.current_stream = None;
        self.encoder = None;
    }
}

async fn replay(trace: &Trace) {
    let mut driver = Driver::new();
    let states: Vec<(Value, ModelState)> = trace
        .states
        .iter()
        .map(|state| (state.clone(), model_state(state)))
        .collect();
    assert!(
        driver.observe().matches_model(&states[0].1),
        "init: {:?} != {:?}",
        driver.observe(),
        states[0].1
    );
    for (index, (state, after)) in states.iter().enumerate().skip(1) {
        eprintln!("{} step {index}: {}", trace.path.display(), after.action);
        driver.step(state).await;
        let observed = driver.observe();
        assert!(
            observed.matches_model(after),
            "after {}: {observed:?} != {after:?}",
            after.action
        );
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
