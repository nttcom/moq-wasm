use std::sync::Arc;

use bytes::BytesMut;
use futures::FutureExt;
use serde_json::Value;
use tokio::task::{self, JoinHandle};
use tracing::Span;

use crate::{
    RequestErrorCode, RequestFailure, Session, SessionEvent, TerminationErrorCode, TrackName,
    TrackNamespace,
    fetch::{FetchDataReceiver, FetchHandle, FetchHandler, FetchOption},
    modules::{
        moqt::{
            domains::{
                connection::{Connection, Lineage},
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver},
            },
            runtime::tasks::connection_tasks::ConnectionTasks,
            version::Version,
        },
        test_support::{
            in_memory_connection, location,
            pending_fetch_steps::PendingFetchStep,
            quint_replay::{Trace, action, boolean, int, map, nondet, traces, var},
            settle, within,
        },
        transport::transport_connection::BoxedSendStream,
    },
};

/// The Request ID each FETCH takes on its own connection.
const WIRE_ID: u64 = 0;

/// The model's slot `c` with its owner `receivers[logical(c)]`; `None` is
/// the model's `empty`, any other value a slot.
#[derive(Debug, PartialEq, Eq)]
struct SlotState {
    phase: String,
    closed: bool,
    sender: Option<u64>,
    owner: Option<u64>,
    flight: Option<u64>,
    queued: Option<u64>,
    waiting: bool,
    accepted: u64,
    delivered: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
struct State {
    slots: Vec<SlotState>,
    forgotten: bool,
}

impl State {
    /// Between the two lock holds of `register_pending_fetch` or
    /// `remove_pending_fetch`, which the code takes in one synchronous call.
    fn midway(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot.phase.as_str(), "registering" | "removing"))
    }
}

fn slot_of(value: &Value) -> Option<u64> {
    u64::try_from(int(value)).ok()
}

fn model_state(state: &Value) -> State {
    let owners: Vec<(i64, Option<u64>)> = map(var(state, "receivers"))
        .map(|(logical, owner)| (int(logical), slot_of(owner)))
        .collect();
    let slots = map(var(state, "slots"))
        .map(|(c, slot)| {
            let logical = 1 - int(c);
            SlotState {
                phase: slot["phase"].as_str().unwrap().to_string(),
                closed: boolean(&slot["closed"]),
                sender: slot_of(&slot["sender"]),
                owner: owners.iter().find(|(id, _)| *id == logical).unwrap().1,
                flight: slot_of(&slot["flight"]),
                queued: slot_of(&slot["queued"]),
                waiting: boolean(&slot["waiting"]),
                accepted: u64::try_from(int(&slot["accepted"])).unwrap(),
                delivered: slot_of(&slot["delivered"]),
            }
        })
        .collect();
    State {
        slots,
        forgotten: boolean(var(state, "forgotten")),
    }
}

enum Requester {
    Running(JoinHandle<Result<FetchHandle, RequestFailure>>),
    Kept(Box<FetchHandle>),
    /// Returned an error or was dropped.
    Dropped,
    Cancelled {
        retired: bool,
    },
}

enum Taker {
    Idle,
    Waiting(JoinHandle<anyhow::Result<FetchDataReceiver>>),
    Done,
}

/// The server session at the other end of one connection.
/// The draft-18 stream type of a FETCH response (§11.4.4).
const FETCH_HEADER: u8 = 0x05;

struct Peer {
    server: Session,
    handler: Option<FetchHandler>,
    answered_ok: Option<bool>,
    streams: Vec<BoxedSendStream>,
}

impl Peer {
    fn new(server: Session) -> Self {
        Self {
            server,
            handler: None,
            answered_ok: None,
            streams: Vec::new(),
        }
    }

    fn read(&mut self) {
        while let Some(Ok(event)) = self.server.receive_event().now_or_never() {
            match event {
                SessionEvent::Fetch(handler) => self.handler = Some(handler),
                SessionEvent::FetchCancel(_) | SessionEvent::Disconnected() => {}
                other => panic!("the model has no {other:?} at the peer"),
            }
        }
    }

    fn handler(&self) -> &FetchHandler {
        self.handler.as_ref().expect("the peer received the FETCH")
    }
}

/// The FETCH of the model's slot `c`, on the session's connection `c`.
struct Slot {
    connection: Arc<Connection>,
    peer: Peer,
    requester: Requester,
    taker: Taker,
    accepted: u64,
    delivered: Option<u64>,
    /// Whether the channel holds a stream, as last seen while a receiver held
    /// it: the model keeps `queued` once the receiver is gone.
    queued: bool,
}

struct Driver {
    session: Session,
    slots: Vec<Slot>,
    _second_tasks: ConnectionTasks,
    _connection_events: Vec<SessionEventReceiver>,
}

fn spawn_fetch(session: &Session) -> JoinHandle<Result<FetchHandle, RequestFailure>> {
    let mut subscriber = session.subscriber();
    tokio::spawn(async move {
        subscriber
            .fetch(
                TrackNamespace::from(["ns"]),
                TrackName::from("track"),
                location(0, 0),
                location(1, 0),
                FetchOption::default(),
            )
            .await
    })
}

impl Driver {
    /// A client session whose first connection reserved Request ID 0 for a
    /// FETCH before the session moved to a second connection, which reserved
    /// Request ID 0 for another.
    async fn new() -> Self {
        let (first_events_sender, first_events) = session_events::channel();
        let (connection, control_receiver, first_server) = in_memory_connection(
            Version::Draft18,
            |source| source,
            Lineage::first(false),
            first_events_sender,
        )
        .await;
        let (event_sender, event_receiver) = session_events::channel();
        let session = Session::new(
            control_receiver,
            SessionContext::new(connection, event_sender, false),
            event_receiver,
            None,
            None,
            Span::current(),
        );
        let context = session.context().clone();
        context.pending_fetch_steps.hold();
        let first = context.connection();
        first.pending_fetch_steps.hold();
        let first_requester = spawn_fetch(&session);
        settle().await;

        let (second_events_sender, second_events) = session_events::channel();
        let (connection, control_receiver, second_server) = in_memory_connection(
            Version::Draft18,
            |source| source,
            first.successor(),
            second_events_sender,
        )
        .await;
        let second = Arc::new(connection);
        second.pending_fetch_steps.hold();
        let second_tasks =
            ConnectionTasks::run(&context, &second, control_receiver, &Span::current());
        context.move_to(second.clone());
        let second_requester = spawn_fetch(&session);
        settle().await;

        let slot = |connection, server, requester| Slot {
            connection,
            peer: Peer::new(server),
            requester: Requester::Running(requester),
            taker: Taker::Idle,
            accepted: 0,
            delivered: None,
            queued: false,
        };
        Self {
            session,
            slots: vec![
                slot(first, first_server, first_requester),
                slot(second, second_server, second_requester),
            ],
            _second_tasks: second_tasks,
            _connection_events: vec![first_events, second_events],
        }
    }

    fn context(&self) -> &Arc<SessionContext> {
        self.session.context()
    }

    fn held_at(&self, task: task::Id) -> Option<PendingFetchStep> {
        self.context()
            .pending_fetch_steps
            .held()
            .into_iter()
            .find(|(held, _)| *held == Some(task))
            .map(|(_, step)| step)
    }

    fn requester(&self, c: usize) -> &JoinHandle<Result<FetchHandle, RequestFailure>> {
        let Requester::Running(requester) = &self.slots[c].requester else {
            panic!("the requester of slot {c} has returned");
        };
        requester
    }

    fn release_requester(&self, c: usize, step: PendingFetchStep) {
        let task = self.requester(c).id();
        assert_eq!(self.held_at(task), Some(step), "slot {c}");
        self.context().pending_fetch_steps.release(task);
    }

    fn taker(&self, c: usize) -> &JoinHandle<anyhow::Result<FetchDataReceiver>> {
        let Taker::Waiting(taker) = &self.slots[c].taker else {
            panic!("slot {c} has no waiting taker");
        };
        taker
    }

    fn handle(&self, c: usize) -> FetchHandle {
        let Requester::Kept(handle) = &self.slots[c].requester else {
            panic!("slot {c} has no FETCH handle");
        };
        (**handle).clone()
    }

    fn is_closed(&self, c: usize) -> bool {
        let transport = &self.slots[c].connection.transport;
        transport.closed().now_or_never().is_some()
    }

    fn is_live(&self, c: usize) -> bool {
        let connection = &self.slots[c].connection;
        self.context()
            .live_connections()
            .iter()
            .any(|live| Arc::ptr_eq(live, connection))
    }

    async fn step(&mut self, action: &str, c: usize, before: &State, after: &State) {
        match action {
            "registerSender" => self.release_requester(c, PendingFetchStep::Register),
            "registerReceiver" | "finishRemoval" => {}
            "write" => self.release_requester(c, PendingFetchStep::Write),
            "reply" => {
                let ok = after.slots[c].phase == "ok";
                let handler = self.slots[c].peer.handler();
                // The reply fails once the requester has cancelled the request
                // stream; the states compared after the step show whether it
                // reached one that still waits.
                if ok {
                    let _ = within(handler.ok(false, location(1, 0))).await;
                } else {
                    let refused = handler.error(RequestErrorCode::InternalError, "refused".into());
                    let _ = within(refused).await;
                }
                self.slots[c].peer.answered_ok = Some(ok);
            }
            "keep" => self.release_requester(c, PendingFetchStep::Answer),
            "dropGuard" if before.slots[c].phase == "error" => {
                self.release_requester(c, PendingFetchStep::Answer);
            }
            "dropGuard" => self.requester(c).abort(),
            "cancel" => {
                let handle = self.handle(c);
                let retired = !self.is_live(c);
                let _ = within(self.session.subscriber().fetch_cancel(&handle)).await;
                self.slots[c].requester = Requester::Cancelled { retired };
            }
            "close" => {
                let server = &self.slots[c].peer.server;
                server.close_with_error(TerminationErrorCode::NoError, "");
            }
            "forget" => self.context().forget_previous(&self.slots[0].connection),
            "route" if self.is_closed(c) => {}
            "route" => {
                let request_id = self.slots[c].peer.handler().request_id;
                // FETCH_HEADER written by hand: the model lets a peer open the
                // stream after the request was refused or cancelled, which
                // `create_fetch_stream` does not.
                let connection = self.slots[c].peer.server.context().connection();
                let mut stream = within(connection.transport.open_uni()).await.unwrap();
                let header = [FETCH_HEADER, u8::try_from(request_id).unwrap()];
                stream.send(&BytesMut::from(&header[..])).await.unwrap();
                self.slots[c].peer.streams.push(stream);
            }
            "notify" => {
                let steps = &self.slots[c].connection.pending_fetch_steps;
                let [(Some(task), PendingFetchStep::Notify)] = steps.held()[..] else {
                    panic!("no notifier of slot {c} holds a sender");
                };
                steps.release(task);
            }
            "take" => {
                let handle = self.handle(c);
                let mut subscriber = self.session.subscriber();
                self.slots[c].taker = Taker::Waiting(tokio::spawn(async move {
                    subscriber.accept_fetch_receiver(&handle).await
                }));
            }
            "receive" => {
                let task = self.taker(c).id();
                let received = Some(PendingFetchStep::Received { stream: true });
                assert_eq!(self.held_at(task), received, "slot {c}");
                self.context().pending_fetch_steps.release(task);
            }
            "abandon" => {
                let task = self.taker(c).id();
                if self.held_at(task) == Some(PendingFetchStep::Received { stream: false }) {
                    self.context().pending_fetch_steps.release(task);
                } else {
                    self.taker(c).abort();
                }
            }
            other => panic!("unknown action {other}"),
        }
        settle().await;
        self.collect().await;
    }

    /// Takes the results of the tasks that ended and what the peers received.
    async fn collect(&mut self) {
        for c in 0..self.slots.len() {
            self.slots[c].peer.read();
            let slot = &mut self.slots[c];
            if let Requester::Running(requester) = &mut slot.requester
                && requester.is_finished()
            {
                slot.requester = match requester.await {
                    Ok(Ok(handle)) => Requester::Kept(Box::new(handle)),
                    Ok(Err(_)) | Err(_) => Requester::Dropped,
                };
            }
            if let Taker::Waiting(taker) = &mut slot.taker
                && taker.is_finished()
            {
                if let Ok(Ok(receiver)) = taker.await {
                    slot.accepted += 1;
                    slot.delivered = Some(receiver.arrival_generation());
                    slot.queued = false;
                }
                slot.taker = Taker::Done;
            }
            if let Some(queued) = self.held_stream(c) {
                self.slots[c].queued = queued;
            }
        }
    }

    /// Whether the channel of slot `c` holds a stream; `None` once neither the
    /// session nor a taker holds its receiver.
    fn held_stream(&self, c: usize) -> Option<bool> {
        let slot = &self.slots[c];
        let logical_id = slot.connection.logical_request_id(WIRE_ID);
        let receivers = self.context().fetch_receiver_map.lock().unwrap();
        if let Some(channel) = receivers.get(&logical_id) {
            return Some(!channel.receiver.is_empty());
        }
        let Taker::Waiting(taker) = &slot.taker else {
            return None;
        };
        Some(self.held_at(taker.id()) == Some(PendingFetchStep::Received { stream: true }))
    }

    fn phase(&self, c: usize) -> String {
        let slot = &self.slots[c];
        let phase = match &slot.requester {
            Requester::Running(requester) => match self.held_at(requester.id()) {
                Some(PendingFetchStep::Register) => "reserved",
                Some(PendingFetchStep::Write) => "guarded",
                // The answer waits on the request stream until the requester reads it.
                Some(PendingFetchStep::Answer) => match slot.peer.answered_ok {
                    Some(true) => "ok",
                    Some(false) => "error",
                    None => "sent",
                },
                _ => "running",
            },
            Requester::Kept(_) => "handle",
            Requester::Dropped | Requester::Cancelled { retired: false } => "cleaned",
            Requester::Cancelled { retired: true } => "retiredCancelled",
        };
        phase.to_string()
    }

    fn observe(&self) -> State {
        let receivers = self.context().fetch_receiver_map.lock().unwrap();
        let slots = (0..self.slots.len())
            .map(|c| {
                let slot = &self.slots[c];
                let index = c as u64;
                let logical_id = slot.connection.logical_request_id(WIRE_ID);
                let senders = slot.connection.fetch_notification_map.lock().unwrap();
                let notifying = !slot.connection.pending_fetch_steps.held().is_empty();
                SlotState {
                    phase: self.phase(c),
                    closed: self.is_closed(c),
                    sender: senders.contains_key(&WIRE_ID).then_some(index),
                    owner: receivers.contains_key(&logical_id).then_some(index),
                    flight: notifying.then_some(index),
                    queued: slot.queued.then_some(index),
                    waiting: matches!(slot.taker, Taker::Waiting(_)),
                    accepted: slot.accepted,
                    delivered: slot.delivered,
                }
            })
            .collect();
        State {
            slots,
            forgotten: !self.is_live(0),
        }
    }

    /// Ends the tasks the test started, which may wait at a step.
    async fn finish(self) {
        for slot in &self.slots {
            if let Requester::Running(requester) = &slot.requester {
                requester.abort();
            }
            if let Taker::Waiting(taker) = &slot.taker {
                taker.abort();
            }
        }
        settle().await;
    }
}

async fn replay(trace: &Trace) {
    let mut driver = Driver::new().await;
    assert_eq!(driver.observe(), model_state(&trace.states[0]), "init");
    let mut before = model_state(&trace.states[0]);
    for (step, state) in trace.states.iter().enumerate().skip(1) {
        let action = action(state);
        let c = usize::try_from(int(nondet(state, "c").expect("every step picks a slot"))).unwrap();
        eprintln!("{} step {step}: {action}({c})", trace.path.display());
        let after = model_state(state);
        driver.step(action, c, &before, &after).await;
        if !after.midway() {
            assert_eq!(driver.observe(), after, "after {action}({c})");
        }
        before = after;
    }
    driver.finish().await;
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
