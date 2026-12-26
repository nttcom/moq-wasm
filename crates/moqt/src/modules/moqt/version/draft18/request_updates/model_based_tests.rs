use crate::modules::moqt::version::draft18::Revision;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use bytes::BytesMut;
use futures::FutureExt;
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot, oneshot::error::TryRecvError},
    task::JoinHandle,
    time::Instant,
};

use super::super::{
    ControlChannel,
    message_stream::MessageReceiver,
    messages::{self, Message, decode_message, take_message},
    parameters::Parameter,
};
use crate::{
    RequestErrorCode, Session, SessionEvent, Subscription, TrackName, TrackNamespace,
    modules::{
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::location::Location, publish::Publish,
                    subscribe_update::SubscribeUpdate,
                },
                handler::update_answer::SlotState,
            },
            data_plane::stream::stream_sender::StreamSender,
            domains::connection::Connection,
            version::{
                self, CONTROL_MESSAGE_RESPONSE_TIMEOUT, UpdateAnswer, update_answer::UpdateOutcome,
            },
        },
        test_support::{
            in_memory_draft18_sessions, next_event,
            quint_replay::{Trace, action, boolean, map, nondet, tag, traces, uint, var},
            raw_draft18_subscribe, settle,
        },
        transport::{
            transport_connection::BoxedReceiveStream,
            transport_send_stream::{TransportSendError, TransportSendStream},
        },
    },
    object::ContentExists,
    subscribe::{self, FilterType, SubscribeHandler, SubscribeUpdateHandler},
};

const N_OUT: u64 = 3;
const N_IN: u64 = 3;
/// How far the clock moves on before inbound update `j` arrives. Every
/// update times out `CONTROL_MESSAGE_RESPONSE_TIMEOUT` after its arrival, so
/// once an earlier update has timed out, a waiting update's timeout is as far
/// ahead as it arrived after that one. Each gap is longer than the later gaps
/// and every step's `SETTLED` together, so the clock reaches no update's
/// timeout before the model's `inTimeout` for it.
const ARRIVAL_GAPS: [Duration; N_IN as usize] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_millis(100),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutUpdate {
    Idle,
    Queued,
    Partial,
    Waiting,
    Failed,
    Cancelled,
    TimedOut,
    Got(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    NotArrived,
    Waiting,
    Answered,
    Dropped,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Told {
    Nothing,
    Delivered,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Answer {
    update: u64,
    ok: bool,
}

#[derive(Debug)]
struct ModelState {
    action: String,
    k: Option<u64>,
    j: Option<u64>,
    out: BTreeMap<u64, OutUpdate>,
    waiters: Vec<u64>,
    peer_unanswered: Vec<u64>,
    answers_in_flight: Vec<u64>,
    torn: bool,
    slots: BTreeMap<u64, Slot>,
    told: BTreeMap<u64, Told>,
    pending_answers: Vec<u64>,
    written: Vec<Answer>,
}

impl ModelState {
    fn k(&self) -> u64 {
        self.k.expect("an outbound update action picks k")
    }

    fn j(&self) -> u64 {
        self.j.expect("an inbound update action picks j")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteStep {
    Some,
    Done,
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingWrite {
    Unwritten,
    Partial,
}

/// What the scripted peer reads of the outbound request stream.
#[derive(Debug, Default)]
struct Wire {
    bytes: Mutex<Vec<u8>>,
    pending: Mutex<Option<PendingWrite>>,
}

impl Wire {
    fn pending(&self) -> Option<PendingWrite> {
        *self.pending.lock().unwrap()
    }

    fn set_pending(&self, pending: Option<PendingWrite>) {
        *self.pending.lock().unwrap() = pending;
    }

    /// The Request IDs of the REQUEST_UPDATEs the peer read whole, and
    /// whether bytes of an unfinished message follow them.
    fn received(&self) -> (Vec<u64>, bool) {
        let mut bytes = BytesMut::from(&self.bytes.lock().unwrap()[..]);
        let mut request_ids = Vec::new();
        while let Ok((message_type, payload)) = take_message(Revision::Draft18, &mut bytes) {
            match decode_message(Revision::Draft18, message_type, payload) {
                Ok(Message::RequestUpdate(update)) => request_ids.push(update.request_id),
                other => panic!("the peer read {other:?} on the PUBLISH stream"),
            }
        }
        (request_ids, !bytes.is_empty())
    }
}

/// A send stream that writes only as far as the test's steps say, the way
/// quinn's `write_all` waits for flow control.
#[derive(Debug)]
struct ScriptedSendStream {
    wire: Arc<Wire>,
    step_receiver: mpsc::UnboundedReceiver<WriteStep>,
}

#[async_trait]
impl TransportSendStream for ScriptedSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.wire.set_pending(Some(PendingWrite::Unwritten));
        let mut written = 0;
        loop {
            let end = match self.step_receiver.recv().await {
                Some(WriteStep::Some) => buffer.len() / 2,
                Some(WriteStep::Done) => buffer.len(),
                Some(WriteStep::Fail) | None => {
                    self.wire.set_pending(None);
                    return Err(TransportSendError::Stopped { code: Some(0) });
                }
            };
            self.wire
                .bytes
                .lock()
                .unwrap()
                .extend_from_slice(&buffer[written..end]);
            written = end;
            if written == buffer.len() {
                self.wire.set_pending(None);
                return Ok(());
            }
            self.wire.set_pending(Some(PendingWrite::Partial));
        }
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        Ok(())
    }

    async fn reset(&mut self, _error_code: u64) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn set_priority(&mut self, _priority: i32) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn poll_stopped(&mut self, _cx: &mut Context<'_>) -> Poll<Option<u64>> {
        Poll::Pending
    }

    fn is_stopped(&mut self) -> bool {
        false
    }
}

enum Caller {
    Sending(JoinHandle<Result<UpdateAnswer, TransportSendError>>),
    Waiting(UpdateAnswer),
    Ended(OutUpdate),
}

impl Caller {
    fn advance(&mut self) {
        let next = match self {
            Self::Sending(caller) if caller.is_finished() => {
                match caller
                    .now_or_never()
                    .expect("a finished task has its result")
                {
                    Ok(Ok(answer)) => Self::Waiting(answer),
                    Ok(Err(_)) => Self::Ended(OutUpdate::Failed),
                    Err(error) if error.is_cancelled() => Self::Ended(OutUpdate::Cancelled),
                    Err(error) => panic!("the caller panicked: {error}"),
                }
            }
            Self::Waiting(UpdateAnswer(Some(answer))) => match answer.try_recv() {
                Ok(outcome) => Self::Ended(OutUpdate::Got(answered_update(outcome))),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Closed) => panic!("a waiting update lost its waiter"),
            },
            _ => return,
        };
        *self = next;
    }

    fn out(&self, wire: &Wire) -> OutUpdate {
        match self {
            Self::Sending(_) => match wire.pending() {
                Some(PendingWrite::Unwritten) => OutUpdate::Queued,
                Some(PendingWrite::Partial) => OutUpdate::Partial,
                None => panic!("the update is written but its caller still sends"),
            },
            Self::Waiting(_) => OutUpdate::Waiting,
            Self::Ended(out) => *out,
        }
    }
}

/// The peer answers update `k` with REQUEST_ERROR and reason `k`.
fn answered_update(outcome: UpdateOutcome) -> u64 {
    match outcome {
        Err((RequestErrorCode::InternalError, reason)) => reason.parse().unwrap(),
        other => panic!("the peer sent no such answer: {other:?}"),
    }
}

fn request_update(request_id: u64, subscription_request_id: u64) -> SubscribeUpdate {
    SubscribeUpdate {
        request_id,
        subscription_request_id,
        start_location: Location {
            group_id: 0,
            object_id: 0,
        },
        end_group: 0,
        subscriber_priority: 128,
        forward: true,
        authorization_tokens: vec![],
        delivery_timeout: None,
        new_group_request: None,
        range_filters: Default::default(),
    }
}

fn draft18(connection: &Connection) -> &ControlChannel {
    match &connection.control {
        version::ControlChannel::Draft18(channel) => channel,
        version::ControlChannel::Draft14(_) => panic!("the sessions speak draft-18"),
    }
}

/// This side sends REQUEST_UPDATEs on the request stream of a PUBLISH the
/// scripted peer sent, and the peer answers them.
struct Outbound {
    _client: Session,
    _server: Session,
    _subscription: Subscription,
    _peer_receiver: BoxedReceiveStream,
    peer_sender: StreamSender,
    connection: Arc<Connection>,
    publish_request_id: u64,
    wire: Arc<Wire>,
    step_sender: mpsc::UnboundedSender<WriteStep>,
    callers: BTreeMap<u64, Caller>,
    update_of: BTreeMap<u64, u64>,
    answered: usize,
    delivered: usize,
}

impl Outbound {
    async fn new() -> Self {
        let (client, server) = in_memory_draft18_sessions().await;
        let server_connection = server.context().connection();
        let publish_request_id = server_connection.control.take_request_id().await;
        let (send_stream, peer_receiver) = server_connection.transport.open_bi().await.unwrap();
        let peer_sender = StreamSender::new(send_stream);
        let publish = messages::encode_publish(
            Revision::Draft18,
            &Publish {
                request_id: publish_request_id,
                track_namespace_tuple: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("track"),
                track_alias: 1,
                content_exists: ContentExists::False,
                forward: true,
                authorization_tokens: vec![],
                track_properties: Default::default(),
                trace_context: None,
            },
            None,
        )
        .unwrap();
        peer_sender.send(&publish).await.unwrap();
        let SessionEvent::Publish(handler) = next_event(&client).await else {
            panic!("expected the peer's PUBLISH");
        };
        let subscription = handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .unwrap();
        let connection = client.context().connection();
        let wire = Arc::new(Wire::default());
        let (step_sender, step_receiver) = mpsc::unbounded_channel();
        let scripted = ScriptedSendStream {
            wire: wire.clone(),
            step_receiver,
        };
        draft18(&connection)
            .requests()
            .incoming
            .get_mut(&publish_request_id)
            .expect("the accepted PUBLISH keeps its request stream")
            .sender = Arc::new(StreamSender::new(Box::new(scripted)));
        Self {
            _client: client,
            _server: server,
            _subscription: subscription,
            _peer_receiver: peer_receiver,
            peer_sender,
            connection,
            publish_request_id,
            wire,
            step_sender,
            callers: BTreeMap::new(),
            update_of: BTreeMap::new(),
            answered: 0,
            delivered: 0,
        }
    }

    async fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "outStart" => self.start(after.k()).await,
            "outWriteSome" => self.write(WriteStep::Some).await,
            "outWriteDone" => self.write(WriteStep::Done).await,
            "outWriteFail" => self.write(WriteStep::Fail).await,
            "outCancel" => self.cancel(after.k()).await,
            "outTimeout" => self.time_out(after.k()),
            "peerAnswer" => self.answered += 1,
            "outReceiveAnswer" => self.deliver_answer().await,
            inbound => assert!(inbound.starts_with("in"), "unknown action {inbound}"),
        }
    }

    async fn start(&mut self, k: u64) {
        let connection = self.connection.clone();
        let subscription_request_id = self.publish_request_id;
        let (request_id_sender, request_id_receiver) = oneshot::channel();
        let caller = tokio::spawn(async move {
            let credit = connection
                .control
                .admit_update(subscription_request_id)
                .await
                .expect("the peer sets no update limit");
            let reservation = connection
                .control
                .reserve_request_id()
                .await
                .expect("draft-18 reserves without the peer");
            let request_id = reservation.request_id();
            let _ = request_id_sender.send(request_id);
            connection
                .control
                .send_subscribe_update(
                    credit,
                    reservation,
                    request_update(request_id, subscription_request_id),
                )
                .await
        });
        settle().await;
        let request_id = request_id_receiver
            .await
            .expect("the update holds its Request ID");
        self.update_of.insert(request_id, k);
        self.callers.insert(k, Caller::Sending(caller));
    }

    async fn write(&mut self, step: WriteStep) {
        self.step_sender.send(step).unwrap();
        settle().await;
    }

    async fn cancel(&mut self, k: u64) {
        let Some(Caller::Sending(caller)) = self.callers.get(&k) else {
            panic!("update {k} is not sending");
        };
        caller.abort();
        settle().await;
        self.callers.get_mut(&k).unwrap().advance();
        self.write(WriteStep::Done).await;
    }

    fn time_out(&mut self, k: u64) {
        let Some(Caller::Waiting(answer)) =
            self.callers.insert(k, Caller::Ended(OutUpdate::TimedOut))
        else {
            panic!("update {k} is not waiting for its answer");
        };
        drop(answer);
    }

    async fn deliver_answer(&mut self) {
        let (request_ids, _) = self.wire.received();
        let update = self.update_of[&request_ids[self.delivered]];
        let answer = messages::encode_request_error(
            Revision::Draft18,
            RequestErrorCode::InternalError,
            &update.to_string(),
        )
        .unwrap();
        self.peer_sender.send(&answer).await.unwrap();
        self.delivered += 1;
        settle().await;
    }

    fn check(&mut self, model: &ModelState) {
        for caller in self.callers.values_mut() {
            caller.advance();
        }
        let out: BTreeMap<u64, OutUpdate> = (1..=N_OUT)
            .map(|k| {
                let out = self
                    .callers
                    .get(&k)
                    .map_or(OutUpdate::Idle, |caller| caller.out(&self.wire));
                (k, out)
            })
            .collect();
        assert_eq!(out, model.out, "the callers");
        let held: Vec<bool> = model
            .waiters
            .iter()
            .map(|k| {
                matches!(
                    model.out[k],
                    OutUpdate::Queued | OutUpdate::Partial | OutUpdate::Waiting
                )
            })
            .collect();
        let waiters = draft18(&self.connection).requests().incoming[&self.publish_request_id]
            .update_waiters
            .receivers_held();
        assert_eq!(
            waiters, held,
            "the update waiters' receivers held, oldest first"
        );
        let (request_ids, unfinished) = self.wire.received();
        let received: Vec<u64> = request_ids.iter().map(|id| self.update_of[id]).collect();
        let (answered, unanswered) = received.split_at(self.answered.min(received.len()));
        assert_eq!(
            unanswered, model.peer_unanswered,
            "updates the peer has not answered"
        );
        assert_eq!(
            &answered[self.delivered.min(answered.len())..],
            model.answers_in_flight,
            "answers in flight"
        );
        let partial = model.out.values().any(|out| *out == OutUpdate::Partial);
        assert_eq!(unfinished, partial || model.torn, "an unfinished message");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WireAnswer {
    Ok { largest_group: Option<u64> },
    Error(RequestErrorCode),
}

/// The scripted peer sends REQUEST_UPDATEs on the request stream of its
/// SUBSCRIBE, and the application answers them.
struct Inbound {
    client: Session,
    _server: Session,
    subscribe: SubscribeHandler,
    server_connection: Arc<Connection>,
    peer_sender: StreamSender,
    peer_read: Arc<Mutex<Vec<Message>>>,
    handlers: BTreeMap<u64, Option<SubscribeUpdateHandler>>,
    arrivals: BTreeMap<u64, Instant>,
    told: BTreeMap<u64, Told>,
}

impl Inbound {
    async fn new() -> Self {
        let (client, server) = in_memory_draft18_sessions().await;
        let (peer_sender, peer_receiver) = raw_draft18_subscribe(
            &server,
            &TrackNamespace::from(["ns"]),
            &TrackName::from("track"),
        )
        .await;
        let SessionEvent::Subscribe(subscribe) = next_event(&client).await else {
            panic!("expected the peer's SUBSCRIBE");
        };
        subscribe.ok(0, ContentExists::False).await.unwrap();
        let peer_read = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(read_all(peer_receiver, peer_read.clone()));
        settle().await;
        Self {
            client,
            server_connection: server.context().connection(),
            _server: server,
            subscribe,
            peer_sender,
            peer_read,
            handlers: BTreeMap::new(),
            arrivals: BTreeMap::new(),
            told: BTreeMap::new(),
        }
    }

    async fn step(&mut self, before: &ModelState, after: &ModelState) {
        match after.action.as_str() {
            "inArrive" => self.arrive(after.j()).await,
            "inAppAnswer" => self.answer(after.j(), before.slots[&after.j()]),
            "inAppDrop" => drop(self.handlers.insert(after.j(), None)),
            "inTimeout" => {
                let deadline = self.arrivals[&after.j()] + CONTROL_MESSAGE_RESPONSE_TIMEOUT;
                tokio::time::sleep_until(deadline).await;
            }
            "inWrite" => {}
            outbound => {
                assert!(
                    outbound.starts_with("out") || outbound == "peerAnswer",
                    "unknown action {outbound}"
                );
                return;
            }
        }
        settle().await;
    }

    async fn arrive(&mut self, j: u64) {
        tokio::time::sleep(ARRIVAL_GAPS[usize::try_from(j - 1).unwrap()]).await;
        let request_id = self.server_connection.control.take_request_id().await;
        let update = messages::encode_request_update(
            Revision::Draft18,
            request_id,
            &request_update(request_id, self.subscribe.request_id()),
        )
        .unwrap();
        self.peer_sender.send(&update).await.unwrap();
        self.arrivals.insert(j, Instant::now());
        let SessionEvent::SubscribeUpdate(handler) = next_event(&self.client).await else {
            panic!("expected REQUEST_UPDATE {j}");
        };
        self.handlers.insert(j, Some(handler));
    }

    fn answer(&mut self, j: u64, slot: Slot) {
        let handler = self.handlers[&j]
            .as_ref()
            .expect("the application holds the update's handler");
        let told = match handler.ok(Some(Location {
            group_id: j,
            object_id: 0,
        })) {
            subscribe::UpdateAnswer::Accepted { largest_told } => {
                assert_eq!(
                    largest_told,
                    slot == Slot::Waiting,
                    "update {j} told the Largest Object"
                );
                Told::Delivered
            }
            subscribe::UpdateAnswer::Failed => Told::TimedOut,
        };
        self.told.insert(j, told);
    }

    fn slot(&self, j: u64) -> Slot {
        match self.handlers.get(&j) {
            None => Slot::NotArrived,
            Some(None) => Slot::Dropped,
            Some(Some(handler)) => match handler
                .answer_slot()
                .expect("a draft-18 update has an answer slot")
                .state()
            {
                SlotState::Waiting => Slot::Waiting,
                SlotState::Answered => Slot::Answered,
                SlotState::TimedOut => Slot::TimedOut,
            },
        }
    }

    fn answers_read(&self) -> Vec<WireAnswer> {
        let read = self.peer_read.lock().unwrap();
        let (subscribe_ok, answers) = read.split_first().expect("the peer read SUBSCRIBE_OK");
        assert!(
            matches!(subscribe_ok, Message::SubscribeOk(_)),
            "{subscribe_ok:?}"
        );
        answers
            .iter()
            .map(|message| match message {
                Message::RequestOk(ok) => WireAnswer::Ok {
                    largest_group: ok.parameters.iter().find_map(|parameter| match parameter {
                        Parameter::LargestObject(location) => Some(location.group_id),
                        _ => None,
                    }),
                },
                Message::RequestError(error) => WireAnswer::Error(error.code),
                other => panic!("the peer read {other:?} on the SUBSCRIBE stream"),
            })
            .collect()
    }

    fn check(&self, model: &ModelState) {
        let slots: BTreeMap<u64, Slot> = (1..=N_IN).map(|j| (j, self.slot(j))).collect();
        assert_eq!(slots, model.slots, "the answer slots");
        let told: BTreeMap<u64, Told> = (1..=N_IN)
            .map(|j| (j, self.told.get(&j).copied().unwrap_or(Told::Nothing)))
            .collect();
        assert_eq!(told, model.told, "what the application was told");
        assert_eq!(
            self.answers_read(),
            expected_answers(model),
            "the answers the peer read"
        );
    }
}

async fn read_all(mut receiver: MessageReceiver, read: Arc<Mutex<Vec<Message>>>) {
    while let Ok(Some(message)) = receiver.receive().await {
        read.lock().unwrap().push(message);
    }
}

/// The code writes an answer as soon as the ones before it are written,
/// where the model waits for `inWrite`.
fn expected_answers(model: &ModelState) -> Vec<WireAnswer> {
    let ready = model
        .pending_answers
        .iter()
        .take_while(|j| model.slots[j] != Slot::Waiting)
        .map(|j| Answer {
            update: *j,
            ok: model.slots[j] != Slot::TimedOut,
        });
    model
        .written
        .iter()
        .copied()
        .chain(ready)
        .map(|answer| match (answer.ok, model.slots[&answer.update]) {
            (false, _) => WireAnswer::Error(RequestErrorCode::Timeout),
            (true, Slot::Answered) => WireAnswer::Ok {
                largest_group: Some(answer.update),
            },
            (true, Slot::Dropped) => WireAnswer::Ok {
                largest_group: None,
            },
            (true, slot) => panic!("an answer for update {} in {slot:?}", answer.update),
        })
        .collect()
}

fn out_state(value: &Value) -> OutUpdate {
    match tag(value) {
        "OIdle" => OutUpdate::Idle,
        "OQueued" => OutUpdate::Queued,
        "OPartial" => OutUpdate::Partial,
        "OWaiting" => OutUpdate::Waiting,
        "OFailed" => OutUpdate::Failed,
        "OCancelled" => OutUpdate::Cancelled,
        "OTimedOut" => OutUpdate::TimedOut,
        "OGot" => OutUpdate::Got(uint(&value["value"])),
        other => panic!("{other} does not occur with PUSH_BEFORE_WRITE"),
    }
}

fn slot_state(value: &Value) -> Slot {
    match tag(value) {
        "SNotArrived" => Slot::NotArrived,
        "SWaiting" => Slot::Waiting,
        "SAnswered" => Slot::Answered,
        "SDropped" => Slot::Dropped,
        "STimedOut" => Slot::TimedOut,
        other => panic!("unknown InSlot {other}"),
    }
}

fn told_state(value: &Value) -> Told {
    match tag(value) {
        "TNothing" => Told::Nothing,
        "TDelivered" => Told::Delivered,
        "TTimedOut" => Told::TimedOut,
        other => panic!("unknown Told {other}"),
    }
}

fn list(value: &Value) -> Vec<u64> {
    value.as_array().unwrap().iter().map(uint).collect()
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    ModelState {
        action: action(state).to_owned(),
        k: nondet(state, "k").map(uint),
        j: nondet(state, "j").map(uint),
        out: map(&s["out"])
            .map(|(k, out)| (uint(k), out_state(out)))
            .collect(),
        waiters: list(&s["waiters"]),
        peer_unanswered: list(&s["peerUnanswered"]),
        answers_in_flight: list(&s["answersInFlight"]),
        torn: boolean(&s["torn"]),
        slots: map(&s["slots"])
            .map(|(j, slot)| (uint(j), slot_state(slot)))
            .collect(),
        told: map(&s["told"])
            .map(|(j, told)| (uint(j), told_state(told)))
            .collect(),
        pending_answers: list(&s["pendingAnswers"]),
        written: s["written"]
            .as_array()
            .unwrap()
            .iter()
            .map(|answer| Answer {
                update: uint(&answer["update"]),
                ok: boolean(&answer["ok"]),
            })
            .collect(),
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let path = trace.path.display();
    let mut outbound = Outbound::new().await;
    outbound.check(&states[0]);
    for (step, after) in states.iter().enumerate().skip(1) {
        eprintln!("{path} outbound step {step}: {}", after.action);
        outbound.step(after).await;
        outbound.check(after);
    }
    drop(outbound);
    let mut inbound = Inbound::new().await;
    inbound.check(&states[0]);
    for (step, pair) in states.windows(2).enumerate() {
        let (before, after) = (&pair[0], &pair[1]);
        eprintln!("{path} inbound step {}: {}", step + 1, after.action);
        inbound.step(before, after).await;
        inbound.check(after);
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
