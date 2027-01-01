use std::collections::BTreeMap;

use quint_replay::{Step, replay_all};
use serde::{Deserialize, Deserializer};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver},
    task::JoinHandle,
};

use super::{
    NAMESPACE, OriginalPublisher, OutletKind, PublishTrackError, Publishing, SessionPair, TRACK,
    TrackDemand, ensure_track, non_empty, settle, track_view,
};
use crate::{
    RequestErrorCode, RequestFailure, SessionEvent, Subscription,
    modules::test_support::{next_event, within},
    publish::PublishHandler,
    subscribe::{FilterType, SubscribeOption},
};

/// `SESSIONS` of `origin_sessions_replay`.
const SESSIONS: [&str; 2] = ["a", "b"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Outlet {
    #[serde(rename = "NoOutlet")]
    None,
    Serving(bool),
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum SubscribeState {
    #[serde(rename = "SIdle")]
    Idle,
    #[serde(rename = "SSent")]
    Sent(bool),
    #[serde(rename = "SReceived")]
    Received(bool),
    #[serde(rename = "SActive")]
    Active,
    #[serde(rename = "SUnsubscribing")]
    Unsubscribing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum PublishState {
    #[serde(rename = "PIdle")]
    Idle,
    #[serde(rename = "POffered")]
    Offered,
    #[serde(rename = "PAccepted")]
    Accepted(bool),
    #[serde(rename = "PActive")]
    Active,
    #[serde(rename = "PUnsubscribing")]
    Unsubscribing,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observed {
    ended: bool,
    sub_outlets: BTreeMap<String, Outlet>,
    pub_outlets: BTreeMap<String, Outlet>,
    #[serde(deserialize_with = "non_empty")]
    publishing: Option<String>,
    #[serde(deserialize_with = "demand")]
    demand: Option<bool>,
    subscribes: BTreeMap<String, SubscribeState>,
    publishes: BTreeMap<String, PublishState>,
}

type Subscribing = JoinHandle<Result<Subscription, RequestFailure>>;

struct SessionDriver {
    pair: SessionPair,
    subscribe: SubscribeState,
    subscribing: Option<Subscribing>,
    /// The SUBSCRIBE the connection admitted, for `handle`.
    received: Option<SessionEvent>,
    subscribed: Option<Subscription>,
    publish: PublishState,
    publishing: Option<Publishing>,
    offer: Option<PublishHandler>,
    published: Option<Subscription>,
}

struct Driver {
    origin: OriginalPublisher,
    sessions: BTreeMap<&'static str, SessionDriver>,
    demand_receiver: Option<UnboundedReceiver<TrackDemand>>,
    /// The last `TrackDemand.wanted` the producer received.
    told: Option<bool>,
}

impl quint_replay::Driver for Driver {
    type State = Observed;

    async fn new(_index: usize, _steps: &[Step<Observed>]) -> Self {
        let origin = OriginalPublisher::default();
        ensure_track(&origin).await;
        let mut sessions = BTreeMap::new();
        for name in SESSIONS {
            sessions.insert(
                name,
                SessionDriver {
                    pair: SessionPair::new().await,
                    subscribe: SubscribeState::Idle,
                    subscribing: None,
                    received: None,
                    subscribed: None,
                    publish: PublishState::Idle,
                    publishing: None,
                    offer: None,
                    published: None,
                },
            );
        }
        Self {
            origin,
            sessions,
            demand_receiver: None,
            told: None,
        }
    }

    async fn step(&mut self, _before: &Observed, step: &Step<Observed>) {
        let origin = self.origin.clone();
        let forward = || step.pick::<bool>("forward");
        let session = step.try_pick::<String>("x").map(|name| {
            self.sessions
                .get_mut(name.as_str())
                .unwrap_or_else(|| panic!("no session {name}"))
        });
        match (step.action.as_str(), session) {
            ("ensureTrack", None) => ensure_track(&origin).await,
            ("publishOnDemand", None) => {
                let (demand_sender, demand_receiver) = mpsc::unbounded_channel();
                origin
                    .publish_on_demand(&NAMESPACE, &TRACK, demand_sender)
                    .await
                    .unwrap();
                self.demand_receiver = Some(demand_receiver);
            }
            ("endTrack", None) => origin.end_track(&NAMESPACE, &TRACK).await.unwrap(),
            ("sendSubscribe", Some(session)) => session.subscribe = SubscribeState::Sent(forward()),
            ("receiveSubscribe", Some(session)) => session.receive_subscribe().await,
            ("handleSubscribe", Some(session)) => session.handle_subscribe(&origin).await,
            ("updateSubscribe", Some(session)) => {
                let subscription = session.subscribed.as_ref().unwrap();
                update(&origin, &session.pair, subscription, forward()).await;
            }
            ("sendUnsubscribe", Some(session)) => session.subscribe = SubscribeState::Unsubscribing,
            ("releaseSubscribe", Some(session)) => {
                let subscription = session.subscribed.take().unwrap();
                session.pair.unsubscribe(&origin, &subscription).await;
                session.subscribe = SubscribeState::Idle;
            }
            ("publish", Some(session)) => {
                let (publishing, offer) = session.pair.offer(&origin).await;
                session.publishing = Some(publishing);
                session.offer = Some(offer);
                session.publish = PublishState::Offered;
            }
            ("peerAcceptsPublish", Some(session)) => {
                let offer = session.offer.take().unwrap();
                let subscription = offer
                    .ok(128, FilterType::LargestObject, forward())
                    .await
                    .unwrap();
                offer.accept_data_receiver().await;
                session.published = Some(subscription);
                session.publish = PublishState::Accepted(forward());
            }
            ("peerRefusesPublish", Some(session)) => {
                let offer = session.offer.take().unwrap();
                offer
                    .error(RequestErrorCode::InternalError, "refused".to_string())
                    .await
                    .unwrap();
                let published = within(session.publishing.take().unwrap()).await;
                assert!(
                    matches!(published, Err(PublishTrackError::Request { .. })),
                    "{published:?}"
                );
                session.publish = PublishState::Idle;
            }
            ("registerPublish", Some(session)) => {
                within(session.publishing.take().unwrap()).await.unwrap();
                session.publish = PublishState::Active;
            }
            ("updatePublish", Some(session)) => {
                let subscription = session.published.as_ref().unwrap();
                update(&origin, &session.pair, subscription, forward()).await;
            }
            ("peerUnsubscribesPublish", Some(session)) => {
                session.publish = PublishState::Unsubscribing;
            }
            ("releasePublish", Some(session)) => {
                let subscription = session.published.take().unwrap();
                session.pair.unsubscribe(&origin, &subscription).await;
                session.publish = PublishState::Idle;
            }
            (other, _) => panic!("unknown action {other}"),
        }
        self.settle().await;
    }

    async fn check(&mut self, model: &Observed) {
        assert_eq!(self.observed().await, *model);
    }
}

impl Driver {
    async fn settle(&mut self) {
        settle().await;
        for (name, session) in &mut self.sessions {
            session.pair.assert_no_unread_event();
            for request_id in session.pair.publish_dones() {
                if session.subscribed.as_ref().map(Subscription::request_id) == Some(request_id) {
                    session.subscribed = None;
                    session.subscribe = SubscribeState::Idle;
                } else if session.published.as_ref().map(Subscription::request_id)
                    == Some(request_id)
                {
                    session.published = None;
                    session.publish = PublishState::Idle;
                } else {
                    panic!("PUBLISH_DONE of request {request_id} unknown to {name}");
                }
            }
        }
        if let Some(demand_receiver) = &mut self.demand_receiver {
            while let Ok(demand) = demand_receiver.try_recv() {
                assert_eq!(demand.track_name, *TRACK);
                self.told = Some(demand.wanted);
            }
        }
    }

    async fn observed(&self) -> Observed {
        let view = track_view(&self.origin).await;
        assert!(view.registered, "the track stays registered");
        if let Some(wanted) = view.demand {
            assert_eq!(self.told, Some(wanted), "the producer was told the demand");
        }
        let mut sub_outlets: BTreeMap<String, Outlet> = SESSIONS
            .iter()
            .map(|name| (name.to_string(), Outlet::None))
            .collect();
        let mut pub_outlets = sub_outlets.clone();
        for outlet in &view.outlets {
            let name = self
                .sessions
                .iter()
                .find(|(_, session)| session.pair.key() == outlet.session)
                .map(|(name, _)| name.to_string())
                .unwrap();
            let (outlets, state) = match outlet.kind {
                OutletKind::Subscribed { forward } => (&mut sub_outlets, Outlet::Serving(forward)),
                OutletKind::Published { forward } => (&mut pub_outlets, Outlet::Serving(forward)),
                OutletKind::Released => (&mut pub_outlets, Outlet::Released),
            };
            let previous = outlets.insert(name, state);
            assert_eq!(previous, Some(Outlet::None), "a second outlet of one kind");
        }
        let publishing: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, session)| session.publishing.is_some())
            .map(|(name, _)| name.to_string())
            .collect();
        assert!(publishing.len() <= 1, "two `publish` await PUBLISH_OK");
        assert_eq!(
            view.publishing,
            !publishing.is_empty(),
            "`publishing` is held exactly while a `publish` awaits PUBLISH_OK"
        );
        Observed {
            ended: view.ended,
            sub_outlets,
            pub_outlets,
            publishing: publishing.into_iter().next(),
            demand: view.demand,
            subscribes: self
                .sessions
                .iter()
                .map(|(name, session)| (name.to_string(), session.subscribe))
                .collect(),
            publishes: self
                .sessions
                .iter()
                .map(|(name, session)| (name.to_string(), session.publish))
                .collect(),
        }
    }
}

impl SessionDriver {
    async fn receive_subscribe(&mut self) {
        let SubscribeState::Sent(forward) = self.subscribe else {
            panic!("no SUBSCRIBE sent");
        };
        // The model leaves out the peer's own record of the track.
        self.pair
            .peer
            .context()
            .connection()
            .control
            .forget_track_subscriptions();
        let mut subscriber = self.pair.peer.subscriber();
        let option = SubscribeOption {
            forward,
            ..SubscribeOption::default()
        };
        let mut subscribing = tokio::spawn(async move {
            subscriber
                .subscribe(NAMESPACE.clone(), TRACK.clone(), option)
                .await
        });
        let origin_side = self.pair.origin_side.clone();
        within(async {
            tokio::select! {
                refused = &mut subscribing => {
                    let refused = refused.unwrap();
                    assert!(
                        matches!(
                            refused,
                            Err(RequestFailure::Rejected {
                                code: RequestErrorCode::DuplicateSubscription,
                                ..
                            })
                        ),
                        "{refused:?}"
                    );
                    self.subscribe = SubscribeState::Idle;
                }
                event = origin_side.receive_event() => {
                    let event = event.unwrap();
                    assert!(
                        matches!(event, SessionEvent::Subscribe(_)),
                        "expected SUBSCRIBE: {event:?}"
                    );
                    self.received = Some(event);
                    self.subscribe = SubscribeState::Received(forward);
                }
            }
        })
        .await;
        if self.subscribe != SubscribeState::Idle {
            self.subscribing = Some(subscribing);
        }
    }

    async fn handle_subscribe(&mut self, origin: &OriginalPublisher) {
        let event = self.received.take().unwrap();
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
        self.subscribe = match within(self.subscribing.take().unwrap()).await.unwrap() {
            Ok(subscription) => {
                self.subscribed = Some(subscription);
                SubscribeState::Active
            }
            Err(RequestFailure::Rejected {
                code: RequestErrorCode::TrackDoesNotExist,
                ..
            }) => SubscribeState::Idle,
            Err(failure) => panic!("SUBSCRIBE failed: {failure:?}"),
        };
    }
}

async fn update(
    origin: &OriginalPublisher,
    pair: &SessionPair,
    subscription: &Subscription,
    forward: bool,
) {
    let subscriber = pair.peer.subscriber();
    let (updated, ()) = within(async {
        tokio::join!(subscriber.update_forward(subscription, forward), async {
            let event = next_event(&pair.origin_side).await;
            assert!(
                matches!(event, SessionEvent::SubscribeUpdate(_)),
                "expected an update: {event:?}"
            );
            assert!(matches!(
                origin.handle(event).await,
                Some(SessionEvent::SubscribeUpdate(_))
            ));
        })
    })
    .await;
    updated.unwrap();
}

fn demand<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    #[derive(Deserialize)]
    #[serde(tag = "tag", content = "value")]
    enum Demand {
        NoDemand,
        Reported(bool),
    }
    Ok(match Demand::deserialize(deserializer)? {
        Demand::NoDemand => None,
        Demand::Reported(wanted) => Some(wanted),
    })
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
