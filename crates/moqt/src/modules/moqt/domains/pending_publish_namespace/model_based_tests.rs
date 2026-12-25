use std::{collections::BTreeSet, mem, sync::Arc};

use futures::FutureExt;
use serde_json::Value;
use tokio::task::{self, JoinHandle};
use tracing::Span;

use super::PendingPublishNamespace;
use crate::{
    RequestFailure, Session, SessionEvent, TrackNamespace,
    modules::{
        moqt::{
            control_plane::error_codes::RequestErrorCode,
            domains::{
                connection::{Connection, Lineage, LogicalId, ServedRequest},
                session::Follow,
                session_context::SessionContext,
                session_events,
            },
            version::Version,
        },
        test_support::{
            in_memory_connection,
            namespace_steps::{NamespaceStep, NamespaceSteps},
            next_event,
            quint_replay::{Trace, action, boolean, map, nondet, set, tag, traces, var},
            scripted_endpoint::ScriptedEndpoint,
            settle, within,
        },
    },
    namespace::PublishNamespaceHandler,
};

const URL: &str = "moqt://localhost";
/// The connections `C1` and `C2` of the model.
const CONNECTIONS: usize = 2;
/// A SUBSCRIBE the model does not have. Serving it on the first connection
/// keeps the code from retiring that connection before the model does.
const HOLD: LogicalId = LogicalId::new(u64::MAX - 1);

fn namespace() -> TrackNamespace {
    TrackNamespace::from(["live", "room"])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handle {
    None,
    Sending,
    Pending,
    Accepted,
    Lost,
    Refused,
    Withdrawn,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    Wanted,
    CancelReceived,
    Withdrawing,
    Withdrawn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    None,
    OkInFlight,
    ErrorInFlight,
    ClosedInFlight,
    WithdrawnInFlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Migration {
    NotMoved,
    Locked,
    Moved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    handle: Handle,
    intent: Intent,
    conn: u64,
    answer: Answer,
    published: bool,
    /// `None` while `migrate` holds the `carried` write lock, which hides it.
    carried: Option<bool>,
    migration: Migration,
    current: u64,
    live: BTreeSet<u64>,
    peer: [bool; CONNECTIONS],
}

struct ModelState {
    action: String,
    accepts: bool,
    canceller: Option<u64>,
    /// The connection `forget` started from.
    forget: Option<u64>,
    observed: Observed,
}

enum AppHandle {
    None,
    Announcing(JoinHandle<Result<PendingPublishNamespace, RequestFailure>>),
    Pending(Box<PendingPublishNamespace>),
    Accepting(JoinHandle<Result<(), RequestFailure>>),
    Answered(Handle),
    Dropped,
}

enum Withdrawal {
    None,
    Running(JoinHandle<anyhow::Result<()>>),
    Done,
}

/// The answer to the application's PUBLISH_NAMESPACE, which the peer writes
/// only when the application takes it.
struct HeldAnswer {
    connection: u64,
    handler: PublishNamespaceHandler,
    accepts: bool,
    /// `publish_namespace_done` cancelled the request before the answer was
    /// taken.
    withdrawn: bool,
}

struct Peer {
    server: Session,
    /// The peer accepted a PUBLISH_NAMESPACE of the namespace and neither
    /// received PUBLISH_NAMESPACE_DONE nor sent PUBLISH_NAMESPACE_CANCEL since.
    announces: bool,
}

impl Peer {
    fn is_closed(&self) -> bool {
        self.server.closed().now_or_never().is_some()
    }

    async fn announcement_received(&self) -> PublishNamespaceHandler {
        let SessionEvent::PublishNamespace(handler) = next_event(&self.server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        assert_eq!(handler.track_namespace, namespace());
        handler
    }

    /// Reads what the session under test sent; answers a PUBLISH_NAMESPACE
    /// at once if `answers`.
    async fn read(&mut self, answers: bool) {
        while let Some(Ok(event)) = self.server.receive_event().now_or_never() {
            match event {
                SessionEvent::PublishNamespace(handler) if answers => {
                    assert_eq!(handler.track_namespace, namespace());
                    handler.ok().await.unwrap();
                    self.announces = true;
                }
                SessionEvent::PublishNamespaceDone(handler) => {
                    assert_eq!(handler.track_namespace, namespace());
                    self.announces = false;
                }
                SessionEvent::Disconnected() => {}
                other => panic!("the model has no {other:?} at the peer"),
            }
        }
    }
}

struct Driver {
    session: Session,
    endpoint: Arc<ScriptedEndpoint>,
    first: Arc<Connection>,
    peers: Vec<Peer>,
    handle: AppHandle,
    conn: u64,
    answer: Option<HeldAnswer>,
    unanswered: Vec<HeldAnswer>,
    withdrawal: Withdrawal,
    cancel_heard: bool,
}

impl Driver {
    async fn new() -> Self {
        let endpoint = Arc::new(ScriptedEndpoint::default());
        let (to_router, connection_events) = session_events::channel();
        let (connection, control_receiver, server) = in_memory_connection(
            Version::Draft18,
            |source| source,
            Lineage::first(true),
            to_router,
        )
        .await;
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
        let first = session.context().connection();
        first.serve(HOLD, ServedRequest::Subscribe);
        session.context().namespace_steps.hold();
        Self {
            session,
            endpoint,
            first,
            peers: vec![Peer {
                server,
                announces: false,
            }],
            handle: AppHandle::None,
            conn: 0,
            answer: None,
            unanswered: Vec::new(),
            withdrawal: Withdrawal::None,
            cancel_heard: false,
        }
    }

    fn steps(&self) -> &NamespaceSteps {
        &self.session.context().namespace_steps
    }

    fn held_at(&self, task: task::Id, wanted: impl Fn(NamespaceStep) -> bool) -> bool {
        self.steps()
            .held()
            .into_iter()
            .any(|(held, step)| held == Some(task) && wanted(step))
    }

    fn release(&self, wanted: NamespaceStep) {
        let Some((Some(task), _)) = self
            .steps()
            .held()
            .into_iter()
            .find(|(_, step)| *step == wanted)
        else {
            panic!("no task waits at {wanted:?}");
        };
        self.steps().release(task);
    }

    fn current(&self) -> u64 {
        self.session.context().connection().generation
    }

    fn live(&self) -> BTreeSet<u64> {
        self.session
            .context()
            .live_connections()
            .iter()
            .map(|connection| connection.generation)
            .collect()
    }

    async fn act(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "begin" => self.begin(after.accepts).await,
            "record" => self.release(NamespaceStep::Record),
            "takeAnswer" => self.take_answer().await,
            "dropHandle" => {
                let AppHandle::Pending(pending) =
                    mem::replace(&mut self.handle, AppHandle::Dropped)
                else {
                    panic!("the model drops a handle the application does not hold");
                };
                drop(pending);
                // The cancelled request takes no answer any more. The peer
                // keeps its handler: dropping it would refuse the request
                // before the peer reads the cancel.
                self.unanswered.extend(self.answer.take());
            }
            "forgetCarried" => self.forget_carried().await,
            "done" => {
                let publisher = self.session.publisher();
                self.withdrawal = Withdrawal::Running(tokio::spawn(async move {
                    publisher.publish_namespace_done(namespace()).await
                }));
            }
            "doneFinish" => {
                let live = self.live();
                if let Some(held) = &mut self.answer {
                    held.withdrawn = live.contains(&held.connection);
                }
                self.release(NamespaceStep::DoneFinish);
            }
            "peerCancels" => {
                let peer = &mut self.peers[after.canceller.unwrap() as usize];
                peer.server
                    .publisher()
                    .publish_namespace_cancel(namespace())
                    .await
                    .unwrap();
                peer.announces = false;
            }
            "migrateLock" => self.start_migration().await,
            "migrateFinish" => self.finish_migration().await,
            "retireOld" => {
                self.first.stop_serving(HOLD);
                self.session.context().note_served_changed();
            }
            other => panic!("unknown action {other}"),
        }
    }

    async fn begin(&mut self, accepts: bool) {
        let current = self.current();
        let publisher = self.session.publisher();
        self.handle = AppHandle::Announcing(tokio::spawn(async move {
            publisher.begin_publish_namespace(namespace()).await
        }));
        let peer = &mut self.peers[current as usize];
        let handler = peer.announcement_received().await;
        peer.announces = accepts;
        self.conn = current;
        self.answer = Some(HeldAnswer {
            connection: current,
            handler,
            accepts,
            withdrawn: false,
        });
    }

    /// The peer writes the answer, unless its connection closed; then the
    /// application takes it.
    async fn take_answer(&mut self) {
        let HeldAnswer {
            connection,
            handler,
            accepts,
            ..
        } = self.answer.take().expect("an answer is in flight");
        if self.live().contains(&connection) {
            let written = if accepts {
                handler.ok().await
            } else {
                handler
                    .error(RequestErrorCode::Uninterested, String::new())
                    .await
            };
            // Fails when `publish_namespace_done` has cancelled the request; the
            // states compared after the step show what `accepted` then tells.
            let _ = written;
        }
        if let AppHandle::Pending(pending) = mem::replace(&mut self.handle, AppHandle::None) {
            self.handle = AppHandle::Accepting(tokio::spawn((*pending).accepted()));
        } else {
            self.handle = AppHandle::Dropped;
        }
    }

    /// Releases every forget in the order they started. The code starts one
    /// for each of a refusal, a dropped handle and a cancel where the model
    /// folds the later ones into the first; they find nothing left to remove.
    async fn forget_carried(&mut self) {
        let forgets: Vec<task::Id> = self
            .steps()
            .held()
            .into_iter()
            .filter(|(_, step)| matches!(step, NamespaceStep::ForgetCarried(_)))
            .filter_map(|(task, _)| task)
            .collect();
        for task in forgets {
            self.steps().release(task);
            settle().await;
        }
    }

    async fn start_migration(&mut self) {
        self.peers[0].server.go_away(URL.to_string()).await.unwrap();
        let attempt = self.endpoint.attempt().await;
        let (connection, control_receiver, server) = in_memory_connection(
            Version::Draft18,
            |source| source,
            attempt.lineage,
            attempt.to_router,
        )
        .await;
        assert!(
            attempt
                .answer
                .send(Ok((connection, control_receiver)))
                .is_ok()
        );
        self.peers.push(Peer {
            server,
            announces: false,
        });
    }

    async fn finish_migration(&mut self) {
        self.release(NamespaceStep::MigrateFinish);
        within(async {
            while self.current() == 0 {
                settle().await;
                self.peers[1].read(true).await;
            }
        })
        .await;
    }

    async fn settle(&mut self) {
        settle().await;
        for peer in &mut self.peers {
            peer.read(false).await;
        }
        while let Some(event) = self.session.receive_event().now_or_never() {
            match event.unwrap() {
                SessionEvent::PublishNamespaceCancel(cancel) => {
                    assert_eq!(cancel.track_namespace(), &namespace());
                    self.cancel_heard = true;
                }
                other => panic!("the model has no {other:?}"),
            }
        }
        settle().await;
        self.collect_finished().await;
    }

    async fn collect_finished(&mut self) {
        match &mut self.handle {
            AppHandle::Announcing(announcing) if announcing.is_finished() => {
                let pending = announcing
                    .await
                    .unwrap()
                    .expect("announce sent the request");
                self.handle = AppHandle::Pending(Box::new(pending));
            }
            AppHandle::Accepting(accepting) if accepting.is_finished() => {
                self.handle = AppHandle::Answered(match accepting.await.unwrap() {
                    Ok(()) => Handle::Accepted,
                    Err(RequestFailure::SessionClosed(_)) => Handle::Lost,
                    Err(RequestFailure::Rejected { .. }) => Handle::Refused,
                    Err(RequestFailure::Withdrawn) => Handle::Withdrawn,
                    Err(other) => panic!("the model has no {other:?}"),
                });
            }
            _ => {}
        }
        if let Withdrawal::Running(withdrawing) = &mut self.withdrawal
            && withdrawing.is_finished()
        {
            withdrawing.await.unwrap().unwrap();
            self.withdrawal = Withdrawal::Done;
        }
    }

    fn handle(&self) -> Handle {
        match &self.handle {
            AppHandle::None => Handle::None,
            AppHandle::Announcing(announcing)
                if self.held_at(announcing.id(), |step| step == NamespaceStep::Record) =>
            {
                Handle::Sending
            }
            AppHandle::Announcing(_) => panic!("announce waits outside its steps"),
            AppHandle::Pending(_) => Handle::Pending,
            // Only a refusal makes `accepted` forget the record.
            AppHandle::Accepting(accepting)
                if self.held_at(accepting.id(), |step| {
                    matches!(step, NamespaceStep::ForgetCarried(_))
                }) =>
            {
                Handle::Refused
            }
            AppHandle::Accepting(_) => panic!("accepted waits outside its steps"),
            AppHandle::Answered(handle) => *handle,
            AppHandle::Dropped => Handle::Dropped,
        }
    }

    fn intent(&self) -> Intent {
        match &self.withdrawal {
            Withdrawal::Done => Intent::Withdrawn,
            Withdrawal::Running(withdrawing)
                if self.held_at(withdrawing.id(), |step| step == NamespaceStep::DoneFinish) =>
            {
                Intent::Withdrawing
            }
            Withdrawal::Running(_) => panic!("publish_namespace_done waits outside its steps"),
            Withdrawal::None if self.cancel_heard => Intent::CancelReceived,
            Withdrawal::None => Intent::Wanted,
        }
    }

    fn answer(&self) -> Answer {
        match &self.answer {
            None => Answer::None,
            Some(held) if held.withdrawn => Answer::WithdrawnInFlight,
            Some(held) if !self.live().contains(&held.connection) => Answer::ClosedInFlight,
            Some(held) if held.accepts => Answer::OkInFlight,
            Some(_) => Answer::ErrorInFlight,
        }
    }

    fn migration(&self) -> Migration {
        let locked = self
            .steps()
            .held()
            .iter()
            .any(|(_, step)| *step == NamespaceStep::MigrateFinish);
        match (locked, self.current()) {
            (true, _) => Migration::Locked,
            (false, 0) => Migration::NotMoved,
            (false, _) => Migration::Moved,
        }
    }

    /// The connections the forgets waiting for the `carried` lock started
    /// from; a refusal or a dropped handle starts from the request's.
    fn forgets(&self) -> Vec<u64> {
        self.steps()
            .held()
            .into_iter()
            .filter_map(|(_, step)| match step {
                NamespaceStep::ForgetCarried(from) => Some(from.unwrap_or(self.conn)),
                _ => None,
            })
            .collect()
    }

    fn observed(&self) -> Observed {
        let context = self.session.context();
        let migration = self.migration();
        Observed {
            handle: self.handle(),
            intent: self.intent(),
            conn: self.conn,
            answer: self.answer(),
            published: context.publishes_namespace(&namespace()),
            carried: (migration != Migration::Locked).then(|| {
                context
                    .carried_published_namespaces()
                    .contains(&namespace())
            }),
            migration,
            current: self.current(),
            live: self.live(),
            peer: std::array::from_fn(|connection| {
                self.peers
                    .get(connection)
                    .is_some_and(|peer| peer.announces && !peer.is_closed())
            }),
        }
    }

    fn check(&self, model: &ModelState) {
        assert_eq!(
            self.observed(),
            model.observed,
            "the code against the model"
        );
        let forgets = self.forgets();
        match model.forget {
            None => assert!(forgets.is_empty(), "forgets {forgets:?} the model has not"),
            Some(from) => assert!(
                forgets.contains(&from),
                "no forget from {from} among {forgets:?}"
            ),
        }
    }
}

fn connection(value: &Value) -> u64 {
    match value.as_str().unwrap() {
        "c1" => 0,
        "c2" => 1,
        other => panic!("unknown connection {other}"),
    }
}

fn model_state(state: &Value) -> ModelState {
    let model = var(state, "s");
    let migration = match tag(&model["migration"]) {
        "NotMoved" => Migration::NotMoved,
        "Locked" => Migration::Locked,
        "Moved" => Migration::Moved,
        other => panic!("unknown Migration {other}"),
    };
    let mut peer = [false; CONNECTIONS];
    for (key, announces) in map(&model["peer"]) {
        peer[connection(key) as usize] = boolean(announces);
    }
    ModelState {
        action: action(state).to_string(),
        accepts: nondet(state, "accepts").is_some_and(boolean),
        canceller: nondet(state, "c").map(connection),
        forget: match tag(&model["forget"]) {
            "NoForget" => None,
            "AwaitCarried" => Some(connection(&model["forget"]["value"])),
            other => panic!("unknown Forget {other}"),
        },
        observed: Observed {
            handle: match tag(&model["handle"]) {
                "NoHandle" => Handle::None,
                "Sending" => Handle::Sending,
                "Pending" => Handle::Pending,
                "Accepted" => Handle::Accepted,
                "Lost" => Handle::Lost,
                "Refused" => Handle::Refused,
                "WithdrawnRequest" => Handle::Withdrawn,
                "Dropped" => Handle::Dropped,
                other => panic!("unknown Handle {other}"),
            },
            intent: match tag(&model["intent"]) {
                "Wanted" => Intent::Wanted,
                "CancelReceived" => Intent::CancelReceived,
                "Withdrawing" => Intent::Withdrawing,
                "Withdrawn" => Intent::Withdrawn,
                other => panic!("unknown Intent {other}"),
            },
            conn: connection(&model["conn"]),
            answer: match tag(&model["answer"]) {
                "NoAnswer" => Answer::None,
                "OkInFlight" => Answer::OkInFlight,
                "ErrorInFlight" => Answer::ErrorInFlight,
                "ClosedInFlight" => Answer::ClosedInFlight,
                "WithdrawnInFlight" => Answer::WithdrawnInFlight,
                other => panic!("unknown Answer {other}"),
            },
            published: boolean(&model["published"]),
            carried: (migration != Migration::Locked).then(|| boolean(&model["carried"])),
            migration,
            current: connection(&model["current"]),
            live: set(&model["live"]).iter().map(connection).collect(),
            peer,
        },
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new().await;
    driver.check(&states[0]);
    for (index, after) in states.iter().enumerate().skip(1) {
        eprintln!(
            "{} step {index}: {} {:?}",
            trace.path.display(),
            after.action,
            after.observed
        );
        driver.act(after).await;
        driver.settle().await;
        driver.check(after);
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_namespace_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
