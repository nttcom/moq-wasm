use std::collections::{BTreeMap, BTreeSet, HashMap};

use moqt::publish::PublishDoneCode;
use quint_replay::{Trace, Value, action, boolean, map, nondet, replay_every_trace, set, tag, var};
use tokio::{
    sync::mpsc,
    task::{self, JoinHandle},
};

use super::*;
use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            drain_release::ReleaseUnwatchedPublishes, malformed_track::MalformedTrackCleanup,
            publish::Publish, unsubscribe::Unsubscribe, upstream_publish_done::UpstreamPublishDone,
        },
        session_workers::session_cleanup::cleanup_session,
    },
    data_plane::ingress::ingest_task::{IngestTask, UpstreamEnd},
    directory::track::{Producer, ProducerState, SubscriptionInitiator},
    domain::{
        publish_done_reason::PublishDoneReason,
        request_key::{DownstreamRequestKey, UpstreamRequestKey},
        session_id::SessionId,
        session_peer::SessionPeer,
    },
    session::{
        Session, moqt_session_event::MoqtSessionEvent, session_event::SessionEvent,
        session_repository::SessionAdded,
    },
    test_support::{
        directory_fixtures::{
            delivery_control, downstream_subscription, register_downstream, track_key,
        },
        in_memory_route_registry::InMemoryRouteRegistry,
        mock_session::session_repository,
        relay_harness::fixtures::subscription::upstream_subscription,
        scripted_session::{ScriptedPeer, Sent},
        steps::settle,
        track_route_steps::TrackRouteStep,
        within,
    },
};

/// The subscriber session whose UNSUBSCRIBE releases every PUBLISH; the
/// clients take the session IDs after it.
const RELEASER_SESSION: SessionId = SessionId::new(1);
/// Each step ends the subscriptions it adds, so the next one reuses the ID.
const ADDED_REQUEST_ID: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Joining,
    Joined,
    Member,
    RollingBack,
    Reverting,
    Leaving,
}

#[derive(Debug, PartialEq, Eq)]
struct State {
    members: BTreeSet<String>,
    route: bool,
    phase: BTreeMap<String, Phase>,
    releaser: Phase,
}

impl State {
    fn new(state: &Value) -> Self {
        let model = var(state, "s");
        Self {
            members: set(&model["members"]).iter().map(string).collect(),
            route: boolean(&model["route"]),
            phase: map(&model["phase"])
                .map(|(client, phase)| (string(client), self::phase(phase)))
                .collect(),
            releaser: phase(&model["releaser"]),
        }
    }
}

fn phase(value: &Value) -> Phase {
    match tag(value) {
        "Idle" => Phase::Idle,
        "Joining" => Phase::Joining,
        "Joined" => Phase::Joined,
        "Member" => Phase::Member,
        "RollingBack" => Phase::RollingBack,
        "Reverting" => Phase::Reverting,
        "Leaving" => Phase::Leaving,
        other => panic!("unknown Phase {other}"),
    }
}

fn string(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

struct Step {
    action: String,
    picks: Value,
    state: State,
}

impl Step {
    fn new(state: &Value) -> Self {
        Self {
            action: action(state).to_owned(),
            picks: state.clone(),
            state: State::new(state),
        }
    }

    fn pick(&self, name: &str) -> &Value {
        nondet(&self.picks, name)
            .unwrap_or_else(|| panic!("{} without a pick of {name}", self.action))
    }

    fn client(&self) -> String {
        string(self.pick("c"))
    }

    fn registered(&self) -> bool {
        boolean(self.pick("registered"))
    }

    fn picked(&self) -> String {
        ["c", "registered"]
            .iter()
            .filter_map(|name| nondet(&self.picks, name).map(|value| format!(" {name}={value}")))
            .collect()
    }
}

#[derive(Clone, Copy)]
enum Handling {
    Publish,
    /// A PUBLISH whose route could not be registered, after the rollback.
    RolledBackPublish,
    /// An end of a subscription the client serves.
    End,
}

struct Work {
    task: JoinHandle<()>,
    handling: Handling,
}

struct Client {
    session_id: SessionId,
    session: Arc<dyn Session>,
    scripted: ScriptedPeer,
    mailbox_receiver: mpsc::UnboundedReceiver<SessionEvent>,
    /// The client's last PUBLISH, until its worker handles an end of it.
    publish: Option<u64>,
    work: Option<Work>,
}

impl Client {
    fn phase(&self, held: &mut HashMap<task::Id, TrackRouteStep>) -> Phase {
        let Some(work) = &self.work else {
            let answered_ok = self.publish.is_some_and(|request_id| {
                self.scripted
                    .sent()
                    .contains(&Sent::PublishOk { request_id })
            });
            return if answered_ok {
                Phase::Member
            } else {
                Phase::Idle
            };
        };
        match (held.remove(&work.task.id()), work.handling) {
            (Some(TrackRouteStep::Reconcile), Handling::Publish) => Phase::Joining,
            (Some(TrackRouteStep::Reconcile), Handling::RolledBackPublish) => Phase::Reverting,
            (Some(TrackRouteStep::Reconcile), Handling::End) => Phase::Leaving,
            (Some(TrackRouteStep::RollBack), _) => Phase::RollingBack,
            (Some(TrackRouteStep::PublishOk), _) => Phase::Joined,
            (None, _) => panic!("the worker runs past every step"),
        }
    }
}

struct Driver {
    ctx: RelayContext,
    route_registry: Arc<InMemoryRouteRegistry>,
    session_added_receiver: mpsc::UnboundedReceiver<SessionAdded>,
    next_session_id: u64,
    clients: BTreeMap<String, Client>,
    /// Every session a client had, by its ID.
    session_clients: HashMap<SessionId, String>,
    releaser: Option<JoinHandle<()>>,
}

fn track_ended() -> PublishDoneReason {
    PublishDoneReason {
        status_code: PublishDoneCode::TrackEnded,
        error_reason: "track ended".to_string(),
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
        ctx.namespace_routes.steps.hold();
        let mut driver = Self {
            ctx,
            route_registry,
            session_added_receiver,
            next_session_id: RELEASER_SESSION.as_u64() + 1,
            clients: BTreeMap::new(),
            session_clients: HashMap::new(),
            releaser: None,
        };
        for name in initial.phase.keys() {
            let client = driver.connect(name).await;
            driver.clients.insert(name.clone(), client);
        }
        driver
    }

    async fn connect(&mut self, name: &str) -> Client {
        let session_id = SessionId::new(self.next_session_id);
        self.next_session_id += 1;
        self.session_clients.insert(session_id, name.to_owned());
        let (new_session, scripted) = ScriptedPeer::new_session(session_id);
        let mut repository = self.ctx.forwarder.repository.lock().await;
        repository.add(new_session);
        Client {
            session_id,
            session: repository.session(session_id).unwrap(),
            scripted,
            mailbox_receiver: self
                .session_added_receiver
                .try_recv()
                .unwrap()
                .mailbox_receiver,
            publish: None,
            work: None,
        }
    }

    async fn step(&mut self, step: &Step) {
        match step.action.as_str() {
            "publish" => self.publish(&step.client()).await,
            "reconcileClient" => {
                let task = self.work(&step.client()).task.id();
                self.reconcile(task, step.registered()).await;
            }
            "rollBack" => {
                let work = self.clients.get_mut(&step.client()).unwrap().work.as_mut();
                let work = work.expect("the client's phase was compared");
                work.handling = Handling::RolledBackPublish;
                let task = work.task.id();
                self.release(task).await;
            }
            "publishOk" => {
                let draining = self.ctx.directory.draining_since_ms().is_some();
                let client = self.clients.get_mut(&step.client()).unwrap();
                let session_id = client.session_id;
                let work = client.work.as_mut();
                let work = work.expect("the client's phase was compared");
                let task = work.task.id();
                // A draining relay goes on to release the PUBLISH it answered.
                if draining
                    && self
                        .ctx
                        .directory
                        .tracks_fed_by(session_id)
                        .iter()
                        .any(|entry| entry.track_key == track_key())
                {
                    work.handling = Handling::End;
                    client.publish = None;
                }
                self.release(task).await;
            }
            "drain" => self.ctx.directory.begin_draining(0),
            "publishDone" => self.publish_done(&step.client()).await,
            "subscribedPublishDone" => self.subscribed_publish_done(&step.client()).await,
            "disconnect" => {
                let name = step.client();
                let session_id = self.clients[&name].session_id;
                let ctx = self.ctx.clone();
                self.end(
                    &name,
                    async move { cleanup_session(session_id, &ctx).await },
                )
                .await;
                // The session that replaces it starts idle; the cleanup stays the client's work.
                let work = self.clients.get_mut(&name).unwrap().work.take();
                let mut replacement = self.connect(&name).await;
                replacement.work = work;
                self.clients.insert(name, replacement);
            }
            "drainRelease" => {
                let name = step.client();
                let session_id = self.clients[&name].session_id;
                let ctx = self.ctx.clone();
                self.end(&name, async move {
                    ReleaseUnwatchedPublishes.handle(&ctx, session_id).await;
                })
                .await;
            }
            "malformed" => {
                let ctx = self.ctx.clone();
                self.end(&step.client(), async move {
                    MalformedTrackCleanup.handle(&ctx, &track_key()).await;
                })
                .await;
            }
            "releaseAll" => self.release_all().await,
            "releaserReconcile" => {
                let task = self.releaser.as_ref().unwrap().id();
                self.reconcile(task, step.registered()).await;
            }
            other => panic!("unknown action {other}"),
        }
        self.finish_work().await;
    }

    fn work(&self, name: &str) -> &Work {
        self.clients[name]
            .work
            .as_ref()
            .expect("the client's phase was compared")
    }

    async fn release(&self, task: task::Id) {
        self.ctx.namespace_routes.steps.release(task);
        settle().await;
    }

    async fn reconcile(&self, task: task::Id, registered: bool) {
        self.route_registry.fail_track_registrations(!registered);
        self.release(task).await;
    }

    async fn publish(&mut self, name: &str) {
        let client = self.clients.get_mut(name).unwrap();
        client.publish = Some(client.scripted.publish(&track_key()));
        let MoqtSessionEvent::Publish(handler) =
            within(client.session.receive_moqt_session_event())
                .await
                .unwrap()
        else {
            unreachable!("the peer sent PUBLISH");
        };
        let (ctx, session_id) = (self.ctx.clone(), client.session_id);
        self.work_on(name, Handling::Publish, async move {
            Publish.handle(&ctx, session_id, handler).await;
        })
        .await;
    }

    async fn work_on(
        &mut self,
        name: &str,
        handling: Handling,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        self.clients.get_mut(name).unwrap().work = Some(Work {
            task: tokio::spawn(work),
            handling,
        });
        settle().await;
    }

    async fn end(&mut self, name: &str, end: impl Future<Output = ()> + Send + 'static) {
        self.clients.get_mut(name).unwrap().publish = None;
        self.work_on(name, Handling::End, end).await;
    }

    /// The ingest reads the streams the PUBLISH_DONE counted, none here,
    /// before the worker ends the subscription. The PUBLISH_DONE of a PUBLISH
    /// the relay already ended finds no subscription to drain.
    async fn publish_done(&mut self, name: &str) {
        let client = &self.clients[name];
        let end = UpstreamEnd {
            reason: track_ended(),
            stream_count: 0,
        };
        let request_id = client.publish.unwrap();
        UpstreamPublishDone
            .handle(
                &self.ctx,
                UpstreamRequestKey::new(client.session_id, request_id),
                end,
            )
            .await;
        settle().await;
        let client = self.clients.get_mut(name).unwrap();
        let Ok(event) = client.mailbox_receiver.try_recv() else {
            client.publish = None;
            return;
        };
        let SessionEvent::UpstreamSubscriptionDrained { request_id, reason } = event else {
            panic!("the ingest told the worker something else than the drain");
        };
        let (ctx, session_id) = (self.ctx.clone(), client.session_id);
        self.end(name, async move {
            UpstreamPublishDone
                .finish(
                    &ctx,
                    UpstreamRequestKey::new(session_id, request_id),
                    reason,
                )
                .await;
        })
        .await;
    }

    /// The relay's SUBSCRIBE the client serves is outside the model: its
    /// producer joins the track just before the client's PUBLISH_DONE ends it.
    async fn subscribed_publish_done(&mut self, name: &str) {
        let session_id = self.clients[name].session_id;
        let state = ProducerState {
            subscription: upstream_subscription(ADDED_REQUEST_ID),
            initiator: SubscriptionInitiator::Subscriber,
            peer: SessionPeer::Client,
            forward: true,
            on_demand: false,
        };
        self.ctx.directory.register_upstream_subscription(
            track_key(),
            session_id,
            Producer::new(state, IngestTask::idle()),
        );
        let ctx = self.ctx.clone();
        self.end(name, async move {
            UpstreamPublishDone
                .finish(
                    &ctx,
                    UpstreamRequestKey::new(session_id, ADDED_REQUEST_ID),
                    track_ended(),
                )
                .await;
        })
        .await;
    }

    /// The subscriber's consumer is outside the model: it joins the track
    /// just before its UNSUBSCRIBE.
    async fn release_all(&mut self) {
        register_downstream(
            &self.ctx.directory,
            RELEASER_SESSION,
            ADDED_REQUEST_ID,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        )
        .expect("a client publishes the track");
        let ctx = self.ctx.clone();
        self.releaser = Some(tokio::spawn(async move {
            Unsubscribe
                .handle(
                    &ctx,
                    DownstreamRequestKey::new(RELEASER_SESSION, ADDED_REQUEST_ID),
                    None,
                )
                .await;
        }));
        settle().await;
    }

    async fn finish_work(&mut self) {
        for client in self.clients.values_mut() {
            if client
                .work
                .as_ref()
                .is_some_and(|work| work.task.is_finished())
            {
                client.work.take().unwrap().task.await.unwrap();
            }
            assert!(
                client.mailbox_receiver.is_empty(),
                "a client's worker was told something the model leaves out"
            );
        }
        if self.releaser.as_ref().is_some_and(JoinHandle::is_finished) {
            self.releaser.take().unwrap().await.unwrap();
        }
    }

    fn observe(&self) -> State {
        let mut held: HashMap<task::Id, TrackRouteStep> =
            self.ctx.namespace_routes.steps.held().into_iter().collect();
        let phase = self
            .clients
            .iter()
            .map(|(name, client)| (name.clone(), client.phase(&mut held)))
            .collect();
        let releaser = match &self.releaser {
            None => Phase::Idle,
            Some(task) => match held.remove(&task.id()) {
                Some(TrackRouteStep::Reconcile) => Phase::Leaving,
                other => panic!("the releaser stopped at {other:?}"),
            },
        };
        assert!(
            held.is_empty(),
            "the relay runs tasks the model does not: {held:?}"
        );
        let route = self
            .ctx
            .namespace_routes
            .held_tracks()
            .contains(&track_key());
        assert_eq!(
            self.route_registry
                .routes()
                .track_publishers
                .contains(&track_key()),
            route,
            "the registry holds the routes NamespaceRoutes holds"
        );
        State {
            members: self.members(),
            route,
            phase,
            releaser,
        }
    }

    fn members(&self) -> BTreeSet<String> {
        let Some(track) = self.ctx.directory.upstream_tracks.get(&track_key()) else {
            return BTreeSet::new();
        };
        track
            .producers
            .iter()
            .map(|(session_id, producer)| {
                assert_eq!(
                    producer.state.initiator,
                    SubscriptionInitiator::Publisher,
                    "every producer left is a PUBLISH"
                );
                self.session_clients[session_id].clone()
            })
            .collect()
    }

    fn check(&self, model: &State) {
        let relay = self.observe();
        assert_eq!(relay.phase, model.phase, "the workers");
        assert_eq!(relay, *model);
    }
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
    // Act / Assert
    replay_every_trace(replay);
}
