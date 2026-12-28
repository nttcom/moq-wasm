use std::{
    fmt,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::FutureExt;
use serde_json::Value;
use tokio_util::codec::Decoder;
use tracing::Span;

use super::ControlMessageReceiveTask;
use crate::{
    RequestErrorCode, SessionEvent, TerminationErrorCode,
    modules::{
        moqt::{
            control_plane::{
                control_messages::{
                    control_message_type::ControlMessageType,
                    messages::{
                        go_away::GoAway, subscribe::Subscribe, subscribe_update::SubscribeUpdate,
                    },
                },
                enums::RequestId,
                handler::track_status_handler::TrackStatusHandler,
            },
            domains::{
                connection::{Connection, Lineage},
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver},
            },
            names::{TrackName, TrackNamespace},
            version::{
                self, Version,
                draft14::{
                    ControlChannel, PeerRequests, REQUEST_ID_WINDOW,
                    control_message_decoder::{BiStreamReceiver, ControlMessageDecoder},
                    received_message::ReceivedMessage,
                },
            },
        },
        test_support::{
            in_memory_transports,
            quint_replay::{Trace, action, boolean, int, nondet, tag, traces, var},
            scripted_receive_stream::ScriptedReceiveStream,
            settle,
        },
        transport::{
            transport_connection::BoxedConnection,
            transport_send_stream::{TransportSendError, TransportSendStream},
        },
    },
    object::{GroupOrder, Location},
    subscribe::FilterType,
};

/// The constants of `draft14_inbound_request_id_current`.
const WINDOW: u64 = 8;
const ALLOWED: u64 = 5;

#[derive(Clone, Default)]
struct RecordingSendStream {
    sent: Arc<Mutex<Vec<BytesMut>>>,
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
        self.sent.lock().unwrap().push(buffer.clone());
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

/// One draft-14 connection whose control receive task reads messages the
/// driver scripts and whose send stream records the control messages the task
/// sends. The other end of the in-memory transport reports the local close.
struct Driver {
    _context: Arc<SessionContext>,
    connection: Arc<Connection>,
    server: BoxedConnection,
    sent: Arc<Mutex<Vec<BytesMut>>>,
    to_receive_task: Option<tokio::sync::mpsc::UnboundedSender<Bytes>>,
    events: SessionEventReceiver,
}

impl Driver {
    async fn new(
        is_server: bool,
        first_request_id: RequestId,
        peer_requests: Option<PeerRequests>,
    ) -> Self {
        let (client, server) = in_memory_transports(Version::Draft14, |source| source).await;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let send_stream = RecordingSendStream { sent: sent.clone() };
        let channel = ControlChannel::new(
            crate::modules::moqt::data_plane::stream::bi_stream_sender::BiStreamSender::new(
                Box::new(send_stream),
            ),
            first_request_id,
            REQUEST_ID_WINDOW,
            false,
            REQUEST_ID_WINDOW,
        );
        if let Some(peer_requests) = peer_requests {
            *channel.peer_requests() = peer_requests;
        }
        let (to_receive_task, from_peer) = tokio::sync::mpsc::unbounded_channel();
        let receive_stream = BiStreamReceiver::new(
            Box::new(ScriptedReceiveStream::new(from_peer)),
            ControlMessageDecoder,
        );
        let (event_sender, events) = session_events::channel();
        let connection = Connection::new(
            client,
            version::ControlChannel::Draft14(Box::new(channel)),
            is_server,
            Lineage::first(false),
            event_sender.clone(),
        );
        let context = Arc::new(SessionContext::new(connection, event_sender, false));
        let connection = context.connection();
        let (publish_done_sender, _publish_done_receiver) = tokio::sync::mpsc::unbounded_channel();
        let _task = ControlMessageReceiveTask::run(
            receive_stream,
            Arc::downgrade(&context),
            Arc::downgrade(&connection),
            publish_done_sender,
            Span::current(),
        );
        Self {
            _context: context,
            connection,
            server,
            sent,
            to_receive_task: Some(to_receive_task),
            events,
        }
    }

    fn send(&self, bytes: Bytes) {
        self.to_receive_task.as_ref().unwrap().send(bytes).unwrap();
    }

    fn drain_events(&mut self) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        while let Some(event) = self.events.recv().now_or_never().flatten() {
            events.push(event);
        }
        events
    }

    fn close(&self) -> Option<(Option<u32>, String)> {
        self.server
            .closed()
            .now_or_never()
            .map(|close| (close.code, close.reason))
    }

    fn sent_messages(&self) -> Vec<BytesMut> {
        self.sent.lock().unwrap().clone()
    }

    fn channel(&self) -> &ControlChannel {
        ControlChannel::of(&self.connection)
    }
}

fn encode(message_type: ControlMessageType, payload: BytesMut) -> Bytes {
    crate::wire::encode_control_message(message_type, payload)
        .unwrap()
        .freeze()
}

fn track_status(request_id: RequestId) -> Subscribe {
    Subscribe {
        request_id,
        track_namespace: TrackNamespace::from(["ns"]),
        track_name: TrackName::from("track"),
        subscriber_priority: 128,
        group_order: GroupOrder::Ascending,
        forward: false,
        filter_type: FilterType::LargestObject,
        authorization_tokens: vec![],
        delivery_timeout: None,
        rendezvous_timeout: None,
        trace_context: None,
        new_group_request: None,
    }
}

fn subscribe_update(request_id: RequestId) -> SubscribeUpdate {
    SubscribeUpdate {
        request_id,
        subscription_request_id: 0,
        start_location: Location {
            group_id: 0,
            object_id: 0,
        },
        end_group: 0,
        subscriber_priority: 128,
        forward: false,
        authorization_tokens: vec![],
        delivery_timeout: None,
        new_group_request: None,
    }
}

mod inbound_request_id {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Violation {
        None,
        Parity,
        TooMany,
        Next,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Observed {
        next: i64,
        limit: i64,
        open: Vec<i64>,
        refused: Vec<i64>,
        closed: bool,
        violation: Violation,
        raised_sent: Vec<i64>,
        accepted: Vec<(i64, i64)>,
    }

    struct ModelState {
        action: String,
        id: Option<i64>,
        opens: Option<bool>,
        ending: Option<i64>,
        next: i64,
        limit: i64,
        open: Vec<i64>,
        refused: Vec<i64>,
        closed: bool,
        violation: Violation,
        raised_sent: Vec<i64>,
        accepted: Vec<(i64, i64)>,
    }

    fn violation_of(value: &Value) -> Violation {
        match tag(value) {
            "VNone" => Violation::None,
            "VParity" => Violation::Parity,
            "VTooMany" => Violation::TooMany,
            "VNotNext" => Violation::Next,
            other => panic!("unknown Violation {other}"),
        }
    }

    fn list_of_ints(value: &Value) -> Vec<i64> {
        value.as_array().unwrap().iter().map(int).collect()
    }

    fn accepted_of(value: &Value) -> Vec<(i64, i64)> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| (int(&entry["id"]), int(&entry["limit"])))
            .collect()
    }

    fn model_state(state: &Value) -> ModelState {
        let s = var(state, "s");
        ModelState {
            action: action(state).to_owned(),
            id: nondet(state, "id").map(int),
            opens: nondet(state, "opens").map(boolean),
            ending: nondet(state, "ending").map(int),
            next: int(&s["next"]),
            limit: int(&s["limit"]),
            open: sorted(list_of_ints(&s["open"]["#set"])),
            refused: list_of_ints(&s["refused"]),
            closed: boolean(&s["closed"]),
            violation: violation_of(&s["violation"]),
            raised_sent: list_of_ints(&s["raisedSent"]),
            accepted: accepted_of(&s["accepted"]),
        }
    }

    fn sorted(mut ids: Vec<i64>) -> Vec<i64> {
        ids.sort_unstable();
        ids
    }

    struct Replay {
        driver: Driver,
        accepted: Vec<(i64, i64)>,
        refused: Vec<i64>,
        /// Keep the delivered handlers alive, so a request ends only when the
        /// model ends it.
        handlers: Vec<TrackStatusHandler>,
    }

    impl Replay {
        async fn new() -> Self {
            // The server side receives the client's requests, whose first ID is 0.
            let driver = Driver::new(true, 1, Some(PeerRequests::new(0, WINDOW, ALLOWED))).await;
            *driver.channel().max_request_id_sent.lock().await = WINDOW;
            Self {
                driver,
                accepted: Vec::new(),
                refused: Vec::new(),
                handlers: Vec::new(),
            }
        }

        fn observe(&self) -> Observed {
            let channel = self.driver.channel();
            let next = i64::try_from(channel.peer_requests().next).unwrap();
            let limit = i64::try_from(channel.peer_requests().limit()).unwrap();
            let (closed, violation) = match self.driver.close() {
                None => (false, Violation::None),
                Some((code, reason)) => {
                    let parity = |code: Option<u32>| {
                        code == Some(
                            Version::Draft14
                                .termination_code(TerminationErrorCode::InvalidRequestId),
                        ) && reason == "Request ID has the parity of the other endpoint"
                    };
                    let too_many = |code: Option<u32>| {
                        code == Some(
                            Version::Draft14
                                .termination_code(TerminationErrorCode::TooManyRequests),
                        ) && reason == "Request ID reaches the Maximum Request ID"
                    };
                    let not_next = |code: Option<u32>| {
                        code == Some(
                            Version::Draft14
                                .termination_code(TerminationErrorCode::InvalidRequestId),
                        ) && reason == "Request ID is not the next expected one"
                    };
                    let violation = if parity(code) {
                        Violation::Parity
                    } else if too_many(code) {
                        Violation::TooMany
                    } else if not_next(code) {
                        Violation::Next
                    } else {
                        panic!("unexpected close for request id violation: {code:?} {reason:?}")
                    };
                    (true, violation)
                }
            };
            let raised_sent = self
                .driver
                .sent_messages()
                .into_iter()
                .filter_map(|mut frame| {
                    match ControlMessageDecoder.decode(&mut frame).unwrap().unwrap() {
                        ReceivedMessage::MaxRequestId(max_request_id) => {
                            Some(i64::try_from(max_request_id.request_id).unwrap())
                        }
                        ReceivedMessage::TrackStatusError(_) => None,
                        other => panic!("unexpected control message sent: {other:?}"),
                    }
                })
                .collect();
            let open = sorted(
                channel
                    .peer_requests()
                    .open()
                    .keys()
                    .map(|id| i64::try_from(*id).unwrap())
                    .collect(),
            );
            Observed {
                next,
                limit,
                open,
                refused: self.refused.clone(),
                closed,
                violation,
                raised_sent,
                accepted: self.accepted.clone(),
            }
        }

        async fn step(&mut self, after: &ModelState) {
            let Some(id) = after.id else {
                let ending = after.ending.expect("a step receives or ends a request");
                let handler = self
                    .handlers
                    .iter()
                    .find(|handler| handler.request_id() as i64 == ending)
                    .expect("the model ends an open request");
                handler
                    .error(RequestErrorCode::InternalError, "ended".to_string())
                    .await
                    .unwrap();
                settle().await;
                return;
            };
            let limit_before = self.driver.channel().peer_requests().limit() as i64;
            let opens = after.opens.expect("a receive picks what it opens");
            let message = if opens {
                encode(
                    ControlMessageType::TrackStatus,
                    track_status(id as RequestId).encode().unwrap(),
                )
            } else {
                encode(
                    ControlMessageType::SubscribeUpdate,
                    subscribe_update(id as RequestId).encode().unwrap(),
                )
            };
            let accepted_before = self.accepted.len();
            self.driver.send(message);
            settle().await;
            for event in self.driver.drain_events() {
                match event {
                    SessionEvent::TrackStatus(handler) => {
                        self.handlers.push(handler.clone());
                        self.accepted
                            .push((handler.request_id() as i64, limit_before));
                    }
                    SessionEvent::SubscribeUpdate(_) => {
                        self.accepted.push((id, limit_before));
                    }
                    SessionEvent::ProtocolViolation() => {}
                    other => panic!("unexpected session event: {other:?}"),
                }
            }
            // A refused request reaches no handler.
            if self.driver.close().is_none() && self.accepted.len() == accepted_before {
                self.accepted.push((id, limit_before));
                self.refused.push(id);
            }
        }
    }

    impl ModelState {
        fn observed(&self) -> Observed {
            Observed {
                next: self.next,
                limit: self.limit,
                open: self.open.clone(),
                refused: self.refused.clone(),
                closed: self.closed,
                violation: self.violation,
                raised_sent: self.raised_sent.clone(),
                accepted: self.accepted.clone(),
            }
        }
    }

    async fn replay(trace: &Trace) {
        let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
        let mut replay = Replay::new().await;
        assert_eq!(
            replay.observe(),
            states[0].observed(),
            "{}: the initial state",
            trace.path.display()
        );
        for (index, pair) in states.windows(2).enumerate() {
            let [before, after] = pair else {
                unreachable!("windows of two states")
            };
            let expected = if after.ending.is_some() {
                "end"
            } else {
                "receive"
            };
            assert_eq!(after.action, expected);
            replay.step(after).await;
            assert_eq!(
                replay.observe(),
                after.observed(),
                "{} step {}: receive {:?} end {:?} (after {:?})",
                trace.path.display(),
                index + 1,
                after.id,
                after.ending,
                before.action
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
}

mod goaway_received {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Phase {
        NotReceived,
        Received,
        Violation,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Reason {
        None,
        SecondGoAway,
        ServerUri,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Observed {
        phase: Phase,
        flag: bool,
        events: i64,
        received_messages: i64,
        accepted_uri: bool,
        closed: bool,
        reason: Reason,
    }

    struct ModelState {
        action: String,
        uri_non_empty: Option<bool>,
        phase: Phase,
        flag: bool,
        events: i64,
        received_messages: i64,
        accepted_uri: bool,
        closed: bool,
        reason: Reason,
    }

    fn phase_of(value: &Value) -> Phase {
        match tag(value) {
            "NotReceived" => Phase::NotReceived,
            "Received" => Phase::Received,
            "Violation" => Phase::Violation,
            other => panic!("unknown Phase {other}"),
        }
    }

    fn reason_of(value: &Value) -> Reason {
        match tag(value) {
            "RNone" => Reason::None,
            "RSecondGoAway" => Reason::SecondGoAway,
            "RServerUri" => Reason::ServerUri,
            other => panic!("unknown Reason {other}"),
        }
    }

    fn model_state(state: &Value) -> ModelState {
        let s = var(state, "s");
        ModelState {
            action: action(state).to_owned(),
            uri_non_empty: nondet(state, "uri").map(boolean),
            phase: phase_of(&s["phase"]),
            flag: boolean(&s["flag"]),
            events: int(&s["events"]),
            received_messages: int(&s["receivedMessages"]),
            accepted_uri: boolean(&s["acceptedUri"]),
            closed: boolean(&s["closed"]),
            reason: reason_of(&s["reason"]),
        }
    }

    struct Replay {
        driver: Driver,
        go_away_events: i64,
        received_messages: i64,
        accepted_uri: bool,
    }

    impl Replay {
        async fn new(is_server: bool) -> Self {
            Self {
                driver: Driver::new(is_server, if is_server { 1 } else { 0 }, None).await,
                go_away_events: 0,
                received_messages: 0,
                accepted_uri: false,
            }
        }

        fn observe(&self) -> Observed {
            let flag = self.driver.connection.go_away_received();
            let (closed, reason) = match self.driver.close() {
                None => (false, Reason::None),
                Some((code, reason)) => {
                    let protocol_violation = code
                        == Some(
                            Version::Draft14
                                .termination_code(TerminationErrorCode::ProtocolViolation),
                        );
                    assert!(
                        protocol_violation,
                        "a GOAWAY violation closes with PROTOCOL_VIOLATION, got {code:?}"
                    );
                    let reason = match reason.as_str() {
                        "received a second GOAWAY" => Reason::SecondGoAway,
                        "GOAWAY sent to a server carries a New Session URI" => Reason::ServerUri,
                        other => panic!("unexpected GOAWAY violation reason: {other:?}"),
                    };
                    (true, reason)
                }
            };
            let phase = if closed {
                Phase::Violation
            } else if flag {
                Phase::Received
            } else {
                Phase::NotReceived
            };
            Observed {
                phase,
                flag,
                events: self.go_away_events,
                received_messages: self.received_messages,
                accepted_uri: self.accepted_uri,
                closed,
                reason,
            }
        }

        async fn step(&mut self, after: &ModelState) {
            let uri = if after.uri_non_empty.expect("each step picks the URI") {
                "https://relay.example/next"
            } else {
                ""
            };
            let bytes = encode(
                ControlMessageType::GoAway,
                GoAway::new(uri.to_string()).encode().unwrap(),
            );
            self.driver.send(bytes);
            settle().await;
            self.received_messages += 1;
            for event in self.driver.drain_events() {
                match event {
                    SessionEvent::GoAway(handler) => {
                        self.go_away_events += 1;
                        if !handler.new_session_uri().is_empty() {
                            self.accepted_uri = true;
                        }
                    }
                    SessionEvent::ProtocolViolation() => {}
                    other => panic!("unexpected session event: {other:?}"),
                }
            }
        }
    }

    impl ModelState {
        fn observed(&self) -> Observed {
            Observed {
                phase: self.phase,
                flag: self.flag,
                events: self.events,
                received_messages: self.received_messages,
                accepted_uri: self.accepted_uri,
                closed: self.closed,
                reason: self.reason,
            }
        }
    }

    async fn replay(trace: &Trace) {
        let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
        // mbt.sh writes each instance's traces to a directory named after it.
        let is_server = trace
            .path
            .parent()
            .and_then(|dir| dir.file_name())
            .is_some_and(|name| name.to_string_lossy().ends_with("_server"));
        let mut replay = Replay::new(is_server).await;
        assert_eq!(
            replay.observe(),
            states[0].observed(),
            "{}: the initial state",
            trace.path.display()
        );
        for (index, pair) in states.windows(2).enumerate() {
            let [_, after] = pair else {
                unreachable!("windows of two states")
            };
            assert_eq!(after.action, "step");
            replay.step(after).await;
            assert_eq!(
                replay.observe(),
                after.observed(),
                "{} step {}: receive uri_non_empty={:?}",
                trace.path.display(),
                index + 1,
                after.uri_non_empty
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
}
