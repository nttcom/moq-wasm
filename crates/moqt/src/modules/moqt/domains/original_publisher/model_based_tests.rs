use std::{
    pin::Pin,
    sync::{Arc, LazyLock},
    time::Duration,
};

use futures::FutureExt;
use serde::{Deserialize, Deserializer};

use super::{
    Lifecycle, OriginalPublisher, OutletState, PublishTrackError, Retention, SessionKey,
    TrackDemand, track_key,
};
use crate::{
    Session, SessionEvent, Subscription, TrackName, TrackNamespace,
    modules::test_support::{in_memory_draft18_sessions, next_event, send_without_waiting, settle},
    publish::PublishHandler,
};

mod origin;
mod origin_sessions;

static NAMESPACE: LazyLock<TrackNamespace> = LazyLock::new(|| TrackNamespace::from(["ns"]));
static TRACK: LazyLock<TrackName> = LazyLock::new(|| TrackName::from("track"));
const RETENTION: Retention = Retention::For(Duration::from_secs(60));

type Publishing = Pin<Box<dyn Future<Output = Result<(), PublishTrackError>>>>;

/// The model writes "none" as an empty string.
fn non_empty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(|name| (!name.is_empty()).then_some(name))
}

struct SessionPair {
    origin_side: Arc<Session>,
    peer: Session,
}

impl SessionPair {
    async fn new() -> Self {
        let (origin_side, peer) = in_memory_draft18_sessions().await;
        Self {
            origin_side: Arc::new(origin_side),
            peer,
        }
    }

    fn key(&self) -> SessionKey {
        self.origin_side.context().id
    }

    /// Starts `publish` on this session and stops it at its PUBLISH_OK await,
    /// once the PUBLISH reached the peer.
    async fn offer(&self, origin: &OriginalPublisher) -> (Publishing, PublishHandler) {
        let origin = origin.clone();
        let session = self.origin_side.clone();
        let mut publishing: Publishing =
            Box::pin(async move { origin.publish(&session, &NAMESPACE, &TRACK).await });
        let SessionEvent::Publish(handler) =
            send_without_waiting(&mut publishing, &self.peer).await
        else {
            panic!("expected PUBLISH from the origin");
        };
        (publishing, handler)
    }

    async fn unsubscribe(&self, origin: &OriginalPublisher, subscription: &Subscription) {
        self.peer
            .subscriber()
            .unsubscribe(subscription)
            .await
            .unwrap();
        let event = next_event(&self.origin_side).await;
        assert!(
            matches!(event, SessionEvent::Unsubscribe(_)),
            "expected UNSUBSCRIBE: {event:?}"
        );
        assert!(
            origin.handle(event).await.is_none(),
            "the origin releases a subscription it serves"
        );
    }

    fn publish_dones(&self) -> Vec<u64> {
        let mut done = Vec::new();
        while let Some(event) = self.peer.receive_event().now_or_never() {
            match event.unwrap() {
                SessionEvent::PublishDone(handler) => done.push(handler.request_id()),
                event => panic!("unexpected event at the peer: {event:?}"),
            }
        }
        done
    }

    fn assert_no_unread_event(&self) {
        if let Some(event) = self.origin_side.receive_event().now_or_never() {
            panic!("unexpected event at the origin: {event:?}");
        }
    }
}

async fn ensure_track(origin: &OriginalPublisher) {
    origin
        .ensure_track(&NAMESPACE, &TRACK, 0, RETENTION)
        .await
        .unwrap();
}

#[derive(Clone, Copy)]
enum OutletKind {
    Subscribed { forward: bool },
    Published { forward: bool },
    Released,
}

struct OutletView {
    session: SessionKey,
    kind: OutletKind,
}

struct TrackView {
    registered: bool,
    ended: bool,
    outlets: Vec<OutletView>,
    subscriptions: Vec<SessionKey>,
    publishing: bool,
    demand: Option<bool>,
}

async fn track_view(origin: &OriginalPublisher) -> TrackView {
    let publishing = origin.publishing.try_lock().is_err();
    let state = origin.state.lock().await;
    let key = track_key(&NAMESPACE, &TRACK);
    let subscriptions = state
        .subscriptions
        .iter()
        .filter(|(_, track)| **track == key)
        .map(|((session, _), _)| *session)
        .collect();
    let Some(track) = state.tracks.get(&key) else {
        return TrackView {
            registered: false,
            ended: false,
            outlets: Vec::new(),
            subscriptions,
            publishing,
            demand: None,
        };
    };
    let outlets = track
        .outlets
        .iter()
        .map(|outlet| OutletView {
            session: outlet.request.0,
            kind: match &outlet.state {
                OutletState::Serving(serving) => match serving.subscription {
                    Subscription::SubscriberInitiated(_) => OutletKind::Subscribed {
                        forward: serving.forward,
                    },
                    Subscription::PublisherInitiated(_) => OutletKind::Published {
                        forward: serving.forward,
                    },
                },
                OutletState::Released { .. } => OutletKind::Released,
            },
        })
        .collect();
    TrackView {
        registered: true,
        ended: track.lifecycle == Lifecycle::Ended,
        outlets,
        subscriptions,
        publishing,
        demand: track.demand.as_ref().map(|demand| demand.reported.wanted),
    }
}
