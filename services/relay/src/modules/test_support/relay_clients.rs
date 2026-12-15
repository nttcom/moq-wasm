use moqt::{
    Session, SessionEvent, Subscription,
    fetch::{Fetch, FetchOption},
    namespace::NamespaceInterest,
    object::Object,
    publish::{OriginalPublisher, Retention},
    subscribe::SubscribeOption,
};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::modules::domain::track_key::TrackName;
use crate::modules::test_support::ns;
use crate::modules::{
    auth::test_support::{RunningRelay, connect_client},
    test_support::within,
};

pub(crate) const NAMESPACE: &str = "APP/room";
pub(crate) const TRACK: &str = "video";
pub(crate) async fn next_event(session: &Session) -> SessionEvent {
    within(session.receive_event()).await.unwrap()
}

pub(crate) async fn subscribe_namespace(session: &Session, prefix: &str) {
    within(
        session
            .subscriber()
            .subscribe_namespace(ns(prefix), NamespaceInterest::NamespacesAndTracks),
    )
    .await
    .unwrap();
}

pub(crate) async fn publish_namespace(session: &Session, namespace: &str) {
    within(session.publisher().publish_namespace(ns(namespace)))
        .await
        .unwrap();
}

pub(crate) async fn subscribe_track(session: &Session, option: SubscribeOption) -> Subscription {
    let mut subscriber = session.subscriber();
    within(subscriber.subscribe(ns(NAMESPACE), TrackName::from(TRACK), option))
        .await
        .unwrap()
}

/// The objects of `subscription`'s current group, read the way an MSF catalog
/// subscriber does: a Joining FETCH with offset 0 (draft-ietf-moq-msf-02 §5).
pub(crate) async fn fetch_current_group(
    session: &Session,
    subscription: &Subscription,
) -> Vec<Object> {
    let mut subscriber = session.subscriber();
    let handle = within(subscriber.fetch_relative_joining(subscription, 0, FetchOption::default()))
        .await
        .unwrap();
    let mut receiver = within(subscriber.accept_fetch_receiver(&handle))
        .await
        .unwrap();
    let mut objects = Vec::new();
    while let Fetch::Object(object) = within(receiver.receive()).await.unwrap() {
        objects.push(object);
    }
    objects
}

/// A client that announces `NAMESPACE` and serves `TRACK` from `origin`,
/// reporting the Request ID of every UNSUBSCRIBE the relay sends it.
pub(crate) struct TrackPublisher {
    pub(crate) origin: OriginalPublisher,
    unsubscribe_receiver: mpsc::UnboundedReceiver<u64>,
    events: JoinHandle<()>,
}

impl TrackPublisher {
    pub(crate) async fn run(relay: &RunningRelay) -> Self {
        Self::serve(relay, OriginalPublisher::default()).await
    }

    /// Serves `origin`, whose `TRACK` may already hold objects.
    pub(crate) async fn serve(relay: &RunningRelay, origin: OriginalPublisher) -> Self {
        let session = connect_client(relay).await;
        origin
            .ensure_track(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        publish_namespace(&session, NAMESPACE).await;
        let (unsubscribe_sender, unsubscribe_receiver) = mpsc::unbounded_channel();
        let serving = origin.clone();
        let events = tokio::spawn(async move {
            while let Ok(event) = session.receive_event().await {
                if let SessionEvent::Unsubscribe(handler) = &event {
                    let _ = unsubscribe_sender.send(handler.subscribe_id());
                }
                serving.handle(event).await;
            }
        });
        Self {
            origin,
            unsubscribe_receiver,
            events,
        }
    }

    pub(crate) async fn next_unsubscribe(&mut self) -> Option<u64> {
        within(self.unsubscribe_receiver.recv()).await
    }
}

impl Drop for TrackPublisher {
    fn drop(&mut self) {
        self.events.abort();
    }
}
