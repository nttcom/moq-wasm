//! Replays traces of `docs/architecture/moqt/models/namespace_subscription.qnt`
//! on a draft-18 publisher (the client session here) and a subscriber that
//! reads the request stream itself. After every step the publisher's request
//! registry, the task each stop point holds and what reached the subscriber
//! must match the model's state.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use tokio::{sync::MutexGuard, task::JoinHandle};

use super::super::{
    ControlChannel, PendingResponse, RequestStreamKind,
    message_stream::MessageReceiver,
    messages::Message,
    parameters::Parameter,
    tests::{raw_namespace_subscription_requested, request_update},
};
use super::NamespaceAdvertiseStep;
use crate::{
    RequestErrorCode, RequestFailure, Session, SessionEvent,
    modules::{
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::content_exists::ContentExists, publish::Publish,
                    publish_namespace_done::PublishNamespaceDone,
                },
                enums::ResponseMessage,
            },
            data_plane::stream::stream_sender::StreamSender,
            domains::connection::{Connection, WireRequestId},
            names::{TrackName, TrackNamespace},
            version::{Notification, OutgoingRequest},
        },
        test_support::{
            SETTLED,
            connection_wrapper::ConnectionWrapper,
            in_memory_draft18_sessions_wrapping, next_event,
            quint_replay::{
                Trace, Value, action, boolean, nondet, replay_every_trace, set, tag, uint, var,
            },
            settle, within,
        },
        transport::{
            transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
            transport_send_stream::TransportSendError,
        },
    },
    namespace::{NamespaceInterest, PrefixUpdateAnswer, SubscribeNamespaceHandler},
};

const IDS: u64 = 3;
const TRACK: &str = "track";

/// Ids 0 and 1 are under `live`, id 2 is not.
fn namespace_of(id: u64) -> TrackNamespace {
    match id {
        0 => TrackNamespace::from(["live", "a"]),
        1 => TrackNamespace::from(["live", "b"]),
        2 => TrackNamespace::from(["other", "c"]),
        other => panic!("unknown id {other}"),
    }
}

/// The id of the namespace a suffix received under `prefix` names.
fn id_of(prefix: &TrackNamespace, suffix: &TrackNamespace) -> u64 {
    let fields = [prefix.fields(), suffix.fields()].concat();
    (0..IDS)
        .find(|&id| namespace_of(id).fields() == fields)
        .unwrap_or_else(|| panic!("{suffix} under {prefix} is not in the model"))
}

fn prefix_of(prefix: u64) -> TrackNamespace {
    match prefix {
        0 => TrackNamespace::from(Vec::<&str>::new()),
        1 => TrackNamespace::from(["live"]),
        other => panic!("unknown prefix {other}"),
    }
}

struct Model {
    action: String,
    ns: Option<u64>,
    track: Option<u64>,
    new_prefix: Option<u64>,
    phase: String,
    ns_lock: bool,
    delivered: bool,
    incoming: bool,
    accepted: bool,
    held_present: bool,
    held: BTreeSet<u64>,
    advertised: BTreeSet<u64>,
    blocked: BTreeSet<u64>,
    prefix: u64,
    sender_closed: bool,
    peer_announced: BTreeSet<u64>,
    duplicate_announce: bool,
    sent_blocked: BTreeSet<u64>,
    published_blocked_track: bool,
}

fn model(state: &Value) -> Model {
    let s = var(state, "s");
    let ids = |name: &str| set(&s[name]).iter().map(uint).collect();
    Model {
        action: action(state).to_owned(),
        ns: nondet(state, "ns").map(uint),
        track: nondet(state, "t").map(uint),
        new_prefix: nondet(state, "p").map(uint),
        phase: tag(&s["phase"]).to_owned(),
        ns_lock: boolean(&s["nsLock"]),
        delivered: boolean(&s["delivered"]),
        incoming: boolean(&s["incoming"]),
        accepted: boolean(&s["accepted"]),
        held_present: boolean(&s["heldPresent"]),
        held: ids("held"),
        advertised: ids("advertised"),
        blocked: ids("blocked"),
        prefix: uint(&s["prefix"]),
        sender_closed: boolean(&s["senderClosed"]),
        peer_announced: ids("peerAnnounced"),
        duplicate_announce: boolean(&s["duplicateAnnounce"]),
        sent_blocked: ids("sentBlocked"),
        published_blocked_track: boolean(&s["publishedBlockedTrack"]),
    }
}

/// The publisher's transport: it has no stream for a PUBLISH while `full`.
#[derive(Debug)]
struct Streams {
    inner: BoxedConnection,
    full: Arc<AtomicBool>,
}

#[async_trait]
impl ConnectionWrapper for Streams {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        if self.full.load(Ordering::SeqCst) {
            return Ok(None);
        }
        self.inner.try_open_bi().await
    }
}

/// What the subscriber knows from the messages on its request stream.
struct Peer {
    prefix: u64,
    /// The prefix its unanswered REQUEST_UPDATE asks for.
    updating: Option<u64>,
    answered: bool,
    ended: bool,
    announced: BTreeSet<u64>,
    duplicate_announce: bool,
    blocked: BTreeSet<u64>,
    published_blocked_track: bool,
}

impl Peer {
    fn new() -> Self {
        Self {
            prefix: 1,
            updating: None,
            answered: false,
            ended: false,
            announced: BTreeSet::new(),
            duplicate_announce: false,
            blocked: BTreeSet::new(),
            published_blocked_track: false,
        }
    }

    fn read(&mut self, message: Message) {
        let prefix = prefix_of(self.prefix);
        match message {
            Message::RequestOk(_) if !self.answered => self.answered = true,
            Message::RequestOk(_) => {
                self.prefix = self
                    .updating
                    .take()
                    .expect("REQUEST_OK without a REQUEST_UPDATE");
                let prefix = prefix_of(self.prefix);
                self.announced
                    .retain(|&id| namespace_of(id).starts_with(&prefix));
            }
            Message::Namespace(suffix) => {
                assert!(self.answered, "NAMESPACE before REQUEST_OK");
                if !self.announced.insert(id_of(&prefix, &suffix)) {
                    self.duplicate_announce = true;
                }
            }
            Message::NamespaceDone(suffix) => assert!(
                self.announced.remove(&id_of(&prefix, &suffix)),
                "NAMESPACE_DONE before its NAMESPACE"
            ),
            Message::PublishBlocked(blocked) => {
                assert_eq!(blocked.track_name, TrackName::from(TRACK));
                assert!(
                    self.blocked
                        .insert(id_of(&prefix, &blocked.track_namespace_suffix)),
                    "a second PUBLISH_BLOCKED for a track"
                );
            }
            other => panic!("unexpected message {other:?}"),
        }
    }
}

struct Subscriber {
    sender: StreamSender,
    receiver: MessageReceiver,
    /// Held so that the request is answered only by the accept.
    handler: SubscribeNamespaceHandler,
}

struct Replay<'a> {
    publisher: &'a Session,
    subscriber_session: &'a Session,
    connection: &'a Arc<Connection>,
    channel: &'a ControlChannel,
    streams_full: &'a AtomicBool,
    subscriber: Option<Subscriber>,
    /// SUBSCRIBE_NAMESPACE, not SUBSCRIBE_TRACKS.
    namespaces: bool,
    /// `namespace_writes`, held so the accept has not reached REQUEST_OK yet.
    writes: Option<MutexGuard<'a, ()>>,
    accept: Option<JoinHandle<Result<(), TransportSendError>>>,
    advertise: Option<JoinHandle<Result<Option<PendingResponse>, RequestFailure>>>,
    peer: Peer,
    track_alias: u64,
}

impl Replay<'_> {
    fn request_id(&self) -> Option<WireRequestId> {
        let subscriber = self.subscriber.as_ref()?;
        Some(WireRequestId::new(subscriber.handler.request_id()))
    }

    fn release(&self, step: NamespaceAdvertiseStep) {
        self.channel.namespace_advertise_steps.release_step(step);
    }

    async fn finished_accept(&mut self) -> Result<(), TransportSendError> {
        let accept = self.accept.take().expect("an accept is running");
        assert!(accept.is_finished(), "the accept still runs");
        within(accept).await.unwrap()
    }

    /// Makes the accept send the held namespaces in the order the trace does:
    /// the set's iteration order is one the code is free to take.
    fn order_held(&self, order: &[u64]) {
        let Some(request_id) = self.request_id() else {
            return;
        };
        let order: Vec<_> = order.iter().map(|&id| namespace_of(id)).collect();
        let mut requests = self.channel.requests();
        let held = requests
            .incoming
            .get_mut(&request_id)
            .and_then(|stream| stream.held_namespaces.as_mut());
        let Some(held) = held else {
            return;
        };
        for _ in 0..1000 {
            if held.iter().take(order.len()).eq(&order) {
                return;
            }
            // A rebuilt set hashes with new keys, so it iterates in another order.
            *held = std::mem::take(held).into_iter().collect();
        }
        panic!("no iteration order of {held:?} starts with {order:?}");
    }

    async fn publish(&mut self, track: u64, expect_blocked: bool) {
        self.track_alias += 1;
        let reservation = within(self.connection.reserve_request_id()).await.unwrap();
        let request = OutgoingRequest::Publish(Publish {
            request_id: reservation.request_id().get(),
            track_namespace_tuple: namespace_of(track),
            track_name: TrackName::from(TRACK),
            track_alias: self.track_alias,
            content_exists: ContentExists::False,
            forward: true,
            authorization_tokens: vec![],
            track_properties: Default::default(),
            trace_context: None,
        });
        match within(self.connection.send_request(reservation, request)).await {
            Ok(pending) => {
                assert!(!expect_blocked, "PUBLISH sent for a blocked track");
                let SessionEvent::Publish(publish) = next_event(self.subscriber_session).await
                else {
                    panic!("expected the PUBLISH at the subscriber");
                };
                if self.peer.blocked.contains(&track) {
                    self.peer.published_blocked_track = true;
                }
                publish
                    .error(RequestErrorCode::Unauthorized, "refused".to_string())
                    .await
                    .unwrap();
                let response = within(pending.response()).await.unwrap();
                assert!(matches!(
                    response.message(),
                    ResponseMessage::PublishError(_)
                ));
                response.accept();
            }
            Err(RequestFailure::PublishBlocked) => {
                assert!(expect_blocked, "PUBLISH refused for an unblocked track");
            }
            Err(error) => panic!("PUBLISH failed: {error:?}"),
        }
    }

    async fn step(&mut self, before: &Model, after: &Model, later: &[Model]) {
        match after.action.as_str() {
            "deliver" => {
                self.namespaces = after.held_present;
                let (sender, receiver, handler) = raw_namespace_subscription_requested(
                    self.subscriber_session,
                    self.publisher,
                    !self.namespaces,
                )
                .await;
                self.subscriber = Some(Subscriber {
                    sender,
                    receiver,
                    handler,
                });
            }
            "acceptLock" => {
                self.writes = Some(self.channel.namespace_writes.lock().await);
                let handler = self.subscriber.as_ref().unwrap().handler.clone();
                self.accept = Some(tokio::spawn(async move { handler.ok().await }));
            }
            "acceptSendOk" => self.writes = None,
            // `acceptFailOk` runs the code of `acceptAbortOk`: no request is found.
            "acceptAbortOk" | "acceptFailOk" => {
                self.writes = None;
                settle().await;
                let accepted = self.finished_accept().await;
                assert!(
                    matches!(accepted, Err(TransportSendError::ClosedStream)),
                    "{accepted:?}"
                );
            }
            "acceptTakeHeld" => {
                let order: Vec<u64> = later
                    .iter()
                    .take_while(|state| state.action != "acceptRelease")
                    .filter(|state| {
                        matches!(
                            state.action.as_str(),
                            "acceptSendHeld" | "acceptSendHeldFails"
                        )
                    })
                    .map(|state| state.ns.unwrap())
                    .collect();
                self.order_held(&order);
                self.release(NamespaceAdvertiseStep::AcceptTakeHeld);
            }
            "acceptSendHeld" => self.release(NamespaceAdvertiseStep::AcceptSend),
            "acceptSendHeldFails" => {
                self.release(NamespaceAdvertiseStep::AcceptSend);
                settle().await;
                let accepted = self.finished_accept().await;
                assert!(accepted.is_err(), "the NAMESPACE was written");
            }
            "acceptInsert" => self.release(NamespaceAdvertiseStep::AcceptInsert),
            "acceptRelease" => {
                let accepted = self.finished_accept().await;
                assert!(accepted.is_ok(), "{accepted:?}");
            }
            "announceNamespace" => {
                let connection = self.connection.clone();
                let namespace = namespace_of(after.ns.unwrap());
                self.advertise = Some(tokio::spawn(async move {
                    ControlChannel::of(&connection)
                        .advertise_namespace(&namespace)
                        .await
                }));
                settle().await;
                if self.advertise.as_ref().unwrap().is_finished() {
                    let advertised = within(self.advertise.take().unwrap()).await.unwrap();
                    // Held for the answer, or already sent on the subscription.
                    let handled = namespace_of(after.ns.unwrap())
                        .starts_with(&prefix_of(after.prefix))
                        && (after.held_present || after.accepted);
                    assert_eq!(advertised.unwrap().is_some(), handled, "handled");
                }
            }
            "announceInsert" => {
                self.release(NamespaceAdvertiseStep::AdvertiseInsert);
                settle().await;
                let advertised = within(self.advertise.take().unwrap()).await.unwrap();
                assert!(advertised.unwrap().is_some());
            }
            "withdrawNamespace" => {
                let done = PublishNamespaceDone::new(namespace_of(after.ns.unwrap()));
                within(
                    self.channel
                        .notify(Notification::PublishNamespaceDone(done)),
                )
                .await
                .unwrap();
            }
            "updatePrefix" => {
                let prefix = after.new_prefix.unwrap();
                let request_id = self
                    .subscriber_session
                    .publisher()
                    .session
                    .connection()
                    .control
                    .take_request_id()
                    .await;
                let update = request_update(
                    request_id.get(),
                    &[Parameter::TrackNamespacePrefix(prefix_of(prefix))],
                );
                let subscriber = self.subscriber.as_ref().unwrap();
                subscriber.sender.send(&update).await.unwrap();
                self.peer.updating = Some(prefix);
                let SessionEvent::SubscribeNamespaceUpdate(handler) =
                    next_event(self.publisher).await
                else {
                    panic!("expected the REQUEST_UPDATE");
                };
                assert_eq!(within(handler.ok()).await, PrefixUpdateAnswer::Accepted);
            }
            "blockTrack" => {
                self.streams_full.store(true, Ordering::SeqCst);
                self.publish(after.track.unwrap(), true).await;
                self.streams_full.store(false, Ordering::SeqCst);
            }
            "publishTrack" => {
                let track = after.track.unwrap();
                self.publish(track, before.blocked.contains(&track)).await;
            }
            "peerEndTake" => {
                let subscriber = self.subscriber.as_ref().unwrap();
                subscriber.sender.close().await.unwrap();
                let SessionEvent::UnsubscribeNamespace(unsubscribed) =
                    next_event(self.publisher).await
                else {
                    panic!("expected the withdrawal");
                };
                let interest = if self.namespaces {
                    NamespaceInterest::Namespaces
                } else {
                    NamespaceInterest::Tracks
                };
                assert_eq!(unsubscribed.interest, interest);
                assert_eq!(
                    unsubscribed.track_namespace_prefix,
                    prefix_of(before.prefix)
                );
            }
            // `forget_advertised` ran with `take_incoming`, without an await between.
            "peerEndForget" => {}
            "peerEndClose" => self.release(NamespaceAdvertiseStep::PeerEndClose),
            other => panic!("unknown action {other}"),
        }
        settle().await;
        self.read_stream().await;
        let event = tokio::time::timeout(SETTLED, self.publisher.receive_event()).await;
        assert!(event.is_err(), "unexpected event {event:?}");
    }

    async fn read_stream(&mut self) {
        let Some(subscriber) = &mut self.subscriber else {
            return;
        };
        while !self.peer.ended {
            match tokio::time::timeout(SETTLED, subscriber.receiver.receive()).await {
                Ok(Ok(Some(message))) => self.peer.read(message),
                Ok(Ok(None)) => self.peer.ended = true,
                Ok(Err(error)) => panic!("the request stream failed: {error:?}"),
                Err(_) => return,
            }
        }
    }

    fn check(&self, model: &Model) {
        self.check_tasks(model);
        self.check_requests(model);
        self.check_peer(model);
    }

    fn check_tasks(&self, model: &Model) {
        let (closing, stops): (Vec<_>, Vec<_>) = self
            .channel
            .namespace_advertise_steps
            .held()
            .into_iter()
            .map(|(_, step)| step)
            .partition(|step| *step == NamespaceAdvertiseStep::PeerEndClose);
        assert!(stops.len() <= 1, "{stops:?}");
        assert_eq!(
            closing.len(),
            usize::from(model.delivered && !model.incoming && !model.sender_closed),
            "the request waits to close its half"
        );
        let phase = match stops.first() {
            _ if self.writes.is_some() => "POkSending",
            Some(NamespaceAdvertiseStep::AcceptTakeHeld) => "PTakeHeld",
            Some(NamespaceAdvertiseStep::AcceptSend) => "PDraining",
            Some(NamespaceAdvertiseStep::AcceptInsert) => "PInserting",
            Some(NamespaceAdvertiseStep::AdvertiseInsert) => "PAdvertising",
            _ => "PNone",
        };
        // The code releases `namespace_writes` as its last send is recorded;
        // the model does so one action later.
        let released = model.phase == "PRelease";
        let expected = if released { "PNone" } else { &model.phase };
        assert_eq!(phase, expected, "phase");
        if released {
            assert!(
                self.accept.as_ref().is_some_and(JoinHandle::is_finished),
                "the accept is done"
            );
        }
        assert_eq!(
            self.channel.namespace_writes.try_lock().is_err(),
            model.ns_lock && !released,
            "namespace_writes held"
        );
    }

    fn check_requests(&self, model: &Model) {
        assert_eq!(self.subscriber.is_some(), model.delivered, "delivered");
        let request_id = self.request_id();
        let requests = self.channel.requests();
        let stream = request_id.and_then(|id| requests.incoming.get(&id));
        assert_eq!(stream.is_some(), model.incoming, "incoming");
        let ids = |held: &dyn Fn(u64) -> bool| (0..IDS).filter(|&id| held(id)).collect();
        let held = stream.and_then(|stream| stream.held_namespaces.as_ref());
        assert_eq!(held.is_some(), model.held_present, "held_namespaces");
        let held: BTreeSet<u64> = ids(&|id| held.is_some_and(|h| h.contains(&namespace_of(id))));
        assert_eq!(held, model.held, "held");
        assert!(
            requests
                .advertised
                .values()
                .all(|&id| Some(id) == request_id)
        );
        let advertised: BTreeSet<u64> =
            ids(&|id| requests.advertised.contains_key(&namespace_of(id)));
        assert_eq!(
            advertised.len(),
            requests.advertised.len(),
            "unknown namespace"
        );
        // The model forgets in a second action; nothing is recorded between.
        let expected = if model.incoming {
            model.advertised.clone()
        } else {
            BTreeSet::new()
        };
        assert_eq!(advertised, expected, "advertised");
        let blocked: BTreeSet<u64> = ids(&|id| {
            stream.is_some_and(|stream| {
                stream
                    .blocked_tracks
                    .contains(&(namespace_of(id), TrackName::from(TRACK)))
            })
        });
        assert_eq!(blocked, model.blocked, "blocked");
        let Some(stream) = stream else { return };
        assert_eq!(*stream.answer_written.borrow(), model.accepted, "accepted");
        let prefix = prefix_of(model.prefix);
        let kind = if self.namespaces {
            RequestStreamKind::SubscribeNamespace(prefix)
        } else {
            RequestStreamKind::SubscribeTracks(prefix)
        };
        assert_eq!(stream.kind, kind, "kind");
    }

    fn check_peer(&self, model: &Model) {
        let peer = &self.peer;
        assert_eq!(peer.ended, model.sender_closed, "this side's half ended");
        assert_eq!(peer.announced, model.peer_announced, "announced");
        assert_eq!(
            peer.duplicate_announce, model.duplicate_announce,
            "announced twice"
        );
        assert_eq!(peer.blocked, model.sent_blocked, "PUBLISH_BLOCKED");
        assert_eq!(
            peer.published_blocked_track, model.published_blocked_track,
            "PUBLISH after PUBLISH_BLOCKED"
        );
    }
}

async fn replay(trace: &Trace, replayed: &mut BTreeMap<String, usize>) {
    let states: Vec<Model> = trace.states.iter().map(model).collect();
    let full = Arc::new(AtomicBool::new(false));
    let transport_full = full.clone();
    let (publisher, subscriber_session) = in_memory_draft18_sessions_wrapping(move |inner| {
        Box::new(Streams {
            inner,
            full: transport_full,
        })
    })
    .await;
    let connection = publisher.context().connection();
    let channel = ControlChannel::of(&connection);
    channel.namespace_advertise_steps.hold();
    let mut driver = Replay {
        publisher: &publisher,
        subscriber_session: &subscriber_session,
        connection: &connection,
        channel,
        streams_full: &full,
        subscriber: None,
        namespaces: true,
        writes: None,
        accept: None,
        advertise: None,
        peer: Peer::new(),
        track_alias: 0,
    };
    driver.check(&states[0]);
    for index in 1..states.len() {
        let after = &states[index];
        eprintln!(
            "{} step {index}: {} ns={:?} t={:?} p={:?}",
            trace.path.display(),
            after.action,
            after.ns,
            after.track,
            after.new_prefix
        );
        driver
            .step(&states[index - 1], after, &states[index + 1..])
            .await;
        driver.check(after);
        *replayed.entry(after.action.clone()).or_default() += 1;
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange / Act / Assert
    replay_every_trace(replay);
}
