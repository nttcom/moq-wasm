use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Write,
    sync::Arc,
};

use model_traces::{Trace, traces};
use moqt::namespace::{NamespaceInterest, UnsubscribeNamespaceHandler};
use tokio::{
    runtime::{Builder, RngSeed, Runtime},
    sync::mpsc,
    task::{self, JoinHandle},
};

use self::model::{MoqtState, MoqtSub, PubPhase, PubTask, State, Step, SubPhase, SubTask};
use crate::modules::{
    auth::verified_token::VerifiedToken,
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            publish_namespace::PublishNamespace, publish_namespace_done::PublishNamespaceDone,
            subscribe_namespace::SubscribeNameSpace, unsubscribe_namespace::UnsubscribeNamespace,
        },
        session_workers::session_cleanup::cleanup_session,
    },
    domain::{session_id::SessionId, session_peer::SessionPeer, track_key::TrackNamespace},
    namespace_registry::{
        announcement::{Announcement, AnnouncementKind},
        routes::NamespaceRoute,
    },
    session::{
        Session,
        moqt_session_event::MoqtSessionEvent,
        session_repository::{NewSession, SessionAdded},
    },
    test_support::{
        in_memory_route_registry::InMemoryRouteRegistry, mock_session::session_repository,
        namespace_steps::NamespaceStep, ns, ns_path, scripted_session::ScriptedPeer, steps::settle,
        within,
    },
};

mod model;

/// The prefixes and namespaces of `relay_namespace_announcements`.
const PREFIXES: [&str; 2] = ["a", "a/b"];
const NAMESPACES: [&str; 2] = ["a/b", "a/c"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PubRequest {
    PublishNamespace,
    PublishNamespaceDone,
    Cleanup,
}

struct PubRequestTask {
    request: PubRequest,
    task: JoinHandle<()>,
    ns: String,
    slot: i64,
    /// Whether the PUBLISH_NAMESPACE's own reconcile registered the route,
    /// once the test released it.
    registered: Option<bool>,
    /// The namespace a cleanup withdrew last.
    left: Option<String>,
}

struct Publisher {
    session_id: SessionId,
    session: Arc<dyn Session>,
    scripted: ScriptedPeer,
    /// The Request ID of each PUBLISH_NAMESPACE, by (namespace, slot).
    request_ids: BTreeMap<(String, i64), u64>,
    task: Option<PubRequestTask>,
    disconnected: bool,
}

enum ClientSubscription {
    None,
    Pending {
        prefix: String,
        request: JoinHandle<Result<(), moqt::RequestFailure>>,
    },
    Active {
        prefix: String,
    },
}

enum SubRequest {
    SubscribeNamespace {
        prefix: String,
        task: JoinHandle<()>,
    },
    /// The UNSUBSCRIBE_NAMESPACE moqt reported, which the session handles
    /// next.
    Unsubscribing(UnsubscribeNamespaceHandler),
}

/// What the subscriber's application was told: the namespaces of its
/// `PublishNamespace` events less those of its `PublishNamespaceDone` events.
#[derive(Default)]
struct Told {
    namespaces: BTreeSet<TrackNamespace>,
    unexpected: Vec<String>,
}

struct Subscriber {
    session_id: SessionId,
    session: Arc<dyn Session>,
    client: Arc<moqt::Session>,
    told: Arc<std::sync::Mutex<Told>>,
    _listener: JoinHandle<()>,
    subscription: ClientSubscription,
    request: Option<SubRequest>,
}

async fn listen(client: Arc<moqt::Session>, told: Arc<std::sync::Mutex<Told>>) {
    while let Ok(event) = client.receive_event().await {
        match event {
            moqt::SessionEvent::PublishNamespace(handler) => {
                told.lock()
                    .unwrap()
                    .namespaces
                    .insert(handler.track_namespace.clone());
                let _ = handler.ok().await;
            }
            moqt::SessionEvent::PublishNamespaceDone(done) => {
                told.lock()
                    .unwrap()
                    .namespaces
                    .remove(&done.track_namespace);
            }
            event => told.lock().unwrap().unexpected.push(format!("{event:?}")),
        }
    }
}

async fn sent_event(session: &Arc<dyn Session>) -> MoqtSessionEvent {
    within(session.receive_moqt_session_event()).await.unwrap()
}

/// The role of a stopped task, which decides whether the model takes its
/// stop as a step.
enum Role {
    PublishNamespace { reconciled: bool },
    Withdrawal,
    SubscribeNamespace,
    Other,
}

struct Driver {
    ctx: RelayContext,
    route_registry: Arc<InMemoryRouteRegistry>,
    _session_added_receiver: mpsc::UnboundedReceiver<SessionAdded>,
    next_session_id: SessionId,
    publishers: BTreeMap<String, Publisher>,
    subscribers: BTreeMap<String, Subscriber>,
    /// Tasks past the model's last step of them: each has ended, or waits for
    /// the turn of the namespace's route (`withdraw_namespace_publication`
    /// while a PUBLISH_NAMESPACE announces it).
    trailing: Vec<(JoinHandle<()>, String)>,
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
            publishers: BTreeMap::new(),
            subscribers: BTreeMap::new(),
            trailing: Vec::new(),
        };
        // Subscribers first, so session-id order is the model's `ORDER`.
        for name in initial.moqt.keys() {
            driver.connect_subscriber(name).await;
        }
        for name in initial.pub_tasks.keys() {
            let publisher = driver.connect_publisher().await;
            driver.publishers.insert(name.clone(), publisher);
        }
        driver
    }

    async fn add_session(&mut self, new_session: NewSession) -> Arc<dyn Session> {
        let session_id = new_session.session_id;
        let mut repository = self.ctx.forwarder.repository.lock().await;
        repository.add(new_session);
        repository.session(session_id).unwrap()
    }

    fn take_session_id(&mut self) -> SessionId {
        let session_id = self.next_session_id;
        self.next_session_id += 1;
        session_id
    }

    async fn connect_subscriber(&mut self, name: &str) {
        let session_id = self.take_session_id();
        let (client, server) = moqt::test_support::in_memory_draft18_sessions().await;
        let session = self
            .add_session(NewSession {
                session_id,
                session: Box::new(server),
                session_span: tracing::Span::none(),
                peer: SessionPeer::Client,
                verified_token: VerifiedToken::full_access(),
            })
            .await;
        let client = Arc::new(client);
        let told = Arc::default();
        let listener = tokio::spawn(listen(client.clone(), Arc::clone(&told)));
        let subscriber = Subscriber {
            session_id,
            session,
            client,
            told,
            _listener: listener,
            subscription: ClientSubscription::None,
            request: None,
        };
        self.subscribers.insert(name.to_owned(), subscriber);
    }

    async fn connect_publisher(&mut self) -> Publisher {
        let session_id = self.take_session_id();
        let (new_session, scripted) = ScriptedPeer::new_session(session_id);
        let session = self.add_session(new_session).await;
        Publisher {
            session_id,
            session,
            scripted,
            request_ids: BTreeMap::new(),
            task: None,
            disconnected: false,
        }
    }

    async fn step(&mut self, step: &Step) {
        match step.action.as_str() {
            "announce" => {
                self.announce(&step.publisher(), &step.namespace(), step.slot())
                    .await
            }
            "publishRouted" => self.reconcile_publication(&step.publisher(), true).await,
            "publishRouteFailed" => self.reconcile_publication(&step.publisher(), false).await,
            "publishNamespaceDone" => {
                self.publish_namespace_done(&step.publisher(), &step.namespace(), step.slot())
                    .await;
            }
            "withdrawalRead" | "leaveNext" | "pubTell" => self.release_publisher(&step.publisher()),
            "disconnect" => self.disconnect(&step.publisher()),
            "subscribeNamespace" => {
                self.subscribe_namespace(&step.subscriber(), &step.prefix())
                    .await;
            }
            "subscribeRouted" => self.reconcile_subscription(&step.subscriber(), true).await,
            "subscribeRouteFailed" => {
                self.reconcile_subscription(&step.subscriber(), false).await;
            }
            "subscribeRefused" | "offerRecord" => self.release_subscriber(&step.subscriber()),
            "unsubscribeNamespace" => self.unsubscribe_namespace(&step.subscriber()).await,
            "unsubscribeReleased" => self.handle_unsubscribe(&step.subscriber()),
            other => panic!("unknown action {other}"),
        }
        self.pass().await;
        self.end_finished().await;
    }

    /// Runs every task to its next stop the model takes as a step.
    async fn pass(&self) {
        loop {
            settle().await;
            let passing: Vec<task::Id> = self
                .ctx
                .namespaces
                .steps
                .held()
                .into_iter()
                .filter(|(task, step)| self.passes(*task, step))
                .map(|(task, _)| task)
                .collect();
            if passing.is_empty() {
                return;
            }
            for task in passing {
                self.ctx.namespaces.steps.release(task);
            }
        }
    }

    /// The stops the model leaves out: a rollback, the withdrawal a refused
    /// PUBLISH_NAMESPACE makes, and the reconciles after a withdrawal.
    fn passes(&self, task: task::Id, step: &NamespaceStep) -> bool {
        match (step, self.role(task)) {
            (NamespaceStep::RollBack, _) => true,
            (NamespaceStep::Deliver(_), _) => false,
            (NamespaceStep::Reconcile(_), Role::PublishNamespace { reconciled }) => reconciled,
            (NamespaceStep::Reconcile(_), Role::SubscribeNamespace) => false,
            (NamespaceStep::Reconcile(_), Role::Withdrawal | Role::Other) => true,
            (NamespaceStep::Withdraw(_), Role::PublishNamespace { .. }) => true,
            (NamespaceStep::Withdraw(_), _) => false,
        }
    }

    fn role(&self, task: task::Id) -> Role {
        for publisher in self.publishers.values() {
            let Some(request) = publisher
                .task
                .as_ref()
                .filter(|request| request.task.id() == task)
            else {
                continue;
            };
            return match request.request {
                PubRequest::PublishNamespace => Role::PublishNamespace {
                    reconciled: request.registered.is_some(),
                },
                PubRequest::PublishNamespaceDone | PubRequest::Cleanup => Role::Withdrawal,
            };
        }
        let subscribes = self.subscribers.values().any(|subscriber| {
            matches!(&subscriber.request, Some(SubRequest::SubscribeNamespace { task: subscribing, .. }) if subscribing.id() == task)
        });
        if subscribes {
            Role::SubscribeNamespace
        } else {
            Role::Other
        }
    }

    async fn reconcile(&self, task: task::Id, registered: bool) {
        if !registered {
            self.route_registry.fail_next_namespace_registration();
        }
        self.ctx.namespaces.steps.release(task);
        settle().await;
        self.route_registry.forget_registration_failure();
    }

    /// The model is done with the publisher's last request: a task still
    /// running waits for a route's turn.
    fn retire_publisher_task(&mut self, name: &str) {
        let Some(request) = self.publishers.get_mut(name).unwrap().task.take() else {
            return;
        };
        let ns = request.left.unwrap_or(request.ns);
        self.trailing.push((request.task, ns));
    }

    async fn announce(&mut self, name: &str, namespace: &str, slot: i64) {
        self.retire_publisher_task(name);
        if self.publishers[name].disconnected {
            let publisher = self.connect_publisher().await;
            self.publishers.insert(name.to_owned(), publisher);
        }
        let publisher = self.publishers.get_mut(name).unwrap();
        publisher.scripted.publish_namespace(namespace);
        let MoqtSessionEvent::PublishNamespace(handler) = sent_event(&publisher.session).await
        else {
            unreachable!("the peer sent PUBLISH_NAMESPACE");
        };
        publisher
            .request_ids
            .insert((namespace.to_owned(), slot), handler.request_id());
        let (ctx, session_id) = (self.ctx.clone(), publisher.session_id);
        let task = tokio::spawn(async move {
            PublishNamespace
                .handle(&ctx, session_id, handler.as_ref())
                .await;
        });
        publisher.task = Some(PubRequestTask {
            request: PubRequest::PublishNamespace,
            task,
            ns: namespace.to_owned(),
            slot,
            registered: None,
            left: None,
        });
    }

    async fn reconcile_publication(&mut self, name: &str, registered: bool) {
        let request = self
            .publishers
            .get_mut(name)
            .unwrap()
            .task
            .as_mut()
            .unwrap();
        request.registered = Some(registered);
        let task = request.task.id();
        self.reconcile(task, registered).await;
    }

    async fn publish_namespace_done(&mut self, name: &str, namespace: &str, slot: i64) {
        self.retire_publisher_task(name);
        let publisher = self.publishers.get_mut(name).unwrap();
        let request_id = (slot != -1).then(|| publisher.request_ids[&(namespace.to_owned(), slot)]);
        publisher
            .request_ids
            .retain(|(published, k), _| published != namespace || (slot != -1 && *k != slot));
        publisher
            .scripted
            .publish_namespace_done(namespace, request_id);
        let MoqtSessionEvent::PublishNamespaceDone(handler) = sent_event(&publisher.session).await
        else {
            unreachable!("the peer sent PUBLISH_NAMESPACE_DONE");
        };
        let (ctx, session_id) = (self.ctx.clone(), publisher.session_id);
        let task = tokio::spawn(async move {
            PublishNamespaceDone
                .handle(&ctx, session_id, &handler)
                .await;
        });
        publisher.task = Some(PubRequestTask {
            request: PubRequest::PublishNamespaceDone,
            task,
            ns: namespace.to_owned(),
            slot,
            registered: None,
            left: None,
        });
    }

    fn disconnect(&mut self, name: &str) {
        self.retire_publisher_task(name);
        let publisher = self.publishers.get_mut(name).unwrap();
        let (ctx, session_id) = (self.ctx.clone(), publisher.session_id);
        let task = tokio::spawn(async move {
            cleanup_session(session_id, &ctx).await;
        });
        publisher.disconnected = true;
        publisher.task = Some(PubRequestTask {
            request: PubRequest::Cleanup,
            task,
            ns: String::new(),
            slot: -1,
            registered: None,
            left: None,
        });
    }

    fn release_publisher(&mut self, name: &str) {
        let request = self
            .publishers
            .get_mut(name)
            .unwrap()
            .task
            .as_mut()
            .unwrap();
        let task = request.task.id();
        if let Some(NamespaceStep::Withdraw(left)) = self.ctx.namespaces.steps.step_of(task) {
            request.left = Some(ns_path(&left));
        }
        self.ctx.namespaces.steps.release(task);
    }

    async fn subscribe_namespace(&mut self, name: &str, prefix: &str) {
        let subscriber = self.subscribers.get_mut(name).unwrap();
        let client = subscriber.client.subscriber();
        let track_namespace_prefix = ns(prefix);
        let request = tokio::spawn(async move {
            client
                .subscribe_namespace(track_namespace_prefix, NamespaceInterest::Namespaces)
                .await
        });
        subscriber.subscription = ClientSubscription::Pending {
            prefix: prefix.to_owned(),
            request,
        };
        let MoqtSessionEvent::SubscribeNamespace(handler) = sent_event(&subscriber.session).await
        else {
            unreachable!("the client sent SUBSCRIBE_NAMESPACE");
        };
        let (ctx, session_id) = (self.ctx.clone(), subscriber.session_id);
        let task = tokio::spawn(async move {
            SubscribeNameSpace
                .handle(&ctx, session_id, handler.as_ref())
                .await;
        });
        subscriber.request = Some(SubRequest::SubscribeNamespace {
            prefix: prefix.to_owned(),
            task,
        });
    }

    fn subscribe_task(&self, name: &str) -> task::Id {
        let Some(SubRequest::SubscribeNamespace { task, .. }) = &self.subscribers[name].request
        else {
            unreachable!("the subscriber's phase was compared");
        };
        task.id()
    }

    async fn reconcile_subscription(&mut self, name: &str, registered: bool) {
        self.reconcile(self.subscribe_task(name), registered).await;
    }

    fn release_subscriber(&mut self, name: &str) {
        self.ctx.namespaces.steps.release(self.subscribe_task(name));
    }

    async fn unsubscribe_namespace(&mut self, name: &str) {
        let subscriber = self.subscribers.get_mut(name).unwrap();
        let ClientSubscription::Active { prefix } =
            std::mem::replace(&mut subscriber.subscription, ClientSubscription::None)
        else {
            unreachable!("moqt's state was compared");
        };
        let client = subscriber.client.subscriber();
        let unsubscribing = tokio::spawn(async move {
            client.unsubscribe_namespace(ns(&prefix)).await.unwrap();
        });
        let MoqtSessionEvent::UnsubscribeNamespace(handler) = sent_event(&subscriber.session).await
        else {
            unreachable!("the client sent UNSUBSCRIBE_NAMESPACE");
        };
        subscriber.request = Some(SubRequest::Unsubscribing(handler));
        self.trailing.push((unsubscribing, String::new()));
    }

    fn handle_unsubscribe(&mut self, name: &str) {
        let subscriber = self.subscribers.get_mut(name).unwrap();
        let Some(SubRequest::Unsubscribing(handler)) = subscriber.request.take() else {
            unreachable!("the subscriber's phase was compared");
        };
        let (ctx, session_id) = (self.ctx.clone(), subscriber.session_id);
        let task = tokio::spawn(async move {
            UnsubscribeNamespace
                .handle(
                    &ctx,
                    session_id,
                    &handler.track_namespace_prefix,
                    handler.interest,
                )
                .await;
        });
        self.trailing.push((task, String::new()));
    }

    async fn end_finished(&mut self) {
        for publisher in self.publishers.values_mut() {
            if publisher
                .task
                .as_ref()
                .is_some_and(|request| request.task.is_finished())
            {
                publisher.task.take().unwrap().task.await.unwrap();
            }
        }
        for subscriber in self.subscribers.values_mut() {
            if matches!(&subscriber.request, Some(SubRequest::SubscribeNamespace { task, .. }) if task.is_finished())
            {
                let Some(SubRequest::SubscribeNamespace { task, .. }) = subscriber.request.take()
                else {
                    unreachable!("matched above");
                };
                task.await.unwrap();
            }
            if matches!(&subscriber.subscription, ClientSubscription::Pending { request, .. } if request.is_finished())
            {
                let ClientSubscription::Pending { prefix, request } =
                    std::mem::replace(&mut subscriber.subscription, ClientSubscription::None)
                else {
                    unreachable!("matched above");
                };
                if request.await.unwrap().is_ok() {
                    subscriber.subscription = ClientSubscription::Active { prefix };
                }
            }
        }
        let mut running = Vec::new();
        for (task, ns) in self.trailing.drain(..) {
            if task.is_finished() {
                task.await.unwrap();
            } else {
                running.push((task, ns));
            }
        }
        self.trailing = running;
    }

    fn subscriber_name(&self, session_id: SessionId) -> &str {
        self.subscribers
            .iter()
            .find(|(_, subscriber)| subscriber.session_id == session_id)
            .map(|(name, _)| name.as_str())
            .unwrap_or_else(|| panic!("session {session_id} is no subscriber"))
    }

    /// The subscriber of `names` the code visits first (session-id order).
    fn first_subscriber<'a>(&self, names: &'a BTreeSet<String>) -> Option<&'a str> {
        names
            .iter()
            .min_by_key(|name| self.subscribers[*name].session_id)
            .map(String::as_str)
    }

    /// Whether a PUBLISH_NAMESPACE of `namespace` holds its route's turn: it
    /// announces the namespace.
    fn turn_held(&self, held: &HashMap<task::Id, NamespaceStep>, namespace: &str) -> bool {
        self.publishers.values().any(|publisher| {
            publisher.task.as_ref().is_some_and(|request| {
                request.request == PubRequest::PublishNamespace
                    && request.registered == Some(true)
                    && request.ns == namespace
                    && matches!(
                        held.get(&request.task.id()),
                        Some(NamespaceStep::Deliver(_))
                    )
            })
        })
    }

    fn observe(&self, model: &State) -> State {
        let all_held: HashMap<task::Id, NamespaceStep> =
            self.ctx.namespaces.steps.held().into_iter().collect();
        let mut held = all_held.clone();
        let state = self.ctx.namespaces.state();
        let pubs = state
            .publications()
            .into_iter()
            .map(|(track_namespace, session_id, request_id)| {
                let (name, publisher) = self
                    .publishers
                    .iter()
                    .find(|(_, publisher)| publisher.session_id == session_id)
                    .unwrap_or_else(|| panic!("session {session_id} publishes, no publisher"));
                let slot = publisher
                    .request_ids
                    .iter()
                    .find_map(|((_, slot), id)| (*id == request_id).then_some(*slot))
                    .unwrap_or_else(|| panic!("{name} published no request {request_id}"));
                (name.clone(), ns_path(&track_namespace), slot)
            })
            .collect();
        let subs = self
            .subscribers
            .iter()
            .flat_map(|(name, subscriber)| {
                PREFIXES
                    .iter()
                    .filter(|prefix| {
                        state
                            .subscription(
                                subscriber.session_id,
                                &ns(prefix),
                                NamespaceInterest::Namespaces,
                            )
                            .is_some()
                    })
                    .map(|prefix| (name.clone(), (*prefix).to_owned()))
            })
            .collect::<BTreeSet<_>>();
        let rec = self
            .subscribers
            .iter()
            .map(|(name, subscriber)| {
                let announced = state.announced(subscriber.session_id);
                (name.clone(), announced.iter().map(ns_path).collect())
            })
            .collect();
        let routes = self.route_registry.routes();
        let pub_routes = NAMESPACES
            .iter()
            .filter(|namespace| {
                let held = state.holds_route(&NamespaceRoute::Publisher(ns(namespace)));
                assert_eq!(
                    routes.namespace_publishers.contains(&ns(namespace)),
                    held,
                    "the route registry holds the routes the relay owns"
                );
                held
            })
            .map(|namespace| (*namespace).to_owned())
            .collect();
        let sub_routes = PREFIXES
            .iter()
            .filter(|prefix| {
                let held = state.holds_route(&NamespaceRoute::Subscriber(ns(prefix)));
                assert_eq!(
                    routes.namespace_subscribers.contains(&ns(prefix)),
                    held,
                    "the route registry holds the routes the relay owns"
                );
                held
            })
            .map(|prefix| (*prefix).to_owned())
            .collect();
        drop(state);
        let moqt = self
            .subscribers
            .iter()
            .map(|(name, subscriber)| {
                (
                    name.clone(),
                    self.observe_moqt(subscriber, &model.moqt[name]),
                )
            })
            .collect();
        // `listen` counts a stray PUBLISH_NAMESPACE request as told, and
        // `noStrayAnnouncement` keeps the model's stray sets empty.
        let stray = self
            .subscribers
            .keys()
            .map(|name| (name.clone(), BTreeSet::new()))
            .collect();
        let pub_tasks = self
            .publishers
            .iter()
            .map(|(name, publisher)| {
                let task =
                    self.observe_publisher(publisher, &model.pub_tasks[name], &all_held, &mut held);
                (name.clone(), task)
            })
            .collect();
        let sub_tasks = self
            .subscribers
            .iter()
            .map(|(name, subscriber)| {
                let task = self.observe_subscriber(
                    name,
                    subscriber,
                    &model.sub_tasks[name],
                    &model.subs,
                    &mut held,
                );
                (name.clone(), task)
            })
            .collect();
        for (task, ns) in &self.trailing {
            assert!(
                !held.contains_key(&task.id()) && self.turn_held(&all_held, ns),
                "a task the model is done with goes on: {:?}",
                held.get(&task.id())
            );
        }
        assert!(
            held.is_empty(),
            "the relay runs tasks the model does not: {held:?}"
        );
        State {
            pubs,
            subs,
            rec,
            pub_routes,
            sub_routes,
            moqt,
            stray,
            pub_tasks,
            sub_tasks,
        }
    }

    /// moqt's `held` stays inside its session; the client sees it as `told`
    /// once REQUEST_OK is sent.
    fn observe_moqt(&self, subscriber: &Subscriber, model: &MoqtSub) -> MoqtSub {
        let told = subscriber.told.lock().unwrap();
        assert!(
            told.unexpected.is_empty(),
            "the client got {:?}",
            told.unexpected
        );
        let (state, prefix) = match &subscriber.subscription {
            ClientSubscription::None => (MoqtState::None, String::new()),
            ClientSubscription::Pending { prefix, .. } => (MoqtState::Held, prefix.clone()),
            ClientSubscription::Active { prefix } => (MoqtState::Active, prefix.clone()),
        };
        MoqtSub {
            state,
            prefix,
            held: model.held.clone(),
            told: told.namespaces.iter().map(ns_path).collect(),
        }
    }

    /// A loop's locals (`todo`, `withdrawn`, `leaving`, `reconciles`) are the
    /// model's; each stop shows the code visits `todo` and `leaving` in the
    /// model's order.
    fn observe_publisher(
        &self,
        publisher: &Publisher,
        model: &PubTask,
        all_held: &HashMap<task::Id, NamespaceStep>,
        held: &mut HashMap<task::Id, NamespaceStep>,
    ) -> PubTask {
        let idle = PubTask {
            phase: PubPhase::Idle,
            ns: String::new(),
            slot: -1,
            todo: BTreeSet::new(),
            withdrawn: BTreeSet::new(),
            leaving: BTreeSet::new(),
            reconciles: false,
        };
        let Some(request) = publisher
            .task
            .as_ref()
            .filter(|request| !request.task.is_finished())
        else {
            return idle;
        };
        let task = |phase: PubPhase, ns: String| PubTask {
            phase,
            ns,
            slot: request.slot,
            todo: model.todo.clone(),
            withdrawn: model.withdrawn.clone(),
            leaving: model.leaving.clone(),
            reconciles: model.reconciles,
        };
        let left = request.left.clone().unwrap_or_default();
        let Some(step) = held.remove(&request.task.id()) else {
            let waits_for = if request.request == PubRequest::Cleanup {
                &left
            } else {
                &request.ns
            };
            assert!(
                self.turn_held(all_held, waits_for),
                "{:?} stopped outside its stops",
                request.request
            );
            if request.request == PubRequest::Cleanup && !model.leaving.is_empty() {
                return task(PubPhase::Leaving, left);
            }
            return idle;
        };
        match (request.request, step) {
            (
                PubRequest::PublishNamespace,
                NamespaceStep::Reconcile(NamespaceRoute::Publisher(n)),
            ) if request.registered.is_none() => task(PubPhase::Routing, ns_path(&n)),
            (PubRequest::PublishNamespace, NamespaceStep::Deliver(announcement)) => {
                let phase = match request.registered {
                    Some(true) => PubPhase::Notifying,
                    _ => PubPhase::FailNotifying,
                };
                self.check_delivery(publisher, phase, &announcement, model);
                task(phase, ns_path(&announcement.track_namespace))
            }
            (PubRequest::PublishNamespaceDone, NamespaceStep::Withdraw(n)) => {
                task(PubPhase::Unregistered, ns_path(&n))
            }
            (PubRequest::PublishNamespaceDone, NamespaceStep::Deliver(announcement)) => {
                let phase = match announcement.kind {
                    AnnouncementKind::StillPublishedBy { .. } => PubPhase::Reannouncing,
                    _ => PubPhase::Withdrawing,
                };
                self.check_delivery(publisher, phase, &announcement, model);
                task(phase, ns_path(&announcement.track_namespace))
            }
            (PubRequest::Cleanup, NamespaceStep::Withdraw(n)) => {
                let next = model.leaving.iter().min_by_key(|namespace| ns(namespace));
                assert_eq!(
                    Some(&ns_path(&n)),
                    next,
                    "the cleanup withdraws the namespaces in order"
                );
                task(PubPhase::Leaving, left)
            }
            (PubRequest::Cleanup, NamespaceStep::Deliver(announcement)) => {
                self.check_delivery(publisher, PubPhase::LeaveNotifying, &announcement, model);
                task(
                    PubPhase::LeaveNotifying,
                    ns_path(&announcement.track_namespace),
                )
            }
            (request, step) => panic!("{request:?} stopped at {step:?}"),
        }
    }

    fn check_delivery(
        &self,
        publisher: &Publisher,
        phase: PubPhase,
        announcement: &Announcement,
        model: &PubTask,
    ) {
        let expected = match phase {
            PubPhase::Notifying => AnnouncementKind::Published {
                subscriber_peer: SessionPeer::Client,
            },
            PubPhase::Reannouncing => AnnouncementKind::StillPublishedBy {
                publisher: publisher.session_id,
            },
            _ => AnnouncementKind::PublisherWithdrew {
                subscriber_peer: SessionPeer::Client,
                publisher: publisher.session_id,
                publisher_is_client: true,
            },
        };
        assert_eq!(announcement.kind, expected, "the kind of the delivery");
        assert_eq!(
            Some(self.subscriber_name(announcement.session_id)),
            self.first_subscriber(&model.todo),
            "the loop tells the subscribers in order"
        );
    }

    fn observe_subscriber(
        &self,
        name: &str,
        subscriber: &Subscriber,
        model: &SubTask,
        subs: &BTreeSet<(String, String)>,
        held: &mut HashMap<task::Id, NamespaceStep>,
    ) -> SubTask {
        let idle = SubTask {
            phase: SubPhase::Idle,
            prefix: String::new(),
            target: String::new(),
            todo: BTreeSet::new(),
        };
        let (prefix, task) = match &subscriber.request {
            None => return idle,
            Some(SubRequest::Unsubscribing(handler)) => {
                return SubTask {
                    phase: SubPhase::UnReleasing,
                    prefix: ns_path(&handler.track_namespace_prefix),
                    ..idle
                };
            }
            Some(SubRequest::SubscribeNamespace { prefix, task }) => (prefix, task),
        };
        match held.remove(&task.id()) {
            Some(NamespaceStep::Reconcile(NamespaceRoute::Subscriber(f))) => {
                let f = ns_path(&f);
                let phase = if subs.contains(&(name.to_owned(), f.clone())) {
                    SubPhase::Routing
                } else {
                    SubPhase::Failing
                };
                SubTask {
                    phase,
                    prefix: f,
                    ..idle
                }
            }
            Some(NamespaceStep::Deliver(announcement)) => {
                assert_eq!(announcement.session_id, subscriber.session_id);
                assert_eq!(
                    announcement.kind,
                    AnnouncementKind::Published {
                        subscriber_peer: SessionPeer::Client
                    }
                );
                let next = model.todo.iter().min_by_key(|namespace| ns(namespace));
                assert_eq!(
                    Some(&ns_path(&announcement.track_namespace)),
                    next,
                    "the offer announces the namespaces in order"
                );
                SubTask {
                    phase: SubPhase::Offering,
                    prefix: prefix.clone(),
                    target: String::new(),
                    todo: model.todo.clone(),
                }
            }
            other => panic!("the SUBSCRIBE_NAMESPACE of {name} stopped at {other:?}"),
        }
    }

    fn check(&self, model: &State) {
        let relay = self.observe(model);
        assert_eq!(relay.pubs, model.pubs, "publications");
        assert_eq!(relay.subs, model.subs, "subscriptions");
        assert_eq!(relay.rec, model.rec, "the namespaces recorded as announced");
        assert_eq!(relay.moqt, model.moqt, "moqt's subscriptions");
        assert_eq!(relay.pub_tasks, model.pub_tasks, "the publishers' requests");
        assert_eq!(
            relay.sub_tasks, model.sub_tasks,
            "the subscribers' requests"
        );
        assert_eq!(relay, *model);
    }
}

fn runtime() -> Runtime {
    Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .rng_seed(RngSeed::from_bytes(b"namespace announcements model"))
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
