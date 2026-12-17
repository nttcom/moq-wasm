use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::FutureExt;
use serde_json::Value;
use tokio::{
    sync::{Notify, oneshot},
    task::JoinHandle,
};
use tracing::Span;

use super::{
    ClientEndpoint, Connection, ControlReceiver, Follow, Lineage, LogicalId,
    PREVIOUS_CONNECTION_QUIET, RECONNECT_LIMIT, SetupRejected,
};
use crate::{
    AuthorizationTokenSource, Redirect, Session, SessionEvent, Subscription, TerminationErrorCode,
    modules::{
        executor::BoxFuture,
        moqt::{
            control_plane::control_messages::messages::unsubscribe::Unsubscribe,
            domains::{
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver, SessionEventSender},
            },
            version::{self, Notification, Version},
        },
        test_support::{
            accept_in_memory, in_memory_transports,
            model_traces::{Trace, action, boolean, map, nondet, set, tag, traces, uint, var},
            next_event, within,
        },
        transport::{
            connect_target::ConnectTarget,
            qmux::{in_memory::InMemorySource, message_transport::MessageSource},
        },
    },
    object::ContentExists,
    publish::PublishDoneCode,
    subscribe::{SubscribeHandler, SubscribeOption},
};

const URL: &str = "moqt://localhost";
const SETTLED: Duration = Duration::from_millis(1);
/// The connections of the model's instance.
const CONNECTIONS: u64 = 3;
/// A SUBSCRIBE the model does not have, served on a previous connection that
/// the model releases in a later step than the code would.
const HOLD: LogicalId = LogicalId::new(u64::MAX - 1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Unopened,
    Open,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RouterEvent {
    GoAway,
    Unsubscribe,
    Disconnected,
}

impl RouterEvent {
    fn of(event: &SessionEvent) -> Option<Self> {
        match event {
            SessionEvent::GoAway(_) => Some(Self::GoAway),
            SessionEvent::Unsubscribe(_) => Some(Self::Unsubscribe),
            SessionEvent::Disconnected() => Some(Self::Disconnected),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subscribed {
    Active(u64),
    Staying(u64),
    Ended,
    Cut,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Told {
    subscription_ended: usize,
    unsubscribed: usize,
    disconnected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    current: u64,
    previous: Option<u64>,
    transports: Vec<Transport>,
    closed_locally: BTreeSet<u64>,
    unread: BTreeMap<u64, BTreeSet<RouterEvent>>,
    migrating: bool,
    finished: bool,
    served: bool,
    subscribed: Subscribed,
    told: Told,
}

struct ModelState {
    action: String,
    connection: Option<u64>,
    reconnectable: bool,
    reads_current: bool,
    observed: Observed,
}

impl ModelState {
    /// Whether the code has nothing left to keep the previous connection for
    /// once the timers of `released` ran out.
    fn previous_is_unserved(&self) -> bool {
        self.observed
            .previous
            .is_some_and(|previous| previous != 0 || !self.observed.served)
    }
}

struct Attempt {
    lineage: Lineage,
    to_router: SessionEventSender,
    answer: oneshot::Sender<anyhow::Result<(Connection, ControlReceiver)>>,
}

/// Leaves every connection attempt of the router unanswered for the driver.
#[derive(Default)]
struct ScriptedEndpoint {
    attempt: Mutex<Option<Attempt>>,
    attempted: Notify,
}

impl ScriptedEndpoint {
    fn is_connecting(&self) -> bool {
        self.attempt
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|attempt| !attempt.answer.is_closed())
    }

    async fn attempt(&self) -> Attempt {
        within(self.attempted.notified()).await;
        self.attempt.lock().unwrap().take().unwrap()
    }

    async fn fail(&self, error: impl Into<anyhow::Error>) {
        let attempt = self.attempt().await;
        assert!(attempt.answer.send(Err(error.into())).is_ok());
    }
}

impl ClientEndpoint for ScriptedEndpoint {
    fn authorization_token(&self) -> Option<&AuthorizationTokenSource> {
        None
    }

    fn yields_new_token(self: Arc<Self>) -> BoxFuture<bool> {
        Box::pin(async { false })
    }

    fn connect(
        self: Arc<Self>,
        _url: String,
        lineage: Lineage,
        event_sender: SessionEventSender,
    ) -> BoxFuture<anyhow::Result<(Connection, ControlReceiver)>> {
        let (answer, answered) = oneshot::channel();
        *self.attempt.lock().unwrap() = Some(Attempt {
            lineage,
            to_router: event_sender,
            answer,
        });
        self.attempted.notify_one();
        Box::pin(async move { answered.await? })
    }

    fn wait_idle(self: Arc<Self>) -> BoxFuture<()> {
        Box::pin(async {})
    }
}

struct CuttableSource {
    inner: InMemorySource,
    cut: Arc<Notify>,
}

#[async_trait]
impl MessageSource for CuttableSource {
    async fn receive(&mut self) -> anyhow::Result<Option<Bytes>> {
        tokio::select! {
            message = self.inner.receive() => message,
            () = self.cut.notified() => Ok(None),
        }
    }
}

/// Stands between a connection and the router: keeps the events whose reading
/// is an action of the model until that action.
struct Valve {
    from_connection: SessionEventReceiver,
    to_router: SessionEventSender,
    unread: BTreeMap<RouterEvent, SessionEvent>,
}

impl Valve {
    fn collect(&mut self) {
        while let Some(Some(event)) = self.from_connection.recv().now_or_never() {
            match RouterEvent::of(&event) {
                Some(kind) => {
                    let repeated = self.unread.insert(kind, event);
                    assert!(repeated.is_none(), "a second {kind:?}");
                }
                None => {
                    let _ = self.to_router.send(event);
                }
            }
        }
    }

    fn hand_on(&mut self, kind: RouterEvent) {
        let event = self.unread.remove(&kind).expect("the event is unread");
        assert!(self.to_router.send(event).is_ok(), "the router reads it");
    }
}

struct Peer {
    server: Session,
    valve: Valve,
    cut: Arc<Notify>,
    /// The subscription of the session under test this server accepted.
    serves: Option<Subscription>,
}

impl Peer {
    async fn establish(
        lineage: Lineage,
        to_router: SessionEventSender,
    ) -> (Connection, ControlReceiver, Self) {
        // The SUBSCRIBE served on connection 0 follows draft-14 in the model.
        // Later connections may refuse one, and `migrate` retries every
        // refusal but draft-18's REDIRECT.
        let version = match lineage.generation {
            0 => Version::Draft14,
            _ => Version::Draft18,
        };
        let cut = Arc::new(Notify::new());
        let (client, server) = in_memory_transports(version, |inner| CuttableSource {
            inner,
            cut: cut.clone(),
        })
        .await;
        let target = ConnectTarget::parse(URL).unwrap();
        let versions = [version];
        let (connected, server) = within(async {
            tokio::join!(
                version::connect(&client, &versions, None, &target),
                accept_in_memory(server, version)
            )
        })
        .await;
        let (control, control_receiver) = connected.unwrap();
        let (event_sender, from_connection) = session_events::channel();
        let peer = Self {
            server,
            valve: Valve {
                from_connection,
                to_router,
                unread: BTreeMap::new(),
            },
            cut,
            serves: None,
        };
        (
            Connection::new(client, control, false, lineage, event_sender),
            control_receiver,
            peer,
        )
    }

    async fn received<T>(&self, wanted: impl Fn(SessionEvent) -> Option<T>) -> T {
        loop {
            if let Some(received) = wanted(next_event(&self.server).await) {
                return received;
            }
        }
    }

    async fn subscribe_received(&self) -> SubscribeHandler {
        self.received(|event| match event {
            SessionEvent::Subscribe(handler) => Some(handler),
            _ => None,
        })
        .await
    }

    async fn accept(&mut self, handler: SubscribeHandler) {
        let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
        self.serves = Some(handler.into_subscription(track_alias));
    }
}

struct PendingPublishDone {
    write: oneshot::Sender<()>,
    sent: JoinHandle<anyhow::Result<()>>,
}

struct Driver {
    session: Session,
    endpoint: Arc<ScriptedEndpoint>,
    connections: Vec<Arc<Connection>>,
    peers: Vec<Peer>,
    subscription: Subscription,
    unsubscribed: bool,
    served: Option<(SubscribeHandler, Option<Subscription>)>,
    publish_done: Option<PendingPublishDone>,
    told: Told,
    timers_ran_out: bool,
    held: Option<u64>,
}

async fn settle() {
    tokio::time::sleep(SETTLED).await;
}

impl Driver {
    async fn new() -> Self {
        let endpoint = Arc::new(ScriptedEndpoint::default());
        let (to_router, connection_events) = session_events::channel();
        let (connection, control_receiver, mut peer) =
            Peer::establish(Lineage::first(true), to_router).await;
        let (event_sender, event_receiver) = session_events::channel();
        let session = Session::new(
            control_receiver,
            SessionContext::new(connection, event_sender, true),
            event_receiver,
            Some(Follow {
                reconnect: endpoint.clone(),
                url: URL.to_string(),
                connection_events,
            }),
            None,
            Span::current(),
        );
        let mut subscriber = session.subscriber();
        let (subscribed, ()) = within(async {
            tokio::join!(
                subscriber.subscribe(["ns"].into(), "track".into(), SubscribeOption::default()),
                async {
                    let handler = peer.subscribe_received().await;
                    peer.accept(handler).await;
                }
            )
        })
        .await;
        Self {
            connections: vec![session.context().connection()],
            session,
            endpoint,
            peers: vec![peer],
            subscription: subscribed.unwrap(),
            unsubscribed: false,
            served: None,
            publish_done: None,
            told: Told::default(),
            timers_ran_out: false,
            held: None,
        }
    }

    /// Takes one step of the model. Returns whether the code is free to take
    /// the next one, the release of the previous connection, along with it.
    async fn step(&mut self, before: &ModelState, after: &ModelState, releases_next: bool) -> bool {
        let beyond_the_model =
            after.action == "routerReadsGoAway" && before.observed.current + 1 == CONNECTIONS;
        self.timers_ran_out = match after.action.as_str() {
            "routerMigrated" => {
                after.observed.subscribed != Subscribed::Active(after.observed.current)
            }
            "graceElapsed" | "routerMigrationFailed" => true,
            _ => self.timers_ran_out || beyond_the_model,
        };
        let free_to_release = self.timers_ran_out
            && after.previous_is_unserved()
            && self.held != after.observed.previous;
        if free_to_release && !releases_next {
            self.hold(after.observed.previous.unwrap());
        }
        self.act(before, after).await;
        if beyond_the_model {
            self.refuse_the_token().await;
        }
        self.settle().await;
        free_to_release && releases_next
    }

    async fn act(&mut self, before: &ModelState, after: &ModelState) {
        let current = before.observed.current;
        match after.action.as_str() {
            "peerSendsGoAway" => self
                .peer(current)
                .server
                .go_away(URL.to_string())
                .await
                .unwrap(),
            "peerCloses" => self.peer_closes(after.connection.unwrap(), after.reconnectable),
            "peerSubscribes" => {
                let mut subscriber = self.peer(0).server.subscriber();
                tokio::spawn(async move {
                    subscriber
                        .subscribe(["ns"].into(), "served".into(), SubscribeOption::default())
                        .await
                });
            }
            "peerUnsubscribes" => {
                let request_id = self.served_id().unwrap().get();
                self.peer(0)
                    .server
                    .context()
                    .connection()
                    .control
                    .notify(Notification::Unsubscribe(Unsubscribe { request_id }))
                    .await
                    .unwrap();
            }
            "peerEndsSubscription" => {
                let (Subscribed::Active(connection) | Subscribed::Staying(connection)) =
                    before.observed.subscribed
                else {
                    panic!("the model ends a subscription that is over");
                };
                let peer = self.peer(connection);
                peer.server
                    .publisher()
                    .publish_done(
                        peer.serves.as_ref().unwrap(),
                        PublishDoneCode::TrackEnded,
                        0,
                        String::new(),
                    )
                    .await
                    .unwrap();
            }
            "appClosesSession" => self.session.close().await,
            "appSendsSubscribeOk" => {
                let (handler, subscription) = self.served.as_mut().unwrap();
                let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                *subscription = Some(handler.into_subscription(track_alias));
            }
            // The end of `ok`, with nothing to do for a SUBSCRIBE served on receipt.
            "appServes" => {}
            "appStartsPublishDone" => self.start_publish_done().await,
            "appFinishesPublishDone" => {
                let PendingPublishDone { write, sent } = self.publish_done.take().unwrap();
                write.send(()).unwrap();
                sent.await.unwrap().unwrap();
                if before.observed.transports[0] == Transport::Open {
                    let done = self
                        .peer(0)
                        .received(|event| match event {
                            SessionEvent::PublishDone(handler) => Some(handler.request_id()),
                            _ => None,
                        })
                        .await;
                    assert_eq!(done, self.served_id().unwrap().get());
                }
            }
            "appUnsubscribes" => {
                self.unsubscribed = true;
                let subscriber = self.session.subscriber();
                let subscription = self.subscription.clone();
                // PUBLISH_DONE may be holding the control stream.
                tokio::spawn(async move { subscriber.unsubscribe(&subscription).await });
            }
            "routerReadsGoAway" => self.hand_on(current, RouterEvent::GoAway),
            "routerReadsUnsubscribe" => self.hand_on(0, RouterEvent::Unsubscribe),
            "routerReadsCurrentDisconnected" => self.hand_on(current, RouterEvent::Disconnected),
            "routerReadsPreviousDisconnected" => {
                self.hand_on(before.observed.previous.unwrap(), RouterEvent::Disconnected)
            }
            "graceElapsed" => tokio::time::sleep(PREVIOUS_CONNECTION_QUIET).await,
            "routerReleasesPrevious" => {
                if self.held.take().is_some() {
                    let previous = before.observed.previous.unwrap();
                    self.connections[previous as usize].stop_serving(HOLD);
                    self.session.context().note_served_changed();
                }
            }
            "routerMigrated" => {
                let carried = before.observed.subscribed == Subscribed::Active(current);
                let accepts = after.observed.subscribed == Subscribed::Active(current + 1);
                self.migrate(carried, accepts).await;
            }
            "routerMigrationFailed" if before.reads_current => self.refuse_the_token().await,
            "routerMigrationFailed" => self.refuse_every_attempt().await,
            other => panic!("unknown action {other}"),
        }
    }

    fn peer(&self, connection: u64) -> &Peer {
        &self.peers[connection as usize]
    }

    fn hand_on(&mut self, connection: u64, event: RouterEvent) {
        self.peers[connection as usize].valve.hand_on(event);
    }

    fn hold(&mut self, previous: u64) {
        self.connections[previous as usize].serve(HOLD);
        self.held = Some(previous);
    }

    fn served_id(&self) -> Option<LogicalId> {
        let (handler, _) = self.served.as_ref()?;
        Some(LogicalId::new(handler.request_id()))
    }

    fn peer_closes(&self, connection: u64, reconnectable: bool) {
        let peer = self.peer(connection);
        let after_go_away = self.connections[connection as usize].go_away_received();
        match (reconnectable, after_go_away) {
            (true, false) => peer.cut.notify_one(),
            (true, true) | (false, false) => peer
                .server
                .close_with_error(TerminationErrorCode::NoError, ""),
            (false, true) => peer
                .server
                .close_with_error(TerminationErrorCode::InternalError, ""),
        }
    }

    async fn start_publish_done(&mut self) {
        let connection = self.connections[0].clone();
        let (write, written) = oneshot::channel();
        tokio::spawn(async move {
            let _held = connection.control.hold_draft14_send_stream().await;
            let _ = written.await;
        });
        settle().await;
        let publisher = self.session.publisher();
        let (_, subscription) = self.served.as_ref().unwrap();
        let subscription = subscription.clone().unwrap();
        let sent = tokio::spawn(async move {
            publisher
                .publish_done(&subscription, PublishDoneCode::TrackEnded, 0, String::new())
                .await
        });
        self.publish_done = Some(PendingPublishDone { write, sent });
    }

    /// Fails a move while the current connection is read: only a server that
    /// refuses the token twice ends the attempts then.
    async fn refuse_the_token(&self) {
        let version = self.session.context().connection().control.version();
        for _ in 0..2 {
            self.endpoint
                .fail(SetupRejected {
                    code: version.termination_code(TerminationErrorCode::Unauthorized),
                    reason: String::new(),
                })
                .await;
        }
    }

    /// Fails a move after the current connection closed: the router retries
    /// until its limit.
    async fn refuse_every_attempt(&self) {
        let refuse = async {
            loop {
                self.endpoint.fail(anyhow::anyhow!("unreachable")).await;
            }
        };
        let _: Result<(), _> = tokio::time::timeout(RECONNECT_LIMIT, refuse).await;
    }

    async fn migrate(&mut self, carried: bool, accepts: bool) {
        let Attempt {
            lineage,
            to_router,
            answer,
        } = self.endpoint.attempt().await;
        let (connection, control_receiver, mut peer) = Peer::establish(lineage, to_router).await;
        assert!(answer.send(Ok((connection, control_receiver))).is_ok());
        if carried {
            let handler = peer.subscribe_received().await;
            if accepts {
                peer.accept(handler).await;
            } else {
                handler
                    .redirect(Redirect::default(), String::new())
                    .await
                    .unwrap();
            }
        }
        settle().await;
        self.connections.push(self.session.context().connection());
        self.peers.push(peer);
    }

    async fn settle(&mut self) {
        settle().await;
        for peer in &mut self.peers {
            peer.valve.collect();
        }
        settle().await;
        while let Some(event) = self.session.receive_event().now_or_never() {
            match event.unwrap() {
                SessionEvent::Subscribe(handler) => self.served = Some((handler, None)),
                SessionEvent::Unsubscribe(handler) if handler.subscribe_id() == HOLD.get() => {}
                SessionEvent::Unsubscribe(handler) => {
                    assert_eq!(
                        Some(LogicalId::new(handler.subscribe_id())),
                        self.served_id()
                    );
                    self.told.unsubscribed += 1;
                }
                SessionEvent::PublishDone(handler) => {
                    assert_eq!(handler.request_id(), self.subscription.request_id());
                    self.told.subscription_ended += 1;
                }
                SessionEvent::Disconnected() => self.told.disconnected += 1,
                other => panic!("the model has no {other:?}"),
            }
        }
    }

    fn subscribed(&self) -> Subscribed {
        if self.unsubscribed || self.told.subscription_ended > 0 {
            return Subscribed::Ended;
        }
        let id = LogicalId::new(self.subscription.request_id());
        let current = self.session.context().connection();
        let carrier = self
            .session
            .context()
            .live_connections()
            .into_iter()
            .find(|connection| connection.wire_request_id(id).is_some());
        match carrier {
            Some(carrier) if Arc::ptr_eq(&carrier, &current) => {
                Subscribed::Active(carrier.generation)
            }
            Some(carrier) => Subscribed::Staying(carrier.generation),
            None => Subscribed::Cut,
        }
    }

    fn check(&self, model: &ModelState) {
        let mut observed = self.observed();
        // The model keeps events queued on connections nobody reads any more.
        observed
            .unread
            .retain(|connection, _| model.observed.unread.contains_key(connection));
        assert_eq!(observed, model.observed, "the code against the model");
    }

    fn observed(&self) -> Observed {
        let live = self.session.context().live_connections();
        let current = live[0].generation;
        let previous = live.get(1).map(|connection| connection.generation);
        Observed {
            current,
            previous,
            transports: (0..CONNECTIONS)
                .map(|connection| match self.peers.get(connection as usize) {
                    None => Transport::Unopened,
                    Some(peer) if peer.server.closed().now_or_never().is_some() => {
                        Transport::Closed
                    }
                    Some(_) => Transport::Open,
                })
                .collect(),
            closed_locally: self
                .connections
                .iter()
                .filter(|connection| connection.closed_locally())
                .map(|connection| connection.generation)
                .collect(),
            unread: self
                .peers
                .iter()
                .zip(0..)
                .map(|(peer, connection)| (connection, peer.valve.unread.keys().copied().collect()))
                .collect(),
            migrating: self.endpoint.is_connecting(),
            finished: self.session.closed().now_or_never().is_some(),
            served: self
                .served_id()
                .is_some_and(|served| self.connections[0].serves(served)),
            subscribed: self.subscribed(),
            told: self.told.clone(),
        }
    }
}

fn id(value: &Value) -> Option<u64> {
    match tag(value) {
        "NoPrevious" => None,
        "Previous" => Some(uint(&value["value"])),
        other => panic!("unknown PreviousSlot {other}"),
    }
}

fn ids(value: &Value) -> BTreeSet<u64> {
    set(value).iter().map(uint).collect()
}

fn model_state(state: &Value, unsubscribed: bool) -> ModelState {
    let model = var(state, "s");
    let current = uint(&model["current"]);
    let previous = id(&model["previous"]);
    let finished = tag(&model["phase"]) == "Finished";
    let reads_current = !finished && tag(&model["currentRead"]) == "Reading";
    let go_away = ids(&model["goAwayQueued"]);
    let disconnected = ids(&model["disconnectQueued"]);
    let unsubscribe = tag(&model["unsubscribe"]);
    let unread = reads_current
        .then_some(current)
        .into_iter()
        .chain(previous)
        .map(|connection| {
            let events = [
                (RouterEvent::GoAway, go_away.contains(&connection)),
                (
                    RouterEvent::Unsubscribe,
                    connection == 0 && unsubscribe == "Queued",
                ),
                (
                    RouterEvent::Disconnected,
                    disconnected.contains(&connection),
                ),
            ];
            let queued = events.into_iter().filter(|(_, queued)| *queued);
            (connection, queued.map(|(event, _)| event).collect())
        })
        .collect();
    let subscription = &model["sub"];
    let subscribed = match tag(subscription) {
        "SubActive" => Subscribed::Active(uint(&subscription["value"])),
        "SubStaying" => Subscribed::Staying(uint(&subscription["value"])),
        "SubEnded" => Subscribed::Ended,
        "SubCut" => Subscribed::Cut,
        other => panic!("unknown Subscription {other}"),
    };
    let mut transports = vec![Transport::Unopened; CONNECTIONS as usize];
    for (connection, transport) in map(&model["transports"]) {
        transports[uint(connection) as usize] = match tag(transport) {
            "Unopened" => Transport::Unopened,
            "Open" => Transport::Open,
            "Closed" => Transport::Closed,
            other => panic!("unknown Transport {other}"),
        };
    }
    ModelState {
        action: action(state).to_string(),
        connection: nondet(state, "c").map(uint),
        reconnectable: nondet(state, "reconnectable").is_some_and(boolean),
        reads_current,
        observed: Observed {
            current,
            previous,
            transports,
            closed_locally: ids(&model["closedLocally"]),
            unread,
            migrating: tag(&model["migration"]) != "NoMigration",
            finished,
            served: boolean(&model["served"]),
            subscribed,
            told: Told {
                subscription_ended: usize::from(subscribed == Subscribed::Ended && !unsubscribed),
                unsubscribed: usize::from(
                    unsubscribe == "Handled" || tag(&model["srv"]) == "SrvRetired",
                ),
                disconnected: usize::from(finished),
            },
        },
    }
}

fn model_states(trace: &Trace) -> Vec<ModelState> {
    let mut unsubscribed = false;
    let mut states: Vec<ModelState> = trace
        .states
        .iter()
        .map(|state| {
            unsubscribed |= action(state) == "appUnsubscribes";
            model_state(state, unsubscribed)
        })
        .collect();
    // Whether a closed connection is replaced depends on how the peer closed
    // it, which the model picks only when the router reads the close.
    for index in 0..states.len() {
        if states[index].action == "peerCloses" {
            let closed = states[index].connection.unwrap();
            states[index].reconnectable = closed + 1 < CONNECTIONS
                && states[index..].iter().any(|state| {
                    state.action == "routerReadsCurrentDisconnected"
                        && state.observed.current == closed
                        && state.reconnectable
                });
        }
    }
    states
}

async fn replay(trace: &Trace) {
    let states = model_states(trace);
    let mut driver = Driver::new().await;
    driver.check(&states[0]);
    for (index, steps) in states.windows(2).enumerate() {
        let [before, after] = steps else {
            unreachable!("windows of two states")
        };
        eprintln!(
            "{} step {}: {} {:?}",
            trace.path.display(),
            index + 1,
            after.action,
            after.observed
        );
        let releases_next = states
            .get(index + 2)
            .is_some_and(|next| next.action == "routerReleasesPrevious");
        let released = driver.step(before, after, releases_next).await;
        if !released {
            driver.check(after);
        }
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_router_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
