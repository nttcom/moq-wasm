use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Write,
};

use model_traces::{Trace, traces};
use moqt::namespace::NamespaceInterest;
use tokio::{
    runtime::{Builder, RngSeed, Runtime},
    sync::mpsc,
    task::{self, JoinHandle},
};

use self::model::{Cleanup, Phase, Side, State, Step};
use super::*;
use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            publish_namespace::PublishNamespace, publish_namespace_done::PublishNamespaceDone,
            subscribe_namespace::SubscribeNameSpace, unsubscribe_namespace::UnsubscribeNamespace,
        },
        session_workers::session_cleanup::cleanup_session,
    },
    domain::session_id::SessionId,
    session::{Session, moqt_session_event::MoqtSessionEvent, session_repository::SessionAdded},
    test_support::{
        in_memory_route_registry::InMemoryRouteRegistry,
        mock_session::session_repository,
        namespace_steps::NamespaceStep,
        ns,
        scripted_session::{ScriptedPeer, Sent},
        steps::settle,
        within,
    },
};

mod model;

const NAMESPACE: &str = "ns";
/// Does not cover `NAMESPACE`, so the relay sends no announcement, which the
/// model leaves out.
const PREFIX: &str = "prefix";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    PublishNamespace,
    PublishNamespaceDone,
    SubscribeNamespace,
    UnsubscribeNamespace,
}

impl Request {
    fn route(self) -> NamespaceRoute {
        match self {
            Self::PublishNamespace | Self::PublishNamespaceDone => publisher_route(),
            Self::SubscribeNamespace | Self::UnsubscribeNamespace => subscriber_route(),
        }
    }

    fn joins(self) -> bool {
        matches!(self, Self::PublishNamespace | Self::SubscribeNamespace)
    }
}

fn publisher_route() -> NamespaceRoute {
    NamespaceRoute::Publisher(ns(NAMESPACE))
}

fn subscriber_route() -> NamespaceRoute {
    NamespaceRoute::Subscriber(ns(PREFIX))
}

struct Client {
    session_id: SessionId,
    session: Arc<dyn Session>,
    scripted: ScriptedPeer,
    request: Option<(Request, JoinHandle<()>)>,
    published_request_id: Option<u64>,
    cleanup: Option<JoinHandle<()>>,
    /// The model's progress through `cleanup_session`, which stops only at
    /// the reconcile of a route its session was the last client of.
    cleanup_phase: Cleanup,
}

impl Client {
    async fn sent_event(&self) -> MoqtSessionEvent {
        within(self.session.receive_moqt_session_event())
            .await
            .unwrap()
    }

    fn request_task(&self) -> task::Id {
        let Some((_, task)) = &self.request else {
            unreachable!("the client's phase was compared");
        };
        task.id()
    }
}

struct Driver {
    ctx: RelayContext,
    route_registry: Arc<InMemoryRouteRegistry>,
    _session_added_receiver: mpsc::UnboundedReceiver<SessionAdded>,
    next_session_id: SessionId,
    clients: BTreeMap<String, Client>,
}

impl Driver {
    async fn new(initial: &State) -> Self {
        let (repository, session_added_receiver) = session_repository();
        let route_registry = Arc::new(InMemoryRouteRegistry::default());
        let ctx = RelayContext::for_test_on(
            Arc::new(tokio::sync::Mutex::new(repository)),
            route_registry.clone(),
        );
        ctx.namespaces.steps.hold();
        let mut driver = Self {
            ctx,
            route_registry,
            _session_added_receiver: session_added_receiver,
            next_session_id: 1,
            clients: BTreeMap::new(),
        };
        for name in initial.cleanup.keys() {
            driver.connect(name).await;
        }
        driver
    }

    async fn connect(&mut self, name: &str) {
        let session_id = self.next_session_id;
        self.next_session_id += 1;
        let (new_session, scripted) = ScriptedPeer::new_session(session_id);
        let session = {
            let mut repository = self.ctx.forwarder.repository.lock().await;
            repository.add(new_session);
            repository.session(session_id).unwrap()
        };
        let client = Client {
            session_id,
            session,
            scripted,
            request: None,
            published_request_id: None,
            cleanup: None,
            cleanup_phase: Cleanup::None,
        };
        self.clients.insert(name.to_owned(), client);
    }

    async fn step(&mut self, step: &Step) {
        let name = step.client();
        match step.action.as_str() {
            "publishNamespace" => self.request(&name, Request::PublishNamespace).await,
            "publishNamespaceDone" => self.request(&name, Request::PublishNamespaceDone).await,
            "subscribeNamespace" => self.request(&name, Request::SubscribeNamespace).await,
            "unsubscribeNamespace" => self.request(&name, Request::UnsubscribeNamespace).await,
            "reconcilePublisher" | "reconcileSubscriber" => {
                self.reconcile(self.clients[&name].request_task(), step.registered())
                    .await;
            }
            "rollBackPublisher" | "rollBackSubscriber" => {
                self.release(self.clients[&name].request_task()).await;
            }
            "disconnect" => self.disconnect(&name).await,
            "cleanupPrefix" => {
                self.clean_up(&name, &subscriber_route(), step.registered())
                    .await;
                self.clients.get_mut(&name).unwrap().cleanup_phase = Cleanup::Namespace;
            }
            "cleanupNamespace" => {
                self.clean_up(&name, &publisher_route(), step.registered())
                    .await;
                self.reconnect(&name).await;
            }
            other => panic!("unknown action {other}"),
        }
        self.pass_withdrawals().await;
        self.end_answered_requests().await;
    }

    async fn release(&self, task: task::Id) {
        self.ctx.namespaces.steps.release(task);
        settle().await;
    }

    /// A withdrawal reads its subscribers, none here, within the step that
    /// started it.
    async fn pass_withdrawals(&self) {
        while let Some((task, _)) = self
            .ctx
            .namespaces
            .steps
            .held()
            .into_iter()
            .find(|(_, step)| matches!(step, NamespaceStep::Withdraw(_)))
        {
            self.release(task).await;
        }
    }

    async fn reconcile(&self, task: task::Id, registered: bool) {
        if !registered {
            self.route_registry.fail_next_namespace_registration();
        }
        self.release(task).await;
        self.route_registry.forget_registration_failure();
    }

    async fn request(&mut self, name: &str, request: Request) {
        let client = self.clients.get_mut(name).unwrap();
        let (ctx, session_id) = (self.ctx.clone(), client.session_id);
        let task = match request {
            Request::PublishNamespace => {
                client.scripted.publish_namespace(NAMESPACE);
                let MoqtSessionEvent::PublishNamespace(handler) = client.sent_event().await else {
                    unreachable!("the peer sent PUBLISH_NAMESPACE");
                };
                client.published_request_id = Some(handler.request_id());
                tokio::spawn(async move {
                    PublishNamespace
                        .handle(&ctx, session_id, handler.as_ref())
                        .await;
                })
            }
            Request::PublishNamespaceDone => {
                let request_id = client.published_request_id.take();
                client
                    .scripted
                    .publish_namespace_done(NAMESPACE, request_id);
                let MoqtSessionEvent::PublishNamespaceDone(handler) = client.sent_event().await
                else {
                    unreachable!("the peer sent PUBLISH_NAMESPACE_DONE");
                };
                tokio::spawn(async move {
                    PublishNamespaceDone
                        .handle(&ctx, session_id, &handler)
                        .await;
                })
            }
            Request::SubscribeNamespace => {
                client
                    .scripted
                    .subscribe_namespace(PREFIX, NamespaceInterest::Namespaces);
                let MoqtSessionEvent::SubscribeNamespace(handler) = client.sent_event().await
                else {
                    unreachable!("the peer sent SUBSCRIBE_NAMESPACE");
                };
                tokio::spawn(async move {
                    SubscribeNameSpace
                        .handle(&ctx, session_id, handler.as_ref())
                        .await;
                })
            }
            Request::UnsubscribeNamespace => {
                client
                    .scripted
                    .unsubscribe_namespace(PREFIX, NamespaceInterest::Namespaces);
                let MoqtSessionEvent::UnsubscribeNamespace(handler) = client.sent_event().await
                else {
                    unreachable!("the peer sent UNSUBSCRIBE_NAMESPACE");
                };
                tokio::spawn(async move {
                    UnsubscribeNamespace
                        .handle(
                            &ctx,
                            session_id,
                            &handler.track_namespace_prefix,
                            handler.interest,
                        )
                        .await;
                })
            }
        };
        client.request = Some((request, task));
        settle().await;
    }

    async fn disconnect(&mut self, name: &str) {
        let client = self.clients.get_mut(name).unwrap();
        let (ctx, session_id) = (self.ctx.clone(), client.session_id);
        client.cleanup = Some(tokio::spawn(async move {
            cleanup_session(session_id, &ctx).await;
        }));
        client.cleanup_phase = Cleanup::Prefix;
        settle().await;
    }

    async fn clean_up(&self, name: &str, route: &NamespaceRoute, registered: bool) {
        let cleanup = self.clients[name].cleanup.as_ref().unwrap().id();
        if self.ctx.namespaces.steps.step_of(cleanup)
            == Some(NamespaceStep::Reconcile(route.clone()))
        {
            self.reconcile(cleanup, registered).await;
        }
    }

    async fn reconnect(&mut self, name: &str) {
        let cleanup = self.clients.get_mut(name).unwrap().cleanup.take().unwrap();
        assert!(cleanup.is_finished(), "the cleanup of {name} goes on");
        cleanup.await.unwrap();
        self.connect(name).await;
    }

    async fn end_answered_requests(&mut self) {
        for client in self.clients.values_mut() {
            if !matches!(&client.request, Some((_, task)) if task.is_finished()) {
                continue;
            }
            let (_, task) = client.request.take().unwrap();
            task.await.unwrap();
        }
    }

    fn observe(&self, model: &State) -> State {
        let mut held: HashMap<task::Id, NamespaceStep> =
            self.ctx.namespaces.steps.held().into_iter().collect();
        let state = self.ctx.namespaces.state();
        let publishers: BTreeSet<String> = self
            .clients
            .iter()
            .filter(|(_, client)| state.session_publishes(&ns(NAMESPACE), client.session_id))
            .map(|(name, _)| name.clone())
            .collect();
        let subscribers: BTreeSet<String> = self
            .clients
            .iter()
            .filter(|(_, client)| {
                state
                    .subscription(
                        client.session_id,
                        &ns(PREFIX),
                        NamespaceInterest::Namespaces,
                    )
                    .is_some()
            })
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(
            state.has_client_publisher(&ns(NAMESPACE)),
            !publishers.is_empty(),
            "only the clients' sessions publish the namespace"
        );
        assert_eq!(
            state.has_client_subscriber(&ns(PREFIX)),
            !subscribers.is_empty(),
            "only the clients' sessions subscribe to the prefix"
        );
        let mut phases = |route: NamespaceRoute, members: &BTreeSet<String>| {
            self.clients
                .iter()
                .map(|(name, client)| {
                    let phase = client.phase(&route, members.contains(name), &mut held);
                    (name.clone(), phase)
                })
                .collect::<BTreeMap<_, _>>()
        };
        let publisher_phase = phases(publisher_route(), &publishers);
        let subscriber_phase = phases(subscriber_route(), &subscribers);
        let mut cleanup_reconciles_namespace = BTreeSet::new();
        let mut cleanup_reconciles_prefix = BTreeSet::new();
        for (name, client) in &self.clients {
            let Some(cleanup) = client.cleanup.as_ref().filter(|task| !task.is_finished()) else {
                continue;
            };
            match held.remove(&cleanup.id()) {
                Some(NamespaceStep::Reconcile(route)) if route == subscriber_route() => {
                    cleanup_reconciles_prefix.insert(name.clone());
                    // Whether the cleanup reconciles the namespace next is in
                    // the task's locals, not in the relay's state: take the
                    // model's until the task passes this reconcile.
                    if model.cleanup_reconciles_namespace.contains(name) {
                        cleanup_reconciles_namespace.insert(name.clone());
                    }
                }
                Some(NamespaceStep::Reconcile(route)) if route == publisher_route() => {
                    cleanup_reconciles_namespace.insert(name.clone());
                }
                other => panic!("the cleanup of {name} stopped at {other:?}"),
            }
        }
        assert!(
            held.is_empty(),
            "the relay runs tasks the model does not: {held:?}"
        );
        let routes = self.route_registry.routes();
        let publisher_route_held = state.holds_route(&publisher_route());
        let subscriber_route_held = state.holds_route(&subscriber_route());
        assert_eq!(
            routes.namespace_publishers.contains(&ns(NAMESPACE)),
            publisher_route_held,
            "the route registry holds the routes the relay owns"
        );
        assert_eq!(
            routes.namespace_subscribers.contains(&ns(PREFIX)),
            subscriber_route_held,
            "the route registry holds the routes the relay owns"
        );
        State {
            publishers: Side {
                members: publishers,
                route: publisher_route_held,
                phase: publisher_phase,
            },
            subscribers: Side {
                members: subscribers,
                route: subscriber_route_held,
                phase: subscriber_phase,
            },
            cleanup: self
                .clients
                .iter()
                .map(|(name, client)| (name.clone(), client.cleanup_phase))
                .collect(),
            cleanup_reconciles_namespace,
            cleanup_reconciles_prefix,
        }
    }

    fn check(&self, model: &State) {
        let relay = self.observe(model);
        assert_eq!(relay.publishers, model.publishers, "the namespace's side");
        assert_eq!(relay.subscribers, model.subscribers, "the prefix's side");
        assert_eq!(relay, *model);
    }
}

impl Client {
    fn phase(
        &self,
        route: &NamespaceRoute,
        member: bool,
        held: &mut HashMap<task::Id, NamespaceStep>,
    ) -> Phase {
        let Some((request, task)) = self
            .request
            .as_ref()
            .filter(|(request, task)| request.route() == *route && !task.is_finished())
        else {
            if member {
                assert!(self.answered_ok(route), "a member was not answered OK");
                return Phase::Member;
            }
            return Phase::Idle;
        };
        match held.remove(&task.id()) {
            Some(NamespaceStep::Reconcile(reconciled)) if reconciled == *route => {
                match (request.joins(), member) {
                    (true, true) => Phase::Joining,
                    (true, false) => Phase::Reverting,
                    (false, _) => Phase::Leaving,
                }
            }
            Some(NamespaceStep::RollBack) => Phase::RollingBack,
            other => panic!("the request stopped at {other:?}"),
        }
    }

    fn answered_ok(&self, route: &NamespaceRoute) -> bool {
        let last = self.scripted.sent().into_iter().rfind(|sent| match route {
            NamespaceRoute::Publisher(_) => matches!(
                sent,
                Sent::PublishNamespaceOk { .. } | Sent::PublishNamespaceError(_)
            ),
            NamespaceRoute::Subscriber(_) => matches!(
                sent,
                Sent::SubscribeNamespaceOk { .. } | Sent::SubscribeNamespaceError { .. }
            ),
        });
        matches!(
            last,
            Some(Sent::PublishNamespaceOk { .. } | Sent::SubscribeNamespaceOk { .. })
        )
    }
}

fn runtime() -> Runtime {
    Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .rng_seed(RngSeed::from_bytes(b"namespace model"))
        .build()
        .unwrap()
}

async fn replay(trace: &Trace, replayed: &mut BTreeMap<String, usize>) {
    let steps: Vec<Step> = trace.states.iter().map(Step::new).collect();
    let mut driver = Driver::new(&steps[0].state).await;
    driver.check(&steps[0].state);
    for (index, step) in steps.iter().enumerate().skip(1) {
        eprintln!(
            "{} step {index}: {}{}",
            trace.path.display(),
            step.action,
            step.picked()
        );
        driver.step(step).await;
        driver.check(&step.state);
        *replayed.entry(step.action.clone()).or_default() += 1;
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();
    let mut replayed = BTreeMap::new();

    // Act / Assert
    for trace in &traces {
        runtime().block_on(replay(trace, &mut replayed));
    }
    // Not `eprintln!`, which a passing test keeps to itself.
    writeln!(std::io::stderr(), "replayed steps: {replayed:?}").unwrap();
}
