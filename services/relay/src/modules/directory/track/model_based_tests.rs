use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    mem,
};

use moqt::publish::PublishDoneCode;
use quint_replay::{Trace, replay_every_trace};
use tokio::{
    sync::mpsc,
    task::{self, JoinHandle},
};

use self::model::{
    Creation, CreatorPhase, Entry, Initiator, ProducerEnd, State, Step, SubscribePhase, TaskPhase,
    Upstream,
};
use super::*;
use crate::modules::{
    control_plane::{
        lost_track_lookup_job::LostTrackLookupJob,
        relay_context::RelayContext,
        sequences::{
            publish::Publish,
            publish_namespace::PublishNamespace,
            publish_namespace_done::PublishNamespaceDone,
            subscribe::{PendingSubscribe, Subscribe, SubscribeStep, SubscribeWait, WaitEnd},
            unsubscribe::Unsubscribe,
            upstream_publish_done::UpstreamPublishDone,
        },
        session_workers::session_cleanup::cleanup_session,
        upstream_publisher_resolver::UpstreamPublisher,
    },
    data_plane::ingress::ingest_task::UpstreamEnd,
    directory::{
        TrackEntry,
        publisher_search::{AttemptId, CreationState},
    },
    domain::{publisher_match::PublisherMatch, session_peer::SessionPeer},
    session::{
        Session, handler::publish::PublishHandler, moqt_session_event::MoqtSessionEvent,
        session_repository::SessionAdded,
    },
    test_support::{
        directory_fixtures::track_key,
        in_memory_route_registry::InMemoryRouteRegistry,
        mock_session::session_repository,
        ns,
        scripted_session::{ScriptedPeer, Sent, SubscribeAnswer},
        steps::settle,
        track_steps::TrackStep,
        within,
    },
};

mod model;

const NAMESPACE: &str = "ns";

struct Peer {
    session_id: SessionId,
    session: Arc<dyn Session>,
    scripted: ScriptedPeer,
    mailbox_receiver: mpsc::UnboundedReceiver<SessionEvent>,
}

impl Peer {
    async fn sent_event(&self) -> MoqtSessionEvent {
        within(self.session.receive_moqt_session_event())
            .await
            .unwrap()
    }
}

/// A publisher session, whose requests run beside each other as the model's do.
struct Publisher {
    peer: Peer,
    publish: Option<Box<dyn PublishHandler>>,
    announcement: Option<JoinHandle<()>>,
    cleanup: Option<JoinHandle<()>>,
    /// The Request IDs of the subscriptions it accepted or the relay accepted
    /// from it, until its PUBLISH_DONE.
    accepted: BTreeSet<u64>,
    /// The `UpstreamSubscriptionDrained` events its worker has yet to handle,
    /// by Request ID.
    drained: BTreeMap<u64, PublishDoneReason>,
}

struct Subscriber {
    peer: Peer,
    request_id: Option<u64>,
    work: SubscribeWork,
}

/// What the session worker holds of the subscriber's SUBSCRIBE.
enum SubscribeWork {
    Answered,
    Running(JoinHandle<SubscribeStep>),
    Waiting(PendingSubscribe, Box<SubscribeWait>),
    WaitEnded(PendingSubscribe),
}

struct UpstreamTask {
    task: task::Id,
    entry: TrackEntry,
    attempt: AttemptId,
    /// Set once the publisher accepted the SUBSCRIBE. The SUBSCRIBE_OK stays
    /// in flight until `taskAdmit`.
    request_id: Option<u64>,
    /// The publisher's PUBLISH was handled while the task stood at
    /// `TrackStep::TaskAnswer`, where the model's SUBSCRIBE is in flight.
    publish_crossed: bool,
}

struct Driver {
    ctx: RelayContext,
    /// Starts the publisher lookups `PublisherSearch::decide` asks for.
    _lost_track_lookup_job: LostTrackLookupJob,
    route_registry: Arc<InMemoryRouteRegistry>,
    session_added_receiver: mpsc::UnboundedReceiver<SessionAdded>,
    next_session_id: u64,
    publishers: BTreeMap<String, Publisher>,
    subscribers: BTreeMap<String, Subscriber>,
    creators: BTreeMap<u64, task::Id>,
    tasks: BTreeMap<Upstream, UpstreamTask>,
    /// The model's number of every upstream subscription.
    model_requests: HashMap<(SessionId, u64), u64>,
}

fn session_peer(name: &str) -> SessionPeer {
    if name.starts_with('r') {
        SessionPeer::Relay
    } else {
        SessionPeer::Client
    }
}

/// No URL has such a host, so a dial of a relay whose session closed fails
/// at once instead of looking the host up.
fn relay_id(name: &str) -> String {
    format!("<{name}>")
}

fn creation_state(creation: CreationState) -> Creation {
    match creation {
        CreationState::Creating => Creation::Creating,
        CreationState::Created => Creation::Created,
        CreationState::Failed(_) => Creation::Failed,
    }
}

impl Driver {
    async fn new(initial: &State) -> Self {
        let (repository, session_added_receiver) = session_repository();
        let route_registry = Arc::new(InMemoryRouteRegistry::default());
        let ctx = RelayContext::for_test_on(
            Arc::new(tokio::sync::Mutex::new(repository)),
            route_registry.clone(),
        );
        ctx.directory.steps.hold();
        let mut driver = Self {
            _lost_track_lookup_job: LostTrackLookupJob::run(ctx.clone()),
            ctx,
            route_registry,
            session_added_receiver,
            next_session_id: 1,
            publishers: BTreeMap::new(),
            subscribers: BTreeMap::new(),
            creators: BTreeMap::new(),
            tasks: BTreeMap::new(),
            model_requests: HashMap::new(),
        };
        for name in &initial.connected {
            let peer = driver.connect(name).await;
            if session_peer(name) == SessionPeer::Relay {
                driver
                    .ctx
                    .inter_relay_connection_manager
                    .record_dialed(&relay_id(name), peer.session_id);
            }
            let publisher = Publisher {
                peer,
                publish: None,
                announcement: None,
                cleanup: None,
                accepted: BTreeSet::new(),
                drained: BTreeMap::new(),
            };
            driver.publishers.insert(name.clone(), publisher);
        }
        for name in initial.subscribes.keys() {
            driver.connect_subscriber(name).await;
        }
        driver
    }

    async fn connect(&mut self, name: &str) -> Peer {
        let session_id = SessionId::new(self.next_session_id);
        self.next_session_id += 1;
        let (mut new_session, scripted) = ScriptedPeer::new_session(session_id);
        new_session.peer = session_peer(name);
        let mut repository = self.ctx.forwarder.repository.lock().await;
        repository.add(new_session);
        Peer {
            session_id,
            session: repository.session(session_id).unwrap(),
            scripted,
            mailbox_receiver: self
                .session_added_receiver
                .try_recv()
                .unwrap()
                .mailbox_receiver,
        }
    }

    async fn connect_subscriber(&mut self, name: &str) {
        let subscriber = Subscriber {
            peer: self.connect(name).await,
            request_id: None,
            work: SubscribeWork::Answered,
        };
        self.subscribers.insert(name.to_owned(), subscriber);
    }

    async fn step(&mut self, before: &Step, step: &Step) {
        match step.action.as_str() {
            "subscribe" => self.subscribe(&step.subscriber()).await,
            "resolve" | "dispatch" => self.release(self.creators[&step.creator()]).await,
            "wait" => self.wait(&step.subscriber()).await,
            "cancel" => self.cancel(&step.subscriber()).await,
            "resume" => {
                let name = step.subscriber();
                let SubscribeWork::WaitEnded(pending) = self.take_work(&name) else {
                    unreachable!("the subscriber's phase was compared");
                };
                self.resume(&name, pending, WaitEnd::Creation).await;
            }
            "register" | "accept" => self.release(self.worker(&step.subscriber())).await,
            "refuse" => self.refuse(&step.subscriber()).await,
            "unsubscribe" => self.unsubscribe(&step.subscriber()).await,
            "taskBegin" | "taskIngest" | "taskCheckGone" => {
                self.release(self.tasks[&step.task()].task).await;
            }
            "taskAnswer" => self.answer(&step.task(), step.accepted()).await,
            // What the task does `PATIENCE` after its SUBSCRIBE began; the
            // test's clock never gets there by itself.
            "taskOverdue" => {
                let task = &self.tasks[&step.task()];
                self.ctx
                    .directory
                    .attempt_overdue(&task.entry, task.attempt);
                settle().await;
            }
            "taskAdmit" => {
                let task = step.task();
                let request_id = self.tasks[&task].request_id.unwrap();
                self.publishers[&task.0]
                    .peer
                    .scripted
                    .answer_subscribe(request_id, SubscribeAnswer::Accept);
                settle().await;
            }
            "announce" => self.announce(&step.publisher(), step).await,
            "unannounce" => self.unannounce(&step.publisher()).await,
            "join" => {
                let publisher = &self.publishers[&step.publisher()];
                self.release(publisher.announcement.as_ref().unwrap().id())
                    .await;
            }
            "publish" => self.publish(&step.publisher()).await,
            "publishRegister" => {
                self.register_publish(&step.publisher(), before.next_id)
                    .await;
            }
            "publishDone" => self.publish_done(&step.ended()).await,
            "endDrained" => self.end_drained(&step.publisher()).await,
            "disconnect" => {
                let publisher = self.publishers.get_mut(&step.publisher()).unwrap();
                let (ctx, session_id) = (self.ctx.clone(), publisher.peer.session_id);
                publisher.cleanup = Some(tokio::spawn(async move {
                    cleanup_session(session_id, &ctx).await;
                }));
                settle().await;
            }
            "cleanUp" => {
                let name = step.publisher();
                // A remote relay's routes leave the registry with its session.
                self.route_registry
                    .remove_namespace_publisher_relay(&ns(NAMESPACE), &relay_id(&name));
                self.release(self.publishers[&name].cleanup.as_ref().unwrap().id())
                    .await;
            }
            other => panic!("unknown action {other}"),
        }
        self.receive_drained();
        self.settle_workers().await;
        self.adopt_creator();
        self.adopt_tasks(before.next_id);
    }

    async fn release(&self, task: task::Id) {
        self.ctx.directory.steps.release(task);
        settle().await;
    }

    fn take_work(&mut self, name: &str) -> SubscribeWork {
        let subscriber = self.subscribers.get_mut(name).unwrap();
        mem::replace(&mut subscriber.work, SubscribeWork::Answered)
    }

    fn worker(&self, name: &str) -> task::Id {
        let SubscribeWork::Running(worker) = &self.subscribers[name].work else {
            unreachable!("the subscriber's phase was compared");
        };
        worker.id()
    }

    async fn subscribe(&mut self, name: &str) {
        let subscriber = self.subscribers.get_mut(name).unwrap();
        subscriber.request_id = Some(subscriber.peer.scripted.subscribe(&track_key()));
        let MoqtSessionEvent::Subscribe(handler) = subscriber.peer.sent_event().await else {
            unreachable!("the peer sent SUBSCRIBE");
        };
        let (ctx, session_id) = (self.ctx.clone(), subscriber.peer.session_id);
        subscriber.work = SubscribeWork::Running(tokio::spawn(async move {
            Subscribe.begin(&ctx, session_id, handler).await
        }));
        settle().await;
    }

    async fn wait(&mut self, name: &str) {
        let SubscribeWork::Waiting(pending, wait) = self.take_work(name) else {
            unreachable!("the subscriber's phase was compared");
        };
        match within(wait.run()).await {
            WaitEnd::Creation => {
                self.subscribers.get_mut(name).unwrap().work = SubscribeWork::WaitEnded(pending);
            }
            failed => self.resume(name, pending, failed).await,
        }
    }

    async fn cancel(&mut self, name: &str) {
        let (SubscribeWork::Waiting(pending, _) | SubscribeWork::WaitEnded(pending)) =
            self.take_work(name)
        else {
            unreachable!("the subscriber's phase was compared");
        };
        self.subscribers.get_mut(name).unwrap().request_id = None;
        pending.cancel(&self.ctx).await;
        settle().await;
    }

    async fn resume(&mut self, name: &str, pending: PendingSubscribe, end: WaitEnd) {
        let subscriber = self.subscribers.get_mut(name).unwrap();
        let (ctx, session_id) = (self.ctx.clone(), subscriber.peer.session_id);
        subscriber.work = SubscribeWork::Running(tokio::spawn(async move {
            Subscribe.resume(&ctx, session_id, pending, end).await
        }));
        settle().await;
    }

    /// A registering SUBSCRIBE is refused for the track's properties. An
    /// accepting one is refused as its session left, so its egress cannot
    /// start, or as its SUBSCRIBE_OK cannot be sent; the Request ID picks
    /// which. If its consumer is gone, only the first works: the code would
    /// look the track up again instead of sending SUBSCRIBE_OK.
    async fn refuse(&mut self, name: &str) {
        let worker = self.worker(name);
        let subscriber = &self.subscribers[name];
        let (session_id, request_id) = (subscriber.peer.session_id, subscriber.request_id.unwrap());
        let accepting = matches!(
            self.ctx.directory.steps.step_of(worker),
            Some(TrackStep::Accept)
        );
        let consumes = self
            .ctx
            .directory
            .get_downstream_subscription(DownstreamRequestKey::new(session_id, request_id))
            .is_some();
        let session_leaves = accepting && (!consumes || request_id % 4 == 0);
        if session_leaves {
            let repository = &self.ctx.forwarder.repository;
            repository.lock().await.remove(session_id);
            self.release(worker).await;
            self.settle_workers().await;
            assert!(matches!(
                self.subscribers[name].work,
                SubscribeWork::Answered
            ));
            self.connect_subscriber(name).await;
            return;
        }
        subscriber.peer.scripted.take_subscriptions(false);
        self.release(worker).await;
        let subscriber = self.subscribers.get_mut(name).unwrap();
        subscriber.peer.scripted.take_subscriptions(true);
        if accepting {
            subscriber.request_id = None;
        }
    }

    async fn unsubscribe(&mut self, name: &str) {
        let subscriber = self.subscribers.get_mut(name).unwrap();
        let request_id = subscriber.request_id.take().unwrap();
        Unsubscribe
            .handle(
                &self.ctx,
                DownstreamRequestKey::new(subscriber.peer.session_id, request_id),
                None,
            )
            .await;
        settle().await;
    }

    /// The publisher refuses a SUBSCRIBE its PUBLISH crossed as a duplicate
    /// (draft-18 §5.1).
    async fn answer(&mut self, key: &Upstream, accepted: bool) {
        self.release(self.tasks[key].task).await;
        let publisher = self.publishers.get_mut(&key.0).unwrap();
        let session_id = publisher.peer.session_id;
        let sent = publisher.peer.scripted.pending_subscribes().pop();
        let Some(request_id) =
            sent.filter(|request_id| !self.model_requests.contains_key(&(session_id, *request_id)))
        else {
            return;
        };
        self.model_requests.insert((session_id, request_id), key.1);
        let task = self.tasks.get_mut(key).unwrap();
        if accepted {
            task.request_id = Some(request_id);
            publisher.accepted.insert(request_id);
            return;
        }
        let refusal = if task.publish_crossed {
            SubscribeAnswer::RefusedAsDuplicate
        } else {
            SubscribeAnswer::Refuse
        };
        publisher
            .peer
            .scripted
            .answer_subscribe(request_id, refusal);
        settle().await;
    }

    async fn announce(&mut self, name: &str, step: &Step) {
        if session_peer(name) == SessionPeer::Relay {
            self.route_registry
                .add_namespace_publisher_relay(&ns(NAMESPACE), &relay_id(name));
            if !step.forwarded() {
                return;
            }
        }
        let publisher = self.publishers.get_mut(name).unwrap();
        publisher.peer.scripted.publish_namespace(NAMESPACE);
        let MoqtSessionEvent::PublishNamespace(handler) = publisher.peer.sent_event().await else {
            unreachable!("the peer sent PUBLISH_NAMESPACE");
        };
        let (ctx, session_id) = (self.ctx.clone(), publisher.peer.session_id);
        publisher.announcement = Some(tokio::spawn(async move {
            PublishNamespace
                .handle(&ctx, session_id, handler.as_ref())
                .await;
        }));
        settle().await;
    }

    async fn unannounce(&mut self, name: &str) {
        self.route_registry
            .remove_namespace_publisher_relay(&ns(NAMESPACE), &relay_id(name));
        let peer = &self.publishers[name].peer;
        if !self.publishes_namespace(peer.session_id) {
            return;
        }
        peer.scripted.publish_namespace_done(NAMESPACE, None);
        let MoqtSessionEvent::PublishNamespaceDone(handler) = peer.sent_event().await else {
            unreachable!("the peer sent PUBLISH_NAMESPACE_DONE");
        };
        PublishNamespaceDone
            .handle(&self.ctx, peer.session_id, &handler)
            .await;
        settle().await;
    }

    fn publishes_namespace(&self, session_id: SessionId) -> bool {
        self.ctx
            .namespaces
            .state()
            .session_publishes(&ns(NAMESPACE), session_id)
    }

    async fn publish(&mut self, name: &str) {
        let publisher = self.publishers.get_mut(name).unwrap();
        publisher.peer.scripted.publish(&track_key());
        let MoqtSessionEvent::Publish(handler) = publisher.peer.sent_event().await else {
            unreachable!("the peer sent PUBLISH");
        };
        publisher.publish = Some(handler);
    }

    async fn register_publish(&mut self, name: &str, model_request: u64) {
        let publisher = self.publishers.get_mut(name).unwrap();
        let handler = publisher.publish.take().unwrap();
        let session_id = publisher.peer.session_id;
        let answered = publisher.peer.scripted.sent().len();
        Publish.handle(&self.ctx, session_id, handler).await;
        self.ctx.directory.publish_handled(session_id, &track_key());
        for sent in &publisher.peer.scripted.sent()[answered..] {
            if let Sent::PublishOk { request_id } = sent {
                publisher.accepted.insert(*request_id);
                self.model_requests
                    .insert((session_id, *request_id), model_request);
                for (key, task) in &mut self.tasks {
                    task.publish_crossed |= key.0 == name
                        && matches!(
                            self.ctx.directory.steps.step_of(task.task),
                            Some(TrackStep::TaskAnswer)
                        );
                }
            }
        }
        settle().await;
    }

    async fn publish_done(&mut self, ended: &Upstream) {
        let publisher = self.publishers.get_mut(&ended.0).unwrap();
        let session_id = publisher.peer.session_id;
        let request_id = *publisher
            .accepted
            .iter()
            .find(|request_id| self.model_requests[&(session_id, **request_id)] == ended.1)
            .unwrap();
        publisher.accepted.remove(&request_id);
        let end = UpstreamEnd {
            reason: PublishDoneReason {
                status_code: PublishDoneCode::TrackEnded,
                error_reason: "track ended".to_string(),
            },
            stream_count: 0,
        };
        UpstreamPublishDone
            .handle(
                &self.ctx,
                UpstreamRequestKey::new(session_id, request_id),
                end,
            )
            .await;
        settle().await;
    }

    async fn end_drained(&mut self, name: &str) {
        let publisher = self.publishers.get_mut(name).unwrap();
        for (request_id, reason) in mem::take(&mut publisher.drained) {
            UpstreamPublishDone
                .finish(
                    &self.ctx,
                    UpstreamRequestKey::new(publisher.peer.session_id, request_id),
                    reason,
                )
                .await;
        }
        settle().await;
    }

    fn receive_drained(&mut self) {
        for publisher in self.publishers.values_mut() {
            while let Ok(event) = publisher.peer.mailbox_receiver.try_recv() {
                let SessionEvent::UpstreamSubscriptionDrained { request_id, reason } = event else {
                    panic!("a publisher's worker was told something the model leaves out");
                };
                publisher.drained.insert(request_id, reason);
            }
            // The worker exits before its session is cleaned up.
            if publisher.cleanup.is_some() {
                publisher.drained.clear();
            }
        }
    }

    async fn settle_workers(&mut self) {
        for name in self.subscribers.keys().cloned().collect::<Vec<_>>() {
            if !matches!(&self.subscribers[&name].work, SubscribeWork::Running(worker) if worker.is_finished())
            {
                continue;
            }
            let SubscribeWork::Running(worker) = self.take_work(&name) else {
                unreachable!("the worker was just matched");
            };
            if let SubscribeStep::Waiting(pending, wait) = worker.await.unwrap() {
                self.subscribers.get_mut(&name).unwrap().work =
                    SubscribeWork::Waiting(pending, wait);
            }
        }
    }

    /// A creation is for the live entry: a new one, or one whose relay
    /// SUBSCRIBE looks for a client publisher.
    fn adopt_creator(&mut self) {
        for (task, step) in self.ctx.directory.steps.held() {
            if !matches!(step, TrackStep::Resolve)
                || self.creators.values().any(|known| *known == task)
            {
                continue;
            }
            let generation = self
                .ctx
                .directory
                .upstream_tracks
                .get(&track_key())
                .expect("a creation has an entry")
                .generation;
            // An earlier creation of the entry has finished.
            let twin = self.creators.insert(generation, task);
            assert!(
                twin.is_none_or(|twin| self.ctx.directory.steps.step_of(twin).is_none()),
                "one step started two creations"
            );
        }
    }

    fn adopt_tasks(&mut self, model_id: u64) {
        let held = self.ctx.directory.steps.held();
        for (task, step) in held {
            let TrackStep::TaskBegin(publisher, entry, attempt) = step else {
                continue;
            };
            if self.tasks.values().any(|known| known.task == task) {
                continue;
            }
            let name = self
                .publishers
                .iter()
                .find(|(name, known)| match &publisher {
                    UpstreamPublisher::Session(session_id) => known.peer.session_id == *session_id,
                    UpstreamPublisher::Relay(relay) => relay_id(name) == relay.relay_id,
                })
                .map(|(name, _)| name.clone())
                .unwrap();
            let started = UpstreamTask {
                task,
                entry,
                attempt,
                request_id: None,
                publish_crossed: false,
            };
            let twin = self.tasks.insert((name, model_id), started);
            assert!(twin.is_none(), "one step subscribed a publisher twice");
        }
    }

    async fn observe(&self) -> State {
        let mut held: HashMap<task::Id, TrackStep> =
            self.ctx.directory.steps.held().into_iter().collect();
        let mut running = |name: &String, request: &Option<JoinHandle<()>>| {
            let stopped = request
                .as_ref()
                .filter(|request| !request.is_finished())
                .map(|request| held.remove(&request.id()).expect("the request stopped"));
            stopped.map(|_| name.clone())
        };
        let joining = self
            .publishers
            .iter()
            .filter_map(|(name, publisher)| running(name, &publisher.announcement))
            .collect();
        let cleaning_up = self
            .publishers
            .iter()
            .filter_map(|(name, publisher)| running(name, &publisher.cleanup))
            .collect();
        let subscribes = self
            .subscribers
            .iter()
            .map(|(name, subscriber)| (name.clone(), subscriber.phase(&mut held)))
            .collect();
        let creators = self
            .creators
            .iter()
            .filter_map(|(generation, task)| {
                let phase = match held.remove(task)? {
                    TrackStep::Resolve => CreatorPhase::Resolving,
                    TrackStep::Dispatch => CreatorPhase::Dispatching,
                    other => panic!("the creation stopped at {other:?}"),
                };
                Some((*generation, phase))
            })
            .collect();
        let tasks = self
            .tasks
            .iter()
            .filter_map(|(key, task)| {
                let peer = &self.publishers[&key.0].peer;
                Some((key.clone(), task.phase(peer, &mut held)?))
            })
            .collect();
        assert!(
            held.is_empty(),
            "the relay runs tasks the model does not: {held:?}"
        );
        let repository = self.ctx.forwarder.repository.lock().await;
        let connected: BTreeSet<String> = self
            .publishers
            .iter()
            .filter(|(_, publisher)| repository.has_session(publisher.peer.session_id))
            .map(|(name, _)| name.clone())
            .collect();
        let relays = self
            .ctx
            .route_registry
            .find_active_namespace_publishers(&ns(NAMESPACE))
            .await
            .unwrap();
        State {
            entry: self.observe_entry(),
            subscribes,
            creators,
            tasks,
            cleaning_up,
            announced: self
                .publishers
                .iter()
                .filter(|(name, publisher)| match session_peer(name) {
                    SessionPeer::Client => self.publishes_namespace(publisher.peer.session_id),
                    SessionPeer::Relay => {
                        relays.iter().any(|relay| relay.relay_id == relay_id(name))
                    }
                })
                .map(|(name, _)| name.clone())
                .collect(),
            joining,
            publishing: self
                .publishers
                .iter()
                .filter(|(_, publisher)| publisher.publish.is_some())
                .map(|(name, _)| name.clone())
                .collect(),
            alive: connected
                .iter()
                .flat_map(|name| self.served_by(name))
                .collect(),
            connected,
        }
    }

    /// The publisher's `accepted` subscriptions the relay has not unsubscribed.
    fn served_by(&self, name: &str) -> Vec<Upstream> {
        let publisher = &self.publishers[name];
        let sent = publisher.peer.scripted.sent();
        publisher
            .accepted
            .iter()
            .filter(|request_id| {
                !sent.contains(&Sent::Unsubscribe {
                    request_id: **request_id,
                })
            })
            .map(|request_id| self.upstream(publisher.peer.session_id, *request_id))
            .collect()
    }

    fn upstream(&self, session_id: SessionId, request_id: u64) -> Upstream {
        (
            self.publisher_of(session_id),
            self.model_requests[&(session_id, request_id)],
        )
    }

    fn publisher_of(&self, session_id: SessionId) -> String {
        self.publishers
            .iter()
            .find(|(_, publisher)| publisher.peer.session_id == session_id)
            .map(|(name, _)| name.clone())
            .unwrap()
    }

    fn observe_entry(&self) -> Option<Entry> {
        let track = self.ctx.directory.upstream_tracks.get(&track_key())?;
        let consumers = track.consumers.keys().map(|key| {
            let of = |(_, subscriber): &(&String, &Subscriber)| {
                subscriber.peer.session_id == key.session_id
            };
            self.subscribers.iter().find(of).unwrap().0.clone()
        });
        let pending = track.search.attempts().count();
        let exact = track
            .search
            .attempts()
            .filter(|attempt| attempt.match_kind == PublisherMatch::Exact)
            .count();
        assert_eq!(
            pending, exact,
            "every publisher matches the exact namespace"
        );
        let pending_client = track
            .search
            .attempts()
            .filter(|attempt| attempt.peer == SessionPeer::Client)
            .count();
        Some(Entry {
            generation: track.generation,
            creation: creation_state(track.search.creation().borrow().clone()),
            producers: track
                .producers
                .iter()
                .map(|(session_id, producer)| {
                    let request_id = producer.state.subscription.request_id();
                    let initiator = match producer.state.initiator {
                        SubscriptionInitiator::Subscriber => Initiator::Subscriber,
                        SubscriptionInitiator::Publisher => Initiator::Publisher,
                    };
                    let upstream = self.upstream(*session_id, request_id);
                    let end = if producer.held_end.is_some() {
                        ProducerEnd::Held
                    } else if self.publishers[&upstream.0]
                        .drained
                        .contains_key(&request_id)
                    {
                        ProducerEnd::Draining
                    } else {
                        ProducerEnd::NoEnd
                    };
                    (upstream, initiator, end)
                })
                .collect(),
            consumers: consumers.collect(),
            pending,
            pending_client,
            overdue: track.search.overdue_attempts(),
            client_producer: creation_state(track.search.client_producer_state()),
            subscribing: track
                .subscribing
                .keys()
                .map(|session_id| self.publisher_of(*session_id))
                .collect(),
            last_producer_end: track.search.lost_a_producer(),
            client_reservations: track.reservations.client,
            relay_reservations: track.reservations.relay,
        })
    }

    async fn check(&self, model: &State) {
        let relay = self.observe().await;
        assert_eq!(relay.entry, model.entry, "the track's entry");
        assert_eq!(relay.subscribes, model.subscribes, "the SUBSCRIBEs");
        assert_eq!(relay.tasks, model.tasks, "the upstream SUBSCRIBEs");
        assert_eq!(relay.alive, model.alive, "what the publishers serve");
        assert_eq!(relay, *model);
    }
}

impl Subscriber {
    fn phase(&self, held: &mut HashMap<task::Id, TrackStep>) -> SubscribePhase {
        match &self.work {
            SubscribeWork::Running(worker) => match held.remove(&worker.id()) {
                Some(TrackStep::Register) => SubscribePhase::Registering,
                Some(TrackStep::Accept) => SubscribePhase::Accepting,
                other => panic!("the SUBSCRIBE stopped at {other:?}"),
            },
            SubscribeWork::Waiting(..) => SubscribePhase::Waiting,
            SubscribeWork::WaitEnded(_) => SubscribePhase::WaitEnded,
            SubscribeWork::Answered => self.told(),
        }
    }

    fn told(&self) -> SubscribePhase {
        let Some(current) = self.request_id else {
            return SubscribePhase::Idle;
        };
        let last = self
            .peer
            .scripted
            .sent()
            .into_iter()
            .rfind(|sent| {
                matches!(sent, Sent::SubscribeOk { request_id }
                    | Sent::SubscribeError { request_id, .. }
                    | Sent::PublishDone { request_id } if *request_id == current)
            })
            .expect("the SUBSCRIBE was answered");
        match last {
            Sent::SubscribeOk { .. } => SubscribePhase::Subscribed,
            _ => SubscribePhase::Idle,
        }
    }
}

impl UpstreamTask {
    fn phase(&self, peer: &Peer, held: &mut HashMap<task::Id, TrackStep>) -> Option<TaskPhase> {
        match held.remove(&self.task) {
            Some(TrackStep::TaskBegin(..)) => Some(TaskPhase::Begin),
            Some(TrackStep::TaskAnswer) => Some(TaskPhase::Subscribing),
            Some(TrackStep::TaskIngest) => Some(TaskPhase::Ingesting),
            Some(TrackStep::TaskCheckGone) => Some(TaskPhase::Joined),
            None => peer
                .scripted
                .pending_subscribes()
                .iter()
                .any(|pending| Some(*pending) == self.request_id)
                .then_some(TaskPhase::Answered),
            other => panic!("the upstream SUBSCRIBE stopped at {other:?}"),
        }
    }
}

async fn replay(trace: &Trace, replayed: &mut BTreeMap<String, usize>) {
    let steps: Vec<Step> = trace.states.iter().map(Step::new).collect();
    let mut driver = Driver::new(&steps[0].state).await;
    driver.check(&steps[0].state).await;
    for (index, pair) in steps.windows(2).enumerate() {
        let [before, step] = pair else {
            unreachable!("windows of two");
        };
        eprintln!(
            "{} step {}: {}{}",
            trace.path.display(),
            index + 1,
            step.action,
            step.picked()
        );
        driver.step(before, step).await;
        driver.check(&step.state).await;
        *replayed.entry(step.action.clone()).or_default() += 1;
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_every_trace(replay);
}
