use std::{collections::BTreeMap, sync::Arc};

use futures::FutureExt;
use quint_replay::{Step, negative_as_none, replay_all};
use serde::Deserialize;
use tokio::task::{self, JoinHandle};
use tracing::Span;

use crate::{
    RequestErrorCode, RequestFailure, Session, SessionEvent, TerminationErrorCode, TrackName,
    TrackNamespace,
    fetch::{FetchDataReceiver, FetchDataSender, FetchHandle, FetchHandler, FetchOption},
    modules::{
        moqt::{
            domains::{
                connection::{Connection, Lineage, WireRequestId},
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver},
            },
            runtime::tasks::connection_tasks::ConnectionTasks,
            version::Version,
        },
        test_support::{
            in_memory_connection, location, pending_fetch_steps::PendingFetchStep, settle, within,
        },
    },
};

/// The Request ID each FETCH takes on its own connection.
const WIRE_ID: WireRequestId = WireRequestId::new(0);

/// The model's slot `c` with its owner `receivers[logical(c)]`; `None` is
/// the model's `empty`, any other value a slot.
#[derive(Debug, PartialEq, Eq, Deserialize)]
struct SlotState {
    phase: String,
    closed: bool,
    #[serde(deserialize_with = "negative_as_none")]
    sender: Option<u64>,
    /// From the model's `receivers`, not its `slots`.
    #[serde(skip_deserializing)]
    owner: Option<u64>,
    #[serde(deserialize_with = "negative_as_none")]
    flight: Option<u64>,
    #[serde(deserialize_with = "negative_as_none")]
    queued: Option<u64>,
    waiting: bool,
    accepted: u64,
    #[serde(deserialize_with = "negative_as_none")]
    delivered: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "Record")]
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

#[derive(Deserialize)]
struct Record {
    slots: BTreeMap<u64, SlotState>,
    /// The slot that owns each logical Request ID's receiver, -1 for none.
    receivers: BTreeMap<u64, i64>,
    forgotten: bool,
}

impl From<Record> for State {
    fn from(record: Record) -> Self {
        let slots = record
            .slots
            .into_iter()
            .map(|(c, slot)| SlotState {
                owner: u64::try_from(record.receivers[&(1 - c)]).ok(),
                ..slot
            })
            .collect();
        Self {
            slots,
            forgotten: record.forgotten,
        }
    }
}

enum Requester {
    Running(JoinHandle<Result<FetchHandle, RequestFailure>>),
    Kept(FetchHandle),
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
struct Peer {
    server: Session,
    handler: Option<FetchHandler>,
    answered_ok: Option<bool>,
    streams: Vec<FetchDataSender>,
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

impl quint_replay::Driver for Driver {
    type State = State;

    /// A client session whose first connection reserved Request ID 0 for a
    /// FETCH before the session moved to a second connection, which reserved
    /// Request ID 0 for another.
    async fn new(_index: usize, _steps: &[Step<State>]) -> Self {
        let (first_events_sender, first_events) = session_events::channel();
        let (connection, control_receiver, first_server) = in_memory_connection(
            Version::Draft14,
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
            Version::Draft14,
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

    async fn step(&mut self, before: &State, step: &Step<State>) {
        let after = &step.state;
        let c: usize = step.pick("c");
        match step.action.as_str() {
            "registerSender" => self.release_requester(c, PendingFetchStep::Register),
            "registerReceiver" | "finishRemoval" => {}
            "write" => self.release_requester(c, PendingFetchStep::Write),
            "reply" => {
                let ok = after.slots[c].phase == "ok";
                let handler = self.slots[c].peer.handler();
                if ok {
                    within(handler.ok(false, location(1, 0))).await.unwrap();
                } else {
                    let refused = handler.error(RequestErrorCode::InternalError, "refused".into());
                    within(refused).await.unwrap();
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
                let publisher = self.slots[c].peer.server.publisher();
                let stream = within(publisher.create_fetch_stream(request_id)).await;
                self.slots[c].peer.streams.push(stream.unwrap());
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

    async fn check(&mut self, model: &State) {
        if !model.midway() {
            assert_eq!(self.observe(), *model);
        }
    }
}

impl Driver {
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
        handle.clone()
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

    /// Takes the results of the tasks that ended and what the peers received.
    async fn collect(&mut self) {
        for c in 0..self.slots.len() {
            self.slots[c].peer.read();
            let slot = &mut self.slots[c];
            if let Requester::Running(requester) = &mut slot.requester
                && requester.is_finished()
            {
                slot.requester = match requester.await {
                    Ok(Ok(handle)) => Requester::Kept(handle),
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
                Some(PendingFetchStep::Answer) => {
                    let awaits = slot.connection.control.awaits_draft14_response(WIRE_ID);
                    match slot.peer.answered_ok {
                        Some(true) if !awaits => "ok",
                        Some(false) if !awaits => "error",
                        _ => "sent",
                    }
                }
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
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
