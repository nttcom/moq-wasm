use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::FutureExt;
use quint_replay::{Step, replay_all};
use serde::Deserialize;
use tokio::sync::Notify;
use tokio_util::codec::Decoder;
use tracing::{Span, subscriber::DefaultGuard};

use super::{
    ControlChannel, Entry, InflightRequests, MAX_ABANDONED_REQUESTS, PendingResponse,
    REQUEST_ID_WINDOW, ReceivedResponse, RegisteredSender,
    control_message_decoder::{BiStreamReceiver, ControlMessageDecoder},
    received_message::ReceivedMessage,
    tests::track_status,
};
use crate::{
    RequestFailure, Session,
    modules::{
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::{
                    control_message_type::ControlMessageType,
                    messages::{
                        max_request_id::MaxRequestId, parameters::content_exists::ContentExists,
                        request_error::RequestError, subscribe_ok::SubscribeOk,
                    },
                },
                enums::ResponseMessage,
            },
            data_plane::stream::bi_stream_sender::BiStreamSender,
            domains::{
                connection::{Connection, Lineage},
                session_context::SessionContext,
                session_events,
            },
            version::{
                self, CONTROL_MESSAGE_RESPONSE_TIMEOUT, ControlReceiver, OutgoingRequest, Version,
            },
        },
        test_support::{
            CapturedTelemetry, SETTLED, capture_warnings, in_memory_transports,
            scripted_receive_stream::ScriptedReceiveStream, settle, within,
        },
        transport::{
            transport_connection::BoxedConnection,
            transport_send_stream::{TransportSendError, TransportSendStream},
        },
    },
    object::GroupOrder,
};

// The constants of `draft14_requests_current`.
const MAX_ID: i64 = 3;
const INITIAL_LIMIT: i64 = 1;
const MAX_ABANDONED: usize = 1;
/// Requests abandoned before the replay, so that the code closes the session
/// on the same abandoned request as the model.
const PREFILLED: i64 = (MAX_ABANDONED_REQUESTS - MAX_ABANDONED) as i64;
const WITHDRAWAL: &str = "discarding the response of an abandoned request";

/// The wire Request ID of the model's `id`: this side's IDs step by 2 from 0,
/// after the prefilled ones.
fn wire_id(id: i64) -> u64 {
    u64::try_from(2 * (PREFILLED + id)).unwrap()
}

/// The model's Request ID of a wire one, negative for a prefilled request.
fn model_id(wire_id: u64) -> i64 {
    i64::try_from(wire_id / 2).unwrap() - PREFILLED
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum CallerState {
    #[serde(rename = "CIdle")]
    Idle,
    #[serde(rename = "CBlocked")]
    Blocked,
    #[serde(rename = "CWriting")]
    Writing(i64),
    #[serde(rename = "CWritingPartial")]
    WritingPartial(i64),
    #[serde(rename = "CAwaiting")]
    Awaiting(i64),
    #[serde(rename = "CDropping")]
    Dropping(i64),
    #[serde(rename = "CHasResponse")]
    HasResponse { id: i64, ok: bool },
    /// A response is in the caller's receiver, but the model's `receive` did
    /// not hand it to the caller.
    Undelivered(i64),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum EntryState {
    Waiting(String),
    Abandoned,
}

/// A response on the wire to this side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
struct Answer {
    id: i64,
    ok: bool,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observed {
    callers: BTreeMap<String, CallerState>,
    /// The caller holding `request_ids`, or empty.
    holder: String,
    /// `OutgoingRequestIds`, which only the holder sees while it is held.
    next_id: i64,
    blocked_on: i64,
    peer_limit: i64,
    blocked_sent: Vec<i64>,
    inflight: BTreeMap<i64, EntryState>,
    stream_closed: bool,
    send_broken: bool,
    wire: Vec<i64>,
    torn: bool,
    to_us: Vec<Answer>,
    answered: BTreeSet<i64>,
    ok_received: BTreeSet<i64>,
    accepted: BTreeSet<i64>,
    withdrawn: BTreeMap<i64, usize>,
    closed_abandoned: bool,
    closed_unknown: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Message {
    TrackStatus(u64),
    RequestsBlocked(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Being written; a stalled request stays here with part of it written.
    Partial,
    Written,
    Failed,
    /// Dropped while partly written.
    Torn,
}

#[derive(Debug, Default)]
struct ControlStreamState {
    sent: Vec<(Message, Outcome)>,
    broken: bool,
    /// The next request is written in part and waits for `resume`.
    stall_requests: bool,
}

/// The send side of the control stream: writes whole messages, stalls a
/// request partway when the driver asks, and fails every write once broken.
#[derive(Clone, Default)]
struct ScriptedSendStream {
    state: Arc<Mutex<ControlStreamState>>,
    resume: Arc<Notify>,
}

impl fmt::Debug for ScriptedSendStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptedSendStream").finish_non_exhaustive()
    }
}

impl ScriptedSendStream {
    fn state(&self) -> std::sync::MutexGuard<'_, ControlStreamState> {
        self.state.lock().unwrap()
    }

    fn set_outcome(&self, index: usize, outcome: Outcome) {
        self.state().sent[index].1 = outcome;
    }
}

/// Marks a partly written message torn if its write is dropped.
struct PartialWrite {
    stream: ScriptedSendStream,
    index: usize,
}

impl Drop for PartialWrite {
    fn drop(&mut self) {
        let mut state = self.stream.state();
        if state.sent[self.index].1 == Outcome::Partial {
            state.sent[self.index].1 = Outcome::Torn;
        }
    }
}

fn decoded(buffer: &BytesMut) -> Message {
    let mut bytes = buffer.clone();
    match ControlMessageDecoder.decode(&mut bytes).unwrap().unwrap() {
        ReceivedMessage::TrackStatus(request) => Message::TrackStatus(request.request_id),
        ReceivedMessage::RequestsBlocked(blocked) => {
            Message::RequestsBlocked(blocked.maximum_request_id)
        }
        other => panic!("the session under test sends no {other:?}"),
    }
}

#[async_trait]
impl TransportSendStream for ScriptedSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        let message = decoded(buffer);
        let (index, stall) = {
            let mut state = self.state();
            state.sent.push((message, Outcome::Partial));
            let stall =
                matches!(message, Message::TrackStatus(_)) && state.stall_requests && !state.broken;
            (state.sent.len() - 1, stall)
        };
        let partial = stall.then(|| PartialWrite {
            stream: self.clone(),
            index,
        });
        if partial.is_some() {
            self.resume.notified().await;
        }
        let broken = self.state().broken;
        let outcome = if broken {
            Outcome::Failed
        } else {
            Outcome::Written
        };
        self.set_outcome(index, outcome);
        drop(partial);
        if broken {
            return Err(TransportSendError::ConnectionLost {
                reason: "the model fails the write".into(),
            });
        }
        Ok(())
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

fn encoded(message_type: ControlMessageType, payload: anyhow::Result<BytesMut>) -> Bytes {
    crate::wire::encode_control_message(message_type, payload.unwrap())
        .unwrap()
        .freeze()
}

fn response(id: i64, ok: bool) -> Bytes {
    let request_id = wire_id(id);
    if ok {
        let track_status_ok = SubscribeOk {
            request_id,
            track_alias: 0,
            expires: 0,
            group_order: GroupOrder::Ascending,
            content_exists: ContentExists::False,
            track_properties: Default::default(),
        };
        encoded(ControlMessageType::TrackStatusOk, track_status_ok.encode())
    } else {
        let error = RequestError {
            request_id,
            error_code: 0,
            reason_phrase: String::new(),
        };
        encoded(ControlMessageType::TrackStatusError, error.encode())
    }
}

type Requesting = Pin<Box<dyn Future<Output = Result<PendingResponse, RequestFailure>>>>;

enum Stage {
    Idle,
    /// `reserve_request_id` and `send_request`: blocked or writing.
    Requesting(Requesting),
    Awaiting(PendingResponse),
    /// The receiver is dropped and `RegisteredSender` not yet.
    Dropping {
        _registration: RegisteredSender,
    },
    HasResponse(ReceivedResponse),
}

struct Caller {
    stage: Stage,
    /// The Request ID `reserve_request_id` gave the current request.
    reserved: Arc<Mutex<Option<u64>>>,
}

impl Caller {
    fn reserved(&self) -> Option<i64> {
        self.reserved.lock().unwrap().map(model_id)
    }
}

/// A caller of `reserve_request_id` + `send_request` with TRACK_STATUS, whose
/// late success is discarded (`handle_late_response`), so the receive task
/// never waits for the control stream.
fn request(connection: Arc<Connection>, reserved: Arc<Mutex<Option<u64>>>) -> Requesting {
    *reserved.lock().unwrap() = None;
    Box::pin(async move {
        let channel = ControlChannel::of(&connection);
        let reservation = channel.reserve_request_id().await?;
        let request_id = reservation.request_id().get();
        *reserved.lock().unwrap() = Some(request_id);
        let request = OutgoingRequest::TrackStatus(track_status(request_id));
        channel
            .send_request(&connection, reservation, request)
            .await
    })
}

/// Polls `future` until the session settles; `None` while it is pending.
async fn drive<T>(future: &mut Pin<Box<dyn Future<Output = T>>>) -> Option<T> {
    tokio::time::timeout(SETTLED, future).await.ok()
}

#[derive(Default)]
struct Peer {
    to_us: VecDeque<Answer>,
    answered: BTreeSet<i64>,
    ok_received: BTreeSet<i64>,
    accepted: BTreeSet<i64>,
}

struct Driver {
    _session: Session,
    connection: Arc<Connection>,
    /// The peer's end of the transport, which sees the session close.
    server: BoxedConnection,
    control: ScriptedSendStream,
    to_receive_task: Option<tokio::sync::mpsc::UnboundedSender<Bytes>>,
    telemetry: CapturedTelemetry,
    _telemetry_guard: DefaultGuard,
    callers: BTreeMap<String, Caller>,
    /// Releases the control stream, which the driver holds so that a request
    /// waits for it with no byte written (`CWriting`).
    held: Option<tokio::sync::oneshot::Sender<()>>,
    peer: Peer,
}

impl quint_replay::Driver for Driver {
    type State = Observed;

    async fn new(_index: usize, steps: &[Step<Observed>]) -> Self {
        let (telemetry, telemetry_guard) = capture_warnings();
        let (client, server) = in_memory_transports(Version::Draft14, |source| source).await;
        let control = ScriptedSendStream::default();
        let channel = ControlChannel::new(
            BiStreamSender::new(Box::new(control.clone())),
            0,
            wire_id(INITIAL_LIMIT),
            false,
            REQUEST_ID_WINDOW,
        );
        let (to_receive_task, from_peer) = tokio::sync::mpsc::unbounded_channel();
        let receive_stream = BiStreamReceiver::new(
            Box::new(ScriptedReceiveStream::new(from_peer)),
            ControlMessageDecoder,
        );
        let (event_sender, event_receiver) = session_events::channel();
        let connection = Connection::new(
            client,
            version::ControlChannel::Draft14(Box::new(channel)),
            false,
            Lineage::first(false),
            event_sender.clone(),
        );
        let session = Session::new(
            ControlReceiver::Draft14(receive_stream),
            SessionContext::new(connection, event_sender, false),
            event_receiver,
            None,
            None,
            Span::current(),
        );
        let connection = session.context().connection();
        for _ in 0..PREFILLED {
            let pending = within(request(connection.clone(), Arc::default())).await;
            drop(pending.unwrap());
        }
        control.state().sent.clear();
        Self {
            _session: session,
            connection,
            server,
            control,
            to_receive_task: Some(to_receive_task),
            telemetry,
            _telemetry_guard: telemetry_guard,
            callers: (steps[0].state.callers.keys().cloned())
                .map(|name| {
                    let caller = Caller {
                        stage: Stage::Idle,
                        reserved: Arc::default(),
                    };
                    (name, caller)
                })
                .collect(),
            held: None,
            peer: Peer::default(),
        }
    }

    async fn step(&mut self, before: &Observed, step: &Step<Observed>) {
        // Only a caller's action picks one.
        let name: String = step.try_pick("c").unwrap_or_default();
        let name = name.as_str();
        let was = before.callers.get(name);
        match step.action.as_str() {
            "reserve" => {
                if step.state.callers[name] != CallerState::Blocked {
                    self.hold_control_stream().await;
                }
                let reserved = self.caller(name).reserved.clone();
                let mut requesting = request(self.connection.clone(), reserved);
                let reserved = drive(&mut requesting).await;
                assert!(reserved.is_none(), "the request passed its wait");
                self.caller(name).stage = Stage::Requesting(requesting);
            }
            "unblock" => {
                self.hold_control_stream().await;
                let reserved = drive(self.requesting(name)).await;
                assert!(reserved.is_none(), "the request passed the held stream");
            }
            "reserveTimeout" => {
                let Stage::Requesting(requesting) = self.take_stage(name) else {
                    panic!("{name} is not blocked");
                };
                let timeout = CONTROL_MESSAGE_RESPONSE_TIMEOUT + SETTLED;
                let reserved = tokio::time::timeout(timeout, requesting).await;
                assert!(matches!(reserved, Ok(Err(RequestFailure::Timeout))));
            }
            "writeSome" => {
                self.control.state().stall_requests = true;
                self.continue_write(was.unwrap());
                let written = drive(self.requesting(name)).await;
                assert!(written.is_none(), "the stalled write completed");
            }
            "writeDone" => {
                self.control.state().stall_requests = false;
                self.continue_write(was.unwrap());
                let Some(Ok(pending)) = drive(self.requesting(name)).await else {
                    panic!("the write of {name} did not complete");
                };
                self.caller(name).stage = Stage::Awaiting(pending);
            }
            "writeFail" => {
                self.control.state().broken = true;
                self.continue_write(was.unwrap());
                let failed = drive(self.requesting(name)).await;
                assert!(matches!(failed, Some(Err(_))), "the write did not fail");
                self.caller(name).stage = Stage::Idle;
            }
            "cancelWrite" => {
                drop(self.take_stage(name));
                settle().await;
                self.continue_write(was.unwrap());
            }
            "dropReceiver" => {
                let Stage::Awaiting(PendingResponse {
                    receiver,
                    registered,
                }) = self.take_stage(name)
                else {
                    panic!("{name} awaits no response");
                };
                drop(receiver);
                self.caller(name).stage = Stage::Dropping {
                    _registration: registered,
                };
            }
            "dropRegistration" | "dropResponse" => drop(self.take_stage(name)),
            "senderGone" => {
                let Stage::Awaiting(pending) = self.take_stage(name) else {
                    panic!("{name} awaits no response");
                };
                let failed = pending.response().now_or_never();
                assert!(
                    matches!(failed, Some(Err(RequestFailure::SessionClosed(None)))),
                    "the response of {name} did not fail"
                );
            }
            "accept" => {
                let Stage::HasResponse(response) = self.take_stage(name) else {
                    panic!("{name} has no response");
                };
                if let ResponseMessage::TrackStatusOk(ok) = response.accept() {
                    self.peer.accepted.insert(model_id(ok.request_id));
                }
            }
            "peerRespond" => {
                let (id, ok) = (step.pick("id"), step.pick("ok"));
                self.peer.to_us.push_back(Answer { id, ok });
                self.peer.answered.insert(id);
            }
            "peerRaiseLimit" => {
                let limit = wire_id(step.state.peer_limit);
                let raise = encoded(
                    ControlMessageType::MaxRequestId,
                    MaxRequestId::new(limit).encode(),
                );
                self.to_peer(raise);
            }
            "receive" => self.receive(&step.state).await,
            "streamEnd" => {
                self.to_receive_task = None;
                self.peer.to_us.clear();
            }
            other => panic!("unknown action {other}"),
        }
        settle().await;
    }

    async fn check(&mut self, model: &Observed) {
        assert_eq!(self.observed(model), *model);
    }
}

impl Driver {
    fn caller(&mut self, name: &str) -> &mut Caller {
        self.callers.get_mut(name).unwrap()
    }

    fn take_stage(&mut self, name: &str) -> Stage {
        std::mem::replace(&mut self.caller(name).stage, Stage::Idle)
    }

    fn requesting(&mut self, name: &str) -> &mut Requesting {
        let Stage::Requesting(requesting) = &mut self.caller(name).stage else {
            panic!("{name} is not requesting");
        };
        requesting
    }

    async fn hold_control_stream(&mut self) {
        let connection = self.connection.clone();
        let (release, released) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _held = ControlChannel::of(&connection).hold_send_stream().await;
            let _ = released.await;
        });
        settle().await;
        self.held = Some(release);
    }

    /// Lets the write of a caller in state `before` go on: releases the held
    /// control stream, or the rest of a stalled message.
    fn continue_write(&mut self, before: &CallerState) {
        match before {
            CallerState::Writing(_) => {
                let held = self
                    .held
                    .take()
                    .expect("the driver holds the control stream");
                held.send(()).unwrap();
            }
            CallerState::WritingPartial(_) => self.control.resume.notify_one(),
            other => panic!("the model writes for a caller in {other:?}"),
        }
    }

    fn to_peer(&self, bytes: Bytes) {
        let to_receive_task = self.to_receive_task.as_ref().unwrap();
        to_receive_task.send(bytes).unwrap();
    }

    async fn receive(&mut self, after: &Observed) {
        let Answer { id, ok } = self.peer.to_us.pop_front().unwrap();
        if ok {
            self.peer.ok_received.insert(id);
        }
        self.to_peer(response(id, ok));
        settle().await;
        let handed = after
            .callers
            .iter()
            .find(|(name, state)| {
                **state == CallerState::HasResponse { id, ok }
                    && matches!(self.callers[*name].stage, Stage::Awaiting(_))
            })
            .map(|(name, _)| name.clone());
        if let Some(name) = handed {
            let Stage::Awaiting(pending) = self.take_stage(&name) else {
                unreachable!("found awaiting")
            };
            let Some(Ok(response)) = pending.response().now_or_never() else {
                panic!("the response did not reach {name}");
            };
            self.caller(&name).stage = Stage::HasResponse(response);
        }
    }

    fn caller_state(&self, caller: &Caller) -> CallerState {
        let reserved = caller.reserved();
        match &caller.stage {
            Stage::Idle => CallerState::Idle,
            Stage::Requesting(_) => match reserved {
                None => CallerState::Blocked,
                Some(id) if self.stalled() == Some(wire_id(id)) => CallerState::WritingPartial(id),
                Some(id) => CallerState::Writing(id),
            },
            Stage::Awaiting(pending) if !pending.receiver.is_empty() => {
                CallerState::Undelivered(reserved.unwrap())
            }
            Stage::Awaiting(_) => CallerState::Awaiting(reserved.unwrap()),
            Stage::Dropping { .. } => CallerState::Dropping(reserved.unwrap()),
            Stage::HasResponse(response) => match response.message() {
                ResponseMessage::TrackStatusOk(ok) => CallerState::HasResponse {
                    id: model_id(ok.request_id),
                    ok: true,
                },
                ResponseMessage::TrackStatusError(error) => CallerState::HasResponse {
                    id: model_id(error.request_id),
                    ok: false,
                },
                other => panic!("a response to TRACK_STATUS: {other:?}"),
            },
        }
    }

    fn stalled(&self) -> Option<u64> {
        let state = self.control.state();
        state
            .sent
            .iter()
            .find_map(|(message, outcome)| match message {
                Message::TrackStatus(request_id) if *outcome == Outcome::Partial => {
                    Some(*request_id)
                }
                _ => None,
            })
    }

    fn closed_with(&self, code: TerminationErrorCode) -> bool {
        let close = self.server.closed().now_or_never();
        close.is_some_and(|close| close.code == Some(Version::Draft14.termination_code(code)))
    }

    fn observed(&self, model: &Observed) -> Observed {
        let callers: BTreeMap<String, CallerState> = self
            .callers
            .iter()
            .map(|(name, caller)| (name.clone(), self.caller_state(caller)))
            .collect();
        let channel = ControlChannel::of(&self.connection);
        let (holder, next_id, blocked_on) = match channel.request_ids.try_lock() {
            Ok(ids) => {
                let blocked_on = ids.blocked.map_or(-1, model_id);
                (String::new(), model_id(ids.next), blocked_on)
            }
            Err(_) => {
                let mut requesting = self
                    .callers
                    .iter()
                    .filter(|(_, caller)| matches!(caller.stage, Stage::Requesting(_)));
                let (name, _) = requesting.next().expect("a caller holds request_ids");
                assert!(requesting.next().is_none(), "two callers request at once");
                (name.clone(), model.next_id, model.blocked_on)
            }
        };
        let (inflight, stream_closed) = match &*channel.inflight_requests.lock().unwrap() {
            InflightRequests::Open(requests) => (
                requests
                    .iter()
                    .map(|(request_id, entry)| (model_id(request_id.get()), entry))
                    .filter(|(id, _)| *id >= 0)
                    .map(|(id, entry)| (id, self.entry_state(id, entry)))
                    .collect(),
                false,
            ),
            InflightRequests::Closed => (BTreeMap::new(), true),
        };
        let control = self.control.state();
        let limit = *channel.peer_request_id_limit.borrow();
        Observed {
            callers,
            holder,
            next_id,
            blocked_on,
            peer_limit: model_id(limit.min(wire_id(MAX_ID))),
            blocked_sent: control
                .sent
                .iter()
                .filter_map(|(message, _)| match message {
                    Message::RequestsBlocked(limit) => Some(model_id(*limit)),
                    Message::TrackStatus(_) => None,
                })
                .collect(),
            inflight,
            stream_closed,
            send_broken: control.broken,
            wire: control
                .sent
                .iter()
                .filter_map(|(message, outcome)| match (message, outcome) {
                    (Message::TrackStatus(request_id), Outcome::Written) => {
                        Some(model_id(*request_id))
                    }
                    _ => None,
                })
                .collect(),
            torn: control
                .sent
                .iter()
                .any(|(_, outcome)| *outcome == Outcome::Torn),
            to_us: self.peer.to_us.iter().copied().collect(),
            answered: self.peer.answered.clone(),
            ok_received: self.peer.ok_received.clone(),
            accepted: self.peer.accepted.clone(),
            withdrawn: self.withdrawn(),
            closed_abandoned: self.closed_with(TerminationErrorCode::ControlMessageTimeout),
            closed_unknown: self.closed_with(TerminationErrorCode::ProtocolViolation),
        }
    }

    fn entry_state(&self, id: i64, entry: &Entry) -> EntryState {
        match entry {
            Entry::Waiting { .. } => {
                let owner = self.callers.iter().find(|(_, caller)| {
                    !matches!(caller.stage, Stage::Idle) && caller.reserved() == Some(id)
                });
                EntryState::Waiting(owner.map(|(name, _)| name.clone()).unwrap_or_default())
            }
            Entry::Abandoned { .. } => EntryState::Abandoned,
        }
    }

    /// The successes `handle_late_response` discarded, per Request ID.
    fn withdrawn(&self) -> BTreeMap<i64, usize> {
        let mut withdrawn: BTreeMap<i64, usize> = (0..MAX_ID).map(|id| (id, 0)).collect();
        let events = self.telemetry.events(WITHDRAWAL);
        for event in &events {
            let success = event
                .field("response")
                .is_some_and(|response| response.starts_with("TrackStatusOk"));
            if success {
                let request_id = event.field("request_id").unwrap().parse().unwrap();
                *withdrawn.entry(model_id(request_id)).or_default() += 1;
            }
        }
        withdrawn
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
