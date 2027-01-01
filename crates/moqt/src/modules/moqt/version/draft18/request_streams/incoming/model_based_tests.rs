//! Replays `docs/architecture/moqt/models/draft18_incoming_request.qnt` on the
//! request stream task of a draft-18 server session. The test is the peer, which
//! writes on a bare QMux stream; the application, which answers through the
//! event handlers; and every other request of the track, which it makes in the
//! session's registry.
//!
//! Two model states cannot be reached by timing alone:
//! - `waitRecheck`: a release wakes the waiting task, which runs only once the
//!   test awaits, so the test awaits nothing until the model rechecks.
//! - `prefetchNext`: the test keeps the session's event queue full from the
//!   admission on, so the task takes no prefetched message until then.

mod model;
mod peer;

use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use bytes::BytesMut;
use futures::FutureExt;
use quint_replay::{Driver, Step, assert_eq};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

use self::model::{
    EXT_OPP, EXT_SAME, K_FETCH, K_PUB, K_PUB_NS, K_SUB, K_SUB_NS, K_SUB_TRACKS, K_TS, Model, Msg,
    Phase, Response, Role, SendEnd, Violation,
};
use super::DUPLICATE_SUBSCRIPTION_WAIT;
use crate::{
    Session, SessionEvent, TerminationErrorCode,
    modules::{
        in_memory_sessions::in_memory_sessions_wrapping,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    go_away::GoAway,
                    parameters::{content_exists::ContentExists, location::Location},
                    unsubscribe::Unsubscribe,
                },
                error_codes::RequestErrorCode,
                handler::go_away_handler::GoAwayHandler,
            },
            data_plane::stream::stream_sender::StreamSender,
            domains::{
                connection::{Connection, WireRequestId},
                session_events::MAX_UNREAD_EVENTS,
            },
            version::{
                Notification, Version,
                draft18::{ControlChannel, RequestStream, RequestStreamKind, cancelled, messages},
                track_subscriptions::{Admission, SameKind, SubscriptionRequest},
            },
        },
        test_support::{
            in_memory_draft18_sessions, next_event,
            recording_transport::{End, Probe, RecordingTransport, unconnected_send_stream},
            scripted_peer::{publish_done, request_update},
            settle, within,
        },
        transport::transport_connection::BoxedReceiveStream,
    },
    subscribe::FilterType,
};

/// What this side wrote on the request stream.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Written {
    SubscribeOk,
    FetchOk,
    RequestOk,
    RequestError(RequestErrorCode),
}

fn written(message: &BytesMut) -> Written {
    let (message_type, payload) = messages::take_message(&mut message.clone()).unwrap();
    match messages::decode_message(message_type, payload).unwrap() {
        messages::Message::SubscribeOk(_) => Written::SubscribeOk,
        messages::Message::FetchOk(_) => Written::FetchOk,
        messages::Message::RequestOk(_) => Written::RequestOk,
        messages::Message::RequestError(error) => Written::RequestError(error.code),
        other => panic!("this side wrote {other:?} on the request stream"),
    }
}

/// The subscription request of `kind`, and the other one.
fn subscription_requests(kind: u64) -> Option<(SubscriptionRequest, SubscriptionRequest)> {
    match kind {
        K_SUB => Some((SubscriptionRequest::Subscribe, SubscriptionRequest::Publish)),
        K_PUB => Some((SubscriptionRequest::Publish, SubscriptionRequest::Subscribe)),
        _ => None,
    }
}

fn request_event_name(kind: u64) -> &'static str {
    match kind {
        K_SUB => "Subscribe",
        K_PUB => "Publish",
        K_FETCH => "Fetch",
        K_PUB_NS => "PublishNamespace",
        K_SUB_NS | K_SUB_TRACKS => "SubscribeNameSpace",
        K_TS => "TrackStatus",
        other => panic!("unknown kind {other}"),
    }
}

/// The application accepts the request; whether the answer was sent.
async fn accept(event: SessionEvent) -> bool {
    match event {
        SessionEvent::Subscribe(handler) => handler
            .ok(Duration::ZERO, ContentExists::False)
            .await
            .is_ok(),
        SessionEvent::Publish(handler) => handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .is_ok(),
        SessionEvent::Fetch(handler) => {
            let end = Location {
                group_id: 1,
                object_id: 0,
            };
            handler.ok(false, end).await.is_ok()
        }
        SessionEvent::PublishNamespace(handler) => handler.ok().await.is_ok(),
        SessionEvent::SubscribeNameSpace(handler) => handler.ok().await.is_ok(),
        SessionEvent::TrackStatus(handler) => handler
            .ok(Duration::ZERO, ContentExists::False, Default::default())
            .await
            .is_ok(),
        other => panic!("{other:?} is no request"),
    }
}

async fn refuse(event: SessionEvent) {
    let code = RequestErrorCode::Unauthorized;
    let reason = "refused".to_string();
    let sent = match event {
        SessionEvent::Subscribe(handler) => handler.error(code, reason).await,
        SessionEvent::Publish(handler) => handler.error(code, reason).await,
        SessionEvent::Fetch(handler) => handler.error(code, reason).await,
        SessionEvent::PublishNamespace(handler) => handler.error(code, reason).await,
        SessionEvent::SubscribeNameSpace(handler) => handler.error(code, reason).await,
        SessionEvent::TrackStatus(handler) => handler.error(code, reason).await,
        other => panic!("{other:?} is no request"),
    };
    sent.expect("the refusal is sent");
}

struct Replay {
    client: Session,
    server: Session,
    connection: Arc<Connection>,
    probe: Arc<Probe>,
    /// Of the outgoing SUBSCRIBE `EXT_OPP`, which an incoming PUBLISH replaces.
    replaced_probe: Arc<Probe>,
    peer_sender: StreamSender,
    peer_receiver: BoxedReceiveStream,
    request_event: Option<SessionEvent>,
    /// Counts by event name and the Request IDs the event carries.
    events: BTreeMap<(&'static str, Vec<u64>), usize>,
    /// The event queue is kept full, so the task takes no further message.
    holding_messages: bool,
    /// The application's accept, while its write is held.
    ok_write: Option<JoinHandle<bool>>,
    answer_written: Option<watch::Receiver<bool>>,
    refusal: Option<RequestErrorCode>,
    /// The REQUEST_UPDATE answers written so far. The test answers every
    /// update at once, so the task writes it as soon as the OK is written,
    /// while the model's `answerUpdate` writes it later, one at a time.
    auto_answers: usize,
    /// This side sent STOP_SENDING for the peer's half.
    reader_stopped: bool,
    waiting_since: Instant,
    steps: usize,
}

impl Replay {
    /// The actions of the track's other requests, which change only the
    /// registry. They await nothing: see the module doc.
    fn other_request(&mut self, action: &str, model: &Model) -> bool {
        let Some((same, opposite)) = subscription_requests(model.kind) else {
            return false;
        };
        let mut requests = ControlChannel::of(&self.connection).requests();
        let track = (peer::track_namespace(), peer::track_name());
        let ext_same = WireRequestId::new(EXT_SAME);
        let ext_opp = WireRequestId::new(EXT_OPP);
        match action {
            "extClaimSame" => {
                let admission =
                    requests
                        .subscriptions
                        .received(same, ext_same, track, SameKind::Accepted);
                assert_eq!(admission, Admission::Admitted);
            }
            "extClaimOpp" => {
                assert!(requests.subscriptions.sent(opposite, ext_opp, track));
                if opposite == SubscriptionRequest::Subscribe {
                    let sender = StreamSender::new(unconnected_send_stream(&self.replaced_probe));
                    let stream = RequestStream::new(RequestStreamKind::Subscribe, Arc::new(sender));
                    requests.outgoing.insert(ext_opp, stream);
                }
            }
            "extOppAccepted" => assert!(requests.subscriptions.subscribe_answered(ext_opp, true)),
            "extReleaseSame" => assert!(requests.subscriptions.ended(ext_same)),
            "extReleaseOpp" => {
                assert!(requests.subscriptions.ended(ext_opp));
                requests.outgoing.remove(&ext_opp);
            }
            _ => return false,
        }
        true
    }

    async fn send(&self, message: BytesMut) {
        within(self.peer_sender.send(&message))
            .await
            .expect("the peer writes");
    }

    async fn end_peer_half(&self, clean: bool) {
        let ended = if clean {
            self.peer_sender.close().await
        } else {
            self.peer_sender.reset(cancelled()).await
        };
        ended.expect("the peer ends its half");
    }

    async fn app_ok(&mut self, kind: u64) {
        let event = self
            .request_event
            .clone()
            .expect("the request was handed on");
        // TRACK_STATUS_OK ends the request, which the model does in one step.
        self.probe.hold_next.store(kind != K_TS, Ordering::SeqCst);
        let answering = tokio::spawn(accept(event));
        if kind == K_TS {
            assert!(within(answering).await.unwrap(), "TRACK_STATUS_OK");
        } else {
            self.ok_write = Some(answering);
        }
    }

    /// `Subscriber::unsubscribe` of a PUBLISH, or
    /// `Publisher::publish_namespace_cancel`.
    async fn app_cancel(&self, kind: u64, request_id: u64) {
        let notification = match kind {
            K_PUB => Notification::Unsubscribe(Unsubscribe { request_id }),
            K_PUB_NS => Notification::PublishNamespaceCancel {
                namespace: peer::track_namespace(),
                code: RequestErrorCode::Unauthorized,
                reason: "cancelled".to_string(),
            },
            other => panic!("no application cancels a request of kind {other}"),
        };
        self.connection
            .control
            .notify(notification)
            .await
            .expect("the request is cancelled");
    }

    /// Lets a held OK write complete when the model writes it, or when the
    /// request ended meanwhile and the task waits for the stream to end it.
    async fn finish_ok_write(&mut self, action: &str, model: &Model) {
        let Some(answering) = &self.ok_write else {
            return;
        };
        if model.session_closed
            || !(action == "appOkWritten" || !model.entry_present || answering.is_finished())
        {
            return;
        }
        if !answering.is_finished() {
            self.probe.release.notify_one();
        }
        let answering = self.ok_write.take().expect("checked above");
        assert_eq!(
            within(answering).await.unwrap(),
            model.sender_end != SendEnd::SReset,
            "the OK was written"
        );
        settle().await;
    }

    fn fill_events(&self) {
        let events = &self.connection.event_sender;
        while events.unread() < MAX_UNREAD_EVENTS {
            let filler = GoAwayHandler::new(GoAway::new(String::new()));
            events.send(SessionEvent::GoAway(filler)).unwrap();
        }
    }

    fn drain_events(&mut self) {
        while let Some(Ok(event)) =
            tokio::task::unconstrained(self.server.receive_event()).now_or_never()
        {
            let (name, ids) = match &event {
                // `fill_events`.
                SessionEvent::GoAway(_) => continue,
                SessionEvent::ProtocolViolation() => ("ProtocolViolation", vec![]),
                SessionEvent::Disconnected() => ("Disconnected", vec![]),
                SessionEvent::Subscribe(handler) => ("Subscribe", vec![handler.request_id()]),
                SessionEvent::Publish(handler) => ("Publish", vec![handler.request_id]),
                SessionEvent::Fetch(handler) => ("Fetch", vec![handler.request_id]),
                SessionEvent::PublishNamespace(handler) => {
                    ("PublishNamespace", vec![handler.request_id()])
                }
                SessionEvent::SubscribeNameSpace(handler) => {
                    ("SubscribeNameSpace", vec![handler.request_id()])
                }
                SessionEvent::TrackStatus(handler) => ("TrackStatus", vec![handler.request_id()]),
                SessionEvent::SubscribeUpdate(handler) => (
                    "SubscribeUpdate",
                    vec![handler.subscription_request_id(), handler.request_id()],
                ),
                SessionEvent::Unsubscribe(handler) => ("Unsubscribe", vec![handler.subscribe_id()]),
                SessionEvent::PublishDone(handler) => ("PublishDone", vec![handler.request_id()]),
                SessionEvent::PublishNamespaceDone(handler) => (
                    "PublishNamespaceDone",
                    handler.request_id.into_iter().collect(),
                ),
                SessionEvent::UnsubscribeNamespace(handler) => (
                    "UnsubscribeNamespace",
                    handler.request_id.into_iter().collect(),
                ),
                SessionEvent::FetchCancel(handler) => ("FetchCancel", vec![handler.request_id()]),
                other => panic!("unexpected event {other:?}"),
            };
            *self.events.entry((name, ids)).or_default() += 1;
            match event {
                SessionEvent::SubscribeUpdate(handler) => {
                    handler.ok(None);
                }
                SessionEvent::Subscribe(_)
                | SessionEvent::Publish(_)
                | SessionEvent::Fetch(_)
                | SessionEvent::PublishNamespace(_)
                | SessionEvent::SubscribeNameSpace(_)
                | SessionEvent::TrackStatus(_) => self.request_event = Some(event),
                _ => {}
            }
        }
        if self.holding_messages {
            self.fill_events();
        }
    }

    fn check_session(&self, model: &Model) {
        assert_eq!(
            self.connection.closed_locally(),
            model.session_closed,
            "session closed"
        );
        if !model.session_closed {
            return;
        }
        let code = match model.violation {
            Violation::VProtocol => TerminationErrorCode::ProtocolViolation,
            Violation::VInvalidId => TerminationErrorCode::InvalidRequestId,
            Violation::VNone => panic!("closed without a violation"),
        };
        let peer = self.client.context().connection();
        let close = tokio::task::unconstrained(peer.transport.closed())
            .now_or_never()
            .expect("the peer saw the session close");
        assert_eq!(
            close.code,
            Some(Version::Draft18.termination_code(code)),
            "close code"
        );
    }

    fn check_registry(&mut self, model: &Model) {
        let requests = ControlChannel::of(&self.connection).requests();
        let request_id = u64::try_from(model.request_id).ok().map(WireRequestId::new);
        let entry = request_id.and_then(|request_id| requests.incoming.get(&request_id));
        assert_eq!(entry.is_some(), model.entry_present, "incoming entry");
        assert_eq!(
            requests.incoming.len(),
            usize::from(model.entry_present),
            "incoming entries"
        );
        let peer_ids: Vec<u64> = (0..requests.peer_request_ids.past_largest())
            .filter(|&id| requests.peer_request_ids.contains(id))
            .collect();
        assert_eq!(
            peer_ids,
            model.peer_ids.iter().copied().collect::<Vec<_>>(),
            "the peer's Request IDs"
        );
        if let Some(entry) = entry {
            assert_eq!(
                entry.publish_done_received.is_some(),
                model.publish_done_deferred,
                "PUBLISH_DONE waits for the answer"
            );
            self.answer_written
                .get_or_insert_with(|| entry.answer_written.subscribe());
        }
        assert_eq!(
            self.answer_written
                .as_ref()
                .is_some_and(|written| *written.borrow()),
            model.entry_accepted,
            "answer written"
        );
        assert_eq!(
            request_id.is_some_and(|request_id| requests.subscriptions.holds(request_id)),
            model.holds_role,
            "the stream holds its track's role"
        );
        let Some((same, opposite)) = subscription_requests(model.kind) else {
            return;
        };
        let standings = match model.role {
            Role::RFree => vec![],
            Role::RSameHeld(id) => vec![(same, WireRequestId::new(id), true)],
            Role::ROppHeld(id) => vec![(opposite, WireRequestId::new(id), true)],
            Role::ROppAwaiting(id) => vec![(opposite, WireRequestId::new(id), false)],
        };
        let track = (peer::track_namespace(), peer::track_name());
        assert_eq!(
            requests.subscriptions.standings(same, &track),
            standings,
            "the track's role"
        );
        if model.kind == K_PUB {
            assert_eq!(
                requests.outgoing.contains_key(&WireRequestId::new(EXT_OPP)),
                matches!(model.role, Role::ROppHeld(_) | Role::ROppAwaiting(_)),
                "the outgoing SUBSCRIBE"
            );
            let reset = if model.replaced_ids.contains(&EXT_OPP) {
                vec![End::Reset(cancelled())]
            } else {
                vec![]
            };
            assert_eq!(
                *self.replaced_probe.ends.lock().unwrap(),
                reset,
                "the replaced SUBSCRIBE"
            );
        }
    }

    fn check_stream(&mut self, model: &Model) {
        // A PUBLISH_DONE before the answer ends the task, and the OK's writer
        // sends the update answers.
        if model.entry_accepted && (model.task_runs() || model.publish_done_deferred) {
            self.auto_answers = model.updates_received;
        }
        let messages = if model.duplicate_refused {
            vec![Written::RequestError(
                RequestErrorCode::DuplicateSubscription,
            )]
        } else if model.refused_track {
            let refusal = self.refusal.expect("the request was one to refuse");
            vec![Written::RequestError(refusal)]
        } else {
            match model.response {
                Response::RNone => vec![],
                Response::RError => vec![Written::RequestError(RequestErrorCode::Unauthorized)],
                Response::ROk => {
                    let ok = match model.kind {
                        K_SUB => Written::SubscribeOk,
                        K_FETCH => Written::FetchOk,
                        _ => Written::RequestOk,
                    };
                    let mut messages = vec![ok];
                    messages.resize(1 + self.auto_answers, Written::RequestOk);
                    messages
                }
            }
        };
        let sent: Vec<Written> = self
            .probe
            .written
            .lock()
            .unwrap()
            .iter()
            .map(written)
            .collect();
        assert_eq!(sent, messages, "written on the request stream");
        let ends = match model.sender_end {
            SendEnd::SNone => vec![],
            SendEnd::SFin => vec![End::Fin],
            SendEnd::SReset => vec![End::Reset(cancelled())],
        };
        assert_eq!(
            *self.probe.ends.lock().unwrap(),
            ends,
            "the end of this side's half"
        );
        let stops = if self.reader_stopped {
            vec![cancelled()]
        } else {
            vec![]
        };
        assert_eq!(*self.probe.stops.lock().unwrap(), stops, "STOP_SENDING");
        // The stream is accepted once the peer wrote on it.
        let accepted = self.probe.accepted.load(Ordering::SeqCst);
        assert_eq!(accepted, model.phase != Phase::Accepting, "stream accepted");
        assert_eq!(
            accepted && !self.probe.reader_dropped.load(Ordering::SeqCst),
            accepted && model.task_runs(),
            "the stream task runs"
        );
    }

    fn check_events(&self, model: &Model) {
        let request: Vec<u64> = u64::try_from(model.request_id).into_iter().collect();
        let mut expected: BTreeMap<(&str, Vec<u64>), usize> = [
            (request_event_name(model.kind), usize::from(model.app_event)),
            ("Unsubscribe", model.unsubscribe_events),
            ("PublishDone", model.publish_done_events),
            ("PublishNamespaceDone", model.namespace_done_events),
            ("UnsubscribeNamespace", model.unsubscribe_namespace_events),
            ("FetchCancel", model.fetch_cancel_events),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| ((name, request.clone()), count))
        .collect();
        if model.kind == K_SUB {
            // The request's ID comes first, then each update's.
            for update_id in model.accepted_ids.iter().skip(1) {
                let ids = vec![model.accepted_ids[0], *update_id];
                expected.insert(("SubscribeUpdate", ids), 1);
            }
        }
        // The session's own end.
        if model.violation == Violation::VProtocol {
            expected.insert(("ProtocolViolation", vec![]), 1);
        }
        if model.session_closed {
            expected.insert(("Disconnected", vec![]), 1);
        }
        assert_eq!(self.events, expected, "the application's events");
    }
}

impl Driver for Replay {
    type State = Model;

    async fn new(_index: usize, _steps: &[Step<Model>]) -> Self {
        let probe = Arc::new(Probe::default());
        let recorded = probe.clone();
        let (client, server) = within(in_memory_sessions_wrapping(
            Version::Draft18,
            |transport| transport,
            |inner| {
                Box::new(RecordingTransport {
                    inner,
                    probe: recorded,
                })
            },
        ))
        .await;
        let (send_stream, peer_receiver) = client
            .context()
            .connection()
            .transport
            .open_bi()
            .await
            .unwrap();
        Self {
            connection: server.context().connection(),
            client,
            server,
            probe,
            replaced_probe: Arc::default(),
            peer_sender: StreamSender::new(send_stream),
            peer_receiver,
            request_event: None,
            events: BTreeMap::new(),
            holding_messages: false,
            ok_write: None,
            answer_written: None,
            refusal: None,
            auto_answers: 0,
            reader_stopped: false,
            waiting_since: Instant::now(),
            steps: 0,
        }
    }

    async fn step(&mut self, before: &Model, step: &Step<Model>) {
        let action = step.action.as_str();
        let model = &step.state;
        // Picks the other of two forms an action can take on the wire.
        self.steps += 1;
        let other_form = self.steps.is_multiple_of(2);
        if self.other_request(action, model) {
            return;
        }
        let ends_reading = matches!(action, "appCancel" | "appError" | "peerStop")
            || (action == "appOk" && model.kind == K_TS);
        self.reader_stopped |= before.reading && ends_reading;
        match action {
            "peerFirst" => {
                let request_id = u64::try_from(model.request_id).expect("a Request ID");
                let (message, refusal) = peer::request(model.kind, request_id, model.refused_track);
                self.refusal = refusal;
                self.waiting_since = Instant::now();
                self.send(message).await;
            }
            "peerFirstInvalid" if other_form => self.send(peer::undecodable()).await,
            "peerFirstInvalid" => self.send(peer::go_away(false)).await,
            "peerFirstEnd" | "waitStreamEnd" => self.end_peer_half(other_form).await,
            "waitPrefetchUpdate" => {
                let Some(Msg::MUpdate(request_id)) = model.prefetched.last() else {
                    panic!("no prefetched update");
                };
                self.send(request_update(*request_id, &[])).await;
            }
            "waitPrefetchGoAway" => {
                let Some(Msg::MGoAway(with_uri)) = model.prefetched.last() else {
                    panic!("no prefetched GOAWAY");
                };
                self.send(peer::go_away(*with_uri)).await;
            }
            "waitGarbage" => self.send(peer::undecodable()).await,
            "waitTimeout" => {
                // Not from `DUPLICATE_SUBSCRIPTION_WAIT`, so a shorter wait fails.
                tokio::time::sleep_until(self.waiting_since + Duration::from_millis(999)).await;
                assert!(
                    self.probe.written.lock().unwrap().is_empty(),
                    "refused before the wait ended"
                );
                tokio::time::sleep_until(self.waiting_since + DUPLICATE_SUBSCRIPTION_WAIT).await;
            }
            "waitRecheck" => {
                if !model.prefetched.is_empty() {
                    self.holding_messages = true;
                    self.fill_events();
                }
            }
            "prefetchNext" => {
                self.holding_messages = false;
                self.drain_events();
            }
            "peerUpdate" => {
                self.send(request_update(step.pick("id"), &[])).await;
            }
            "peerGoAway" => self.send(peer::go_away(step.pick("uri"))).await,
            "peerFin" => self.end_peer_half(true).await,
            "peerReset" => self.end_peer_half(false).await,
            "peerUnexpected" if other_form => self.send(peer::undecodable()).await,
            "peerUnexpected" => self.send(peer::unexpected(model.kind)).await,
            "peerPublishDone" => self.send(publish_done()).await,
            "peerStop" => self.peer_receiver.stop(cancelled()),
            "appOk" => self.app_ok(model.kind).await,
            // The held write completes in `finish_ok_write`; the update was
            // answered when its event was drained.
            "appOkWritten" | "answerUpdate" => {}
            "appError" => {
                let event = self
                    .request_event
                    .clone()
                    .expect("the request was handed on");
                within(refuse(event)).await;
            }
            "appCancel" => {
                let request_id = u64::try_from(model.request_id).expect("a Request ID");
                within(self.app_cancel(model.kind, request_id)).await;
            }
            other => panic!("unknown action {other}"),
        }
        settle().await;
        self.drain_events();
        settle().await;
        self.finish_ok_write(action, model).await;
    }

    async fn check(&mut self, model: &Model) {
        self.drain_events();
        self.check_session(model);
        self.check_registry(model);
        self.check_stream(model);
        self.check_events(model);
    }
}

/// The model holds one message during the role wait, so it cannot tell their
/// order.
#[tokio::test(start_paused = true)]
async fn updates_sent_during_the_role_wait_are_handed_on_in_order() {
    // Arrange: another SUBSCRIBE of the track holds the role.
    let (client, server) = in_memory_draft18_sessions().await;
    let connection = server.context().connection();
    let channel = ControlChannel::of(&connection);
    let held = WireRequestId::new(EXT_SAME);
    let admission = channel.requests().subscriptions.received(
        SubscriptionRequest::Subscribe,
        held,
        (peer::track_namespace(), peer::track_name()),
        SameKind::Accepted,
    );
    assert_eq!(admission, Admission::Admitted);
    let transport = client.context().connection();
    let (send_stream, _receive_stream) = transport.transport.open_bi().await.unwrap();
    let sender = StreamSender::new(send_stream);
    let (subscribe, _) = peer::request(K_SUB, 0, false);
    for message in [subscribe, request_update(2, &[]), request_update(4, &[])] {
        within(sender.send(&message)).await.unwrap();
    }
    settle().await;

    // Act: the role is released.
    assert!(channel.requests().subscriptions.ended(held));

    // Assert
    let SessionEvent::Subscribe(_) = next_event(&server).await else {
        panic!("expected SUBSCRIBE");
    };
    for expected in [2, 4] {
        let SessionEvent::SubscribeUpdate(update) = next_event(&server).await else {
            panic!("expected REQUEST_UPDATE");
        };
        assert_eq!(update.request_id(), expected);
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange / Act / Assert
    quint_replay::replay_all::<Replay>();
}
