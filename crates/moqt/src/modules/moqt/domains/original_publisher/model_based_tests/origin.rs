use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{
    NAMESPACE, OriginalPublisher, OutletKind, PublishTrackError, Publishing, SessionPair, TRACK,
    ensure_track, settle, track_view,
};
use crate::{
    RequestErrorCode, RequestFailure, SessionEvent, Subscription,
    modules::test_support::{
        next_event,
        quint_replay::{Trace, action, boolean, map, nondet, set, tag, traces, var},
        within,
    },
    publish::PublishHandler,
    subscribe::{FilterType, SubscribeOption},
};

// `SUBSCRIBERS` and `PUBLISH_PEERS` of `origin_replay`.
const SUBSCRIBERS: [&str; 2] = ["s1", "s2"];
const PUBLISH_PEER: &str = "p1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Publication {
    Subscribed,
    Published,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubscribeState {
    Idle,
    Sent,
    Checked,
    Active,
    Unsubscribing,
    Unsubscribed,
    Done,
    Rejected,
    NotSupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerState {
    Idle,
    Offered,
    Active,
    Unsubscribing,
    Unsubscribed,
    Done,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    registered: bool,
    ended: bool,
    outlets: BTreeMap<String, Publication>,
    subscriptions: BTreeSet<String>,
    publishing: Option<String>,
    registering: BTreeSet<String>,
    subscribers: BTreeMap<String, SubscribeState>,
    peers: BTreeMap<String, PeerState>,
}

struct ModelState {
    action: String,
    actor: Option<String>,
    observed: Observed,
}

struct SubscriberDriver {
    pair: SessionPair,
    state: SubscribeState,
    subscription: Option<Subscription>,
}

struct PeerDriver {
    pair: SessionPair,
    state: PeerState,
    publishing: Option<Publishing>,
    offer: Option<PublishHandler>,
    subscription: Option<Subscription>,
    registering: bool,
}

struct Driver {
    origin: OriginalPublisher,
    subscribers: BTreeMap<&'static str, SubscriberDriver>,
    peer: PeerDriver,
}

impl Driver {
    async fn new() -> Self {
        let mut subscribers = BTreeMap::new();
        for name in SUBSCRIBERS {
            subscribers.insert(
                name,
                SubscriberDriver {
                    pair: SessionPair::new().await,
                    state: SubscribeState::Idle,
                    subscription: None,
                },
            );
        }
        Self {
            origin: OriginalPublisher::default(),
            subscribers,
            peer: PeerDriver {
                pair: SessionPair::new().await,
                state: PeerState::Idle,
                publishing: None,
                offer: None,
                subscription: None,
                registering: false,
            },
        }
    }

    fn subscriber(&mut self, model: &ModelState) -> &mut SubscriberDriver {
        let name = model
            .actor
            .as_deref()
            .expect("a subscriber action names one");
        self.subscribers.get_mut(name).unwrap()
    }

    async fn step(&mut self, model: &ModelState) {
        let origin = self.origin.clone();
        match model.action.as_str() {
            "ensureTrack" => ensure_track(&origin).await,
            "endTrack" => origin.end_track(&NAMESPACE, &TRACK).await.unwrap(),
            "sendSubscribe" => self.subscriber(model).state = SubscribeState::Sent,
            "handleSubscribe" => self.subscriber(model).handle_subscribe(&origin).await,
            "sendUnsubscribe" => self.subscriber(model).state = SubscribeState::Unsubscribing,
            "releaseSubscriber" => {
                let subscriber = self.subscriber(model);
                let subscription = subscriber.subscription.take().unwrap();
                subscriber.pair.unsubscribe(&origin, &subscription).await;
                subscriber.state = SubscribeState::Unsubscribed;
            }
            "resubscribe" => {
                let subscriber = self.subscriber(model);
                subscriber.state = SubscribeState::Idle;
                subscriber.subscription = None;
            }
            "publish" => {
                let (publishing, offer) = self.peer.pair.offer(&origin).await;
                self.peer.publishing = Some(publishing);
                self.peer.offer = Some(offer);
                self.peer.state = PeerState::Offered;
            }
            "peerAcceptsPublish" => {
                self.peer.state = PeerState::Active;
                self.peer.registering = true;
            }
            "peerRefusesPublish" => self.peer.refuse().await,
            "registerPublish" => self.peer.register().await,
            "withdrawPublish" => self.peer.withdraw(&origin).await,
            "peerUnsubscribes" => self.peer.state = PeerState::Unsubscribing,
            "releasePeer" => {
                let subscription = self.peer.subscription.take().unwrap();
                self.peer.pair.unsubscribe(&origin, &subscription).await;
                self.peer.state = PeerState::Unsubscribed;
            }
            "republish" => {
                self.peer.state = PeerState::Idle;
                self.peer.offer = None;
            }
            other => panic!("unknown action {other}"),
        }
    }

    async fn settle(&mut self) {
        settle().await;
        for (name, subscriber) in &mut self.subscribers {
            subscriber.pair.assert_no_unread_event();
            if !subscriber.pair.publish_dones().is_empty() {
                assert!(
                    matches!(
                        subscriber.state,
                        SubscribeState::Active | SubscribeState::Unsubscribing
                    ),
                    "PUBLISH_DONE for {name} in {:?}",
                    subscriber.state
                );
                subscriber.state = SubscribeState::Done;
            }
        }
        self.peer.pair.assert_no_unread_event();
        if !self.peer.pair.publish_dones().is_empty() {
            assert!(
                matches!(
                    self.peer.state,
                    PeerState::Active | PeerState::Unsubscribing
                ),
                "PUBLISH_DONE for {PUBLISH_PEER} in {:?}",
                self.peer.state
            );
            self.peer.state = PeerState::Done;
            self.peer.subscription = None;
        }
    }

    async fn observed(&self) -> Observed {
        let view = track_view(&self.origin).await;
        let mut names = BTreeMap::new();
        for (name, subscriber) in &self.subscribers {
            names.insert(subscriber.pair.key(), name.to_string());
        }
        names.insert(self.peer.pair.key(), PUBLISH_PEER.to_string());
        let mut outlets = BTreeMap::new();
        for outlet in &view.outlets {
            let publication = match outlet.kind {
                OutletKind::Subscribed { .. } => Publication::Subscribed,
                OutletKind::Published { .. } => Publication::Published,
                OutletKind::Released => Publication::Released,
            };
            let repeated = outlets.insert(names[&outlet.session].clone(), publication);
            assert!(repeated.is_none(), "a second outlet of one session");
        }
        assert_eq!(
            view.publishing,
            self.peer.publishing.is_some(),
            "`publishing` is held exactly while a `publish` awaits PUBLISH_OK"
        );
        Observed {
            registered: view.registered,
            ended: view.ended,
            outlets,
            subscriptions: view
                .subscriptions
                .iter()
                .map(|session| names[session].clone())
                .collect(),
            publishing: view.publishing.then(|| PUBLISH_PEER.to_string()),
            registering: self
                .peer
                .registering
                .then(|| PUBLISH_PEER.to_string())
                .into_iter()
                .collect(),
            subscribers: self
                .subscribers
                .iter()
                .map(|(name, subscriber)| (name.to_string(), subscriber.state))
                .collect(),
            peers: BTreeMap::from([(PUBLISH_PEER.to_string(), self.peer.state)]),
        }
    }
}

impl SubscriberDriver {
    async fn handle_subscribe(&mut self, origin: &OriginalPublisher) {
        let mut subscriber = self.pair.peer.subscriber();
        let subscribing = tokio::spawn(async move {
            subscriber
                .subscribe(NAMESPACE.clone(), TRACK.clone(), SubscribeOption::default())
                .await
        });
        let event = next_event(&self.pair.origin_side).await;
        assert!(
            matches!(event, SessionEvent::Subscribe(_)),
            "expected SUBSCRIBE: {event:?}"
        );
        if let Some(returned) = origin.handle(event).await {
            let SessionEvent::Subscribe(handler) = returned else {
                panic!("`handle` returned another event: {returned:?}");
            };
            // Answered as `client::routes` does.
            handler
                .error(RequestErrorCode::TrackDoesNotExist, "not here".to_string())
                .await
                .unwrap();
        }
        self.state = match within(subscribing).await.unwrap() {
            Ok(subscription) => {
                self.subscription = Some(subscription);
                SubscribeState::Active
            }
            Err(RequestFailure::Rejected {
                code: RequestErrorCode::TrackDoesNotExist,
                ..
            }) => SubscribeState::Rejected,
            Err(RequestFailure::Rejected {
                code: RequestErrorCode::NotSupported,
                ..
            }) => SubscribeState::NotSupported,
            Err(failure) => panic!("SUBSCRIBE failed: {failure:?}"),
        };
    }
}

impl PeerDriver {
    async fn refuse(&mut self) {
        let offer = self.offer.take().unwrap();
        offer
            .error(RequestErrorCode::InternalError, "refused".to_string())
            .await
            .unwrap();
        let published = within(self.publishing.take().unwrap()).await;
        assert!(
            matches!(published, Err(PublishTrackError::Request { .. })),
            "{published:?}"
        );
        self.state = PeerState::Refused;
    }

    async fn register(&mut self) {
        let offer = self.offer.take().unwrap();
        self.subscription = Some(accept(&offer).await);
        within(self.publishing.take().unwrap()).await.unwrap();
        self.registering = false;
    }

    async fn withdraw(&mut self, origin: &OriginalPublisher) {
        origin.withdraw_publish(&NAMESPACE, &TRACK).await;
        let published = within(self.publishing.take().unwrap()).await;
        assert!(
            matches!(published, Err(PublishTrackError::Other(_))),
            "{published:?}"
        );
        let offer = self.offer.take().unwrap();
        accept(&offer).await;
        let SessionEvent::PublishDone(done) = next_event(&self.pair.peer).await else {
            panic!("expected PUBLISH_DONE");
        };
        assert_eq!(done.request_id(), offer.request_id);
        self.state = PeerState::Done;
        self.registering = false;
    }
}

async fn accept(offer: &PublishHandler) -> Subscription {
    let subscription = offer
        .ok(128, FilterType::LargestObject, true)
        .await
        .unwrap();
    offer.accept_data_receiver().await;
    subscription
}

fn name(value: &Value) -> String {
    value.as_str().unwrap().to_string()
}

fn names(value: &Value) -> BTreeSet<String> {
    set(value).iter().map(name).collect()
}

fn publication(value: &Value) -> Publication {
    match tag(value) {
        "Subscribed" => Publication::Subscribed,
        "Published" => Publication::Published,
        "Released" => Publication::Released,
        other => panic!("unknown Publication {other}"),
    }
}

fn subscribe_state(value: &Value) -> SubscribeState {
    match tag(value) {
        "SIdle" => SubscribeState::Idle,
        "SSent" => SubscribeState::Sent,
        "SChecked" => SubscribeState::Checked,
        "SActive" => SubscribeState::Active,
        "SUnsubscribing" => SubscribeState::Unsubscribing,
        "SUnsubscribed" => SubscribeState::Unsubscribed,
        "SDone" => SubscribeState::Done,
        "SRejected" => SubscribeState::Rejected,
        "SNotSupported" => SubscribeState::NotSupported,
        other => panic!("unknown SubscribeState {other}"),
    }
}

fn peer_state(value: &Value) -> PeerState {
    match tag(value) {
        "PIdle" => PeerState::Idle,
        "POffered" => PeerState::Offered,
        "PActive" => PeerState::Active,
        "PUnsubscribing" => PeerState::Unsubscribing,
        "PUnsubscribed" => PeerState::Unsubscribed,
        "PDone" => PeerState::Done,
        "PRefused" => PeerState::Refused,
        other => panic!("unknown PeerState {other}"),
    }
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    let publishing = name(&s["publishing"]);
    ModelState {
        action: action(state).to_string(),
        actor: nondet(state, "r").or_else(|| nondet(state, "p")).map(name),
        observed: Observed {
            registered: boolean(&s["registered"]),
            ended: boolean(&s["ended"]),
            outlets: map(&s["outlets"])
                .map(|(key, value)| (name(key), publication(value)))
                .collect(),
            subscriptions: names(&s["subscriptions"]),
            publishing: (!publishing.is_empty()).then_some(publishing),
            registering: names(&s["registering"]),
            subscribers: map(&s["subscribers"])
                .map(|(key, value)| (name(key), subscribe_state(value)))
                .collect(),
            peers: map(&s["peers"])
                .map(|(key, value)| (name(key), peer_state(value)))
                .collect(),
        },
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new().await;
    assert_eq!(
        driver.observed().await,
        states[0].observed,
        "the initial state"
    );
    for (index, state) in states.iter().enumerate().skip(1) {
        eprintln!(
            "{} step {index}: {} {:?}",
            trace.path.display(),
            state.action,
            state.actor
        );
        driver.step(state).await;
        driver.settle().await;
        assert_eq!(driver.observed().await, state.observed);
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
