use std::{collections::BTreeSet, sync::Arc, time::Duration};

use futures::FutureExt;
use serde_json::Value;
use tokio::{sync::mpsc, task::JoinHandle};

use super::{FollowEvent, TrackFollower};
use crate::{
    RequestErrorCode, Session, SessionEvent, Subscription as MoqtSubscription,
    TerminationErrorCode, TrackName, TrackNamespace,
    client::{Session as ClientSession, TrackWatch},
    modules::{
        executor::{self, AbortOnDrop},
        moqt::domains::namespace_watchers::QueueProbe,
        test_support::{
            follow_steps::{FollowSource, FollowStep, FollowSteps, FollowerKind},
            in_memory_draft18_sessions,
            model_traces::{Trace, action, boolean, nondet, set, tag, traces, var},
            within,
        },
    },
    object::ContentExists,
    publish::{PublishDoneCode, PublishOption},
    subscribe::SubscribeHandler,
};

const NAMESPACE: &[&str] = &["room", "viewer"];
const TRACK: &str = "input";
/// The prefix of the model's `TrackWatch`. The peer publishes nothing under
/// it, so `TrackWatch::next` returns only `None`.
const WATCHED: &[&str] = &["watched"];
const SETTLED: Duration = Duration::from_millis(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Follower {
    Idle,
    Subscribing,
    Following,
    FollowingWithHandover,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Live,
    SessionEnded,
    RoutesEnded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchNext {
    NotWaiting,
    Waiting,
    ReturnedNone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    follower: Follower,
    inbox: Vec<bool>,
    announcers: BTreeSet<String>,
    last_seen: bool,
    subscribed_withdrawn: bool,
    phase: Phase,
    announcements_open: bool,
    handlers_held: bool,
    watch_closed: bool,
    watch_next: WatchNext,
}

struct ModelState {
    action: String,
    publisher: Option<String>,
    ok: Option<bool>,
    observed: Observed,
}

struct Driver {
    client: ClientSession,
    peer: Arc<Session>,
    peer_events: mpsc::UnboundedReceiver<SessionEvent>,
    _peer_pump: AbortOnDrop,
    steps: Arc<FollowSteps>,
    follower: TrackFollower,
    announcements: QueueProbe,
    watch: Arc<TrackWatch>,
    /// The follower's SUBSCRIBE, unanswered.
    subscribe: Option<SubscribeHandler>,
    /// The peer's side of the followed subscription.
    followed: Option<MoqtSubscription>,
    announcers: BTreeSet<String>,
    session_ended: bool,
    last_seen: bool,
    subscribed_withdrawn: bool,
    previous_follower: Follower,
    watch_closed: bool,
    watch_next: Option<JoinHandle<bool>>,
    watch_returned: bool,
}

impl Driver {
    async fn new() -> Self {
        let (client, peer) = in_memory_draft18_sessions().await;
        let peer = Arc::new(peer);
        let (peer_events, _peer_pump) = pump(peer.clone());
        let client = ClientSession::new(client);
        let steps = client.routes().steps.clone();
        steps.hold();
        let follower = within(client.follow_track(NAMESPACE, TRACK)).await.unwrap();
        let watch = Arc::new(within(client.watch_tracks(WATCHED)).await.unwrap());
        let Ok([announcements]) = <[QueueProbe; 1]>::try_from(client.routes().watchers.probes())
        else {
            panic!("the follower's is the only namespace watcher");
        };
        settle().await;
        Self {
            client,
            peer,
            peer_events,
            _peer_pump,
            steps,
            follower,
            announcements,
            watch,
            subscribe: None,
            followed: None,
            announcers: BTreeSet::new(),
            session_ended: false,
            last_seen: false,
            subscribed_withdrawn: false,
            previous_follower: Follower::Idle,
            watch_closed: false,
            watch_next: None,
            watch_returned: false,
        }
    }

    async fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "announce" => {
                let publisher = after.publisher.clone().expect("announce picks p");
                if self.announcers.is_empty() {
                    within(self.peer.publisher().publish_namespace(namespace()))
                        .await
                        .expect("the client acknowledges PUBLISH_NAMESPACE");
                }
                self.announcers.insert(publisher);
            }
            "withdraw" => {
                let publisher = after.publisher.as_ref().expect("withdraw picks p");
                self.announcers.remove(publisher);
                if self.announcers.is_empty() {
                    within(self.peer.publisher().publish_namespace_done(namespace()))
                        .await
                        .unwrap();
                }
            }
            "takeAnnouncement" => {
                let taken = self
                    .announcements
                    .queued()
                    .first()
                    .map(|event| event.active);
                self.steps
                    .release(FollowStep::Take(FollowSource::Announcements));
                self.last_seen = taken.expect("an announcement is queued");
            }
            "subscribeAnswered" => {
                self.answer(after.ok.expect("subscribeAnswered picks ok"))
                    .await;
            }
            "takePublish" => {
                let publisher = self.peer.publisher();
                let published = tokio::spawn(async move {
                    publisher
                        .publish(
                            namespace(),
                            TrackName::from(TRACK),
                            PublishOption::default(),
                        )
                        .await
                });
                settle().await;
                self.steps
                    .release(FollowStep::Take(FollowSource::Publishes));
                let published = within(published).await.unwrap();
                self.followed = Some(published.expect("the follower accepts the PUBLISH"));
            }
            "followedLeft" => {
                let followed = self.followed.take().expect("a subscription is followed");
                if !self.session_ended {
                    within(self.peer.publisher().publish_done(
                        &followed,
                        PublishDoneCode::TrackEnded,
                        0,
                        String::new(),
                    ))
                    .await
                    .unwrap();
                }
                settle().await;
                self.steps.release(FollowStep::Take(FollowSource::Followed));
            }
            "followerEnds" => {
                let source =
                    if self.announcements.is_closed() && self.announcements.queued().is_empty() {
                        FollowSource::Announcements
                    } else {
                        FollowSource::Publishes
                    };
                self.steps.release(FollowStep::Take(source));
            }
            "sessionEnds" => {
                self.peer
                    .close_with_error(TerminationErrorCode::NoError, "session ended");
                self.session_ended = true;
            }
            "routesEnd" => self.steps.release(FollowStep::EndRoutes),
            "watchCallsNext" => {
                let watch = self.watch.clone();
                self.watch_next = Some(tokio::spawn(async move { watch.next().await.is_none() }));
            }
            "watchNextEnds" => {
                let next = self
                    .watch_next
                    .take()
                    .expect("the application waits in next");
                assert!(next.is_finished(), "TrackWatch::next has not returned");
                assert!(
                    within(next).await.unwrap(),
                    "TrackWatch::next returned an event"
                );
                self.watch_returned = true;
            }
            "watchClose" => {
                let watch = self.watch.clone();
                tokio::spawn(async move {
                    let _ = watch.close().await;
                });
                self.watch_closed = true;
            }
            other => panic!("unknown action {other}"),
        }
        settle().await;
        self.take_peer_events();
    }

    async fn answer(&mut self, ok: bool) {
        let subscribe = self.subscribe.take();
        if ok {
            let subscribe = subscribe.expect("the peer has the follower's SUBSCRIBE");
            let track_alias = within(subscribe.ok(0, ContentExists::False)).await.unwrap();
            self.followed = Some(subscribe.into_subscription(track_alias));
        } else if !self.session_ended {
            let subscribe = subscribe.expect("the peer has the follower's SUBSCRIBE");
            within(subscribe.error(RequestErrorCode::TrackDoesNotExist, "gone".to_string()))
                .await
                .unwrap();
        }
        settle().await;
        self.steps.release(FollowStep::Answered);
    }

    fn take_peer_events(&mut self) {
        while let Ok(event) = self.peer_events.try_recv() {
            if let SessionEvent::Subscribe(subscribe) = event {
                assert!(
                    self.subscribe.replace(subscribe).is_none(),
                    "the follower sends one SUBSCRIBE at a time"
                );
            }
        }
    }

    fn follower(&mut self) -> Follower {
        if self.follow_task_ended() {
            return Follower::Ended;
        }
        let held = self.steps.held();
        let taking: Vec<_> = held
            .iter()
            .filter(|step| matches!(step, FollowStep::Take(_)))
            .collect();
        match taking.len() {
            0 => Follower::Subscribing,
            4 => match self.steps.follower().expect("a turn began") {
                FollowerKind::Idle => Follower::Idle,
                FollowerKind::Following => Follower::Following,
                FollowerKind::FollowingWithHandover => Follower::FollowingWithHandover,
            },
            _ => panic!("the follow task waits in select! for its source, held {held:?}"),
        }
    }

    fn follow_task_ended(&self) -> bool {
        loop {
            match self.follower.next().now_or_never() {
                Some(Some(FollowEvent::PublisherLeft)) => {}
                Some(Some(FollowEvent::Object(_))) => panic!("the peer writes no object"),
                Some(None) => return true,
                None => return false,
            }
        }
    }

    fn phase(&self) -> Phase {
        if *self.client.routes().ended().borrow() {
            Phase::RoutesEnded
        } else if self.steps.held().contains(&FollowStep::EndRoutes) {
            Phase::SessionEnded
        } else {
            Phase::Live
        }
    }

    fn handlers_held(&self) -> bool {
        match self.client.routes().handler_count() {
            2 => true,
            0 => false,
            count => panic!("{count} handlers: the follower's and the watch's go together"),
        }
    }

    fn watch_next(&self) -> WatchNext {
        match &self.watch_next {
            Some(_) => WatchNext::Waiting,
            None if self.watch_returned => WatchNext::ReturnedNone,
            None => WatchNext::NotWaiting,
        }
    }

    fn observe(&mut self) -> Observed {
        let follower = self.follower();
        if follower == Follower::Subscribing
            && self.previous_follower != Follower::Subscribing
            && !self.last_seen
        {
            self.subscribed_withdrawn = true;
        }
        self.previous_follower = follower;
        Observed {
            follower,
            inbox: self
                .announcements
                .queued()
                .into_iter()
                .map(|event| event.active)
                .collect(),
            announcers: self.announcers.clone(),
            last_seen: self.last_seen,
            subscribed_withdrawn: self.subscribed_withdrawn,
            phase: self.phase(),
            announcements_open: !self.announcements.is_closed(),
            handlers_held: self.handlers_held(),
            watch_closed: self.watch_closed,
            watch_next: self.watch_next(),
        }
    }

    fn check(&mut self, model: &Observed, at: &str) {
        assert_eq!(self.observe(), *model, "{at}");
        let next_may_return = model.watch_closed || !model.handlers_held;
        if let Some(next) = &self.watch_next {
            assert!(
                next_may_return || !next.is_finished(),
                "{at}: TrackWatch::next returned while the watch is open"
            );
        }
    }
}

/// Answers the client's SUBSCRIBE_NAMESPACEs and hands over the peer's other
/// events.
fn pump(peer: Arc<Session>) -> (mpsc::UnboundedReceiver<SessionEvent>, AbortOnDrop) {
    let (event_sender, event_receiver) = mpsc::unbounded_channel();
    let pump = executor::spawn("model-based-test-peer", async move {
        while let Ok(event) = peer.receive_event().await {
            match event {
                SessionEvent::SubscribeNameSpace(handler) => handler.ok().await.unwrap(),
                event => {
                    let _ = event_sender.send(event);
                }
            }
        }
    });
    (event_receiver, pump.abort_on_drop())
}

fn namespace() -> TrackNamespace {
    TrackNamespace::from(NAMESPACE)
}

async fn settle() {
    tokio::time::sleep(SETTLED).await;
}

fn follower(value: &Value) -> Follower {
    match tag(value) {
        "Idle" => Follower::Idle,
        "Subscribing" => Follower::Subscribing,
        "Following" => Follower::Following,
        "FollowingWithHandover" => Follower::FollowingWithHandover,
        "Ended" => Follower::Ended,
        other => panic!("unknown Follower {other}"),
    }
}

fn phase(value: &Value) -> Phase {
    match tag(value) {
        "Live" => Phase::Live,
        "SessionEnded" => Phase::SessionEnded,
        "RoutesEnded" => Phase::RoutesEnded,
        other => panic!("unknown Phase {other}"),
    }
}

fn watch_next(value: &Value) -> WatchNext {
    match tag(value) {
        "NotWaiting" => WatchNext::NotWaiting,
        "Waiting" => WatchNext::Waiting,
        "ReturnedNone" => WatchNext::ReturnedNone,
        other => panic!("unknown WatchNext {other}"),
    }
}

fn name(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    ModelState {
        action: action(state).to_owned(),
        publisher: nondet(state, "p").map(name),
        ok: nondet(state, "ok").map(boolean),
        observed: Observed {
            follower: follower(&s["follower"]),
            inbox: s["inbox"].as_array().unwrap().iter().map(boolean).collect(),
            announcers: set(&s["announcers"]).iter().map(name).collect(),
            last_seen: boolean(&s["lastSeen"]),
            subscribed_withdrawn: boolean(&s["subscribedWithdrawn"]),
            phase: phase(&s["phase"]),
            announcements_open: boolean(&s["announcementsOpen"]),
            handlers_held: boolean(&s["handlersHeld"]),
            watch_closed: boolean(&s["watchClosed"]),
            watch_next: watch_next(&s["watchNext"]),
        },
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new().await;
    let path = trace.path.display();
    driver.check(&states[0].observed, &format!("{path} init"));
    for (step, after) in states.iter().enumerate().skip(1) {
        let at = format!("{path} step {step}: {}", after.action);
        eprintln!("{at}");
        driver.step(after).await;
        driver.check(&after.observed, &at);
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
