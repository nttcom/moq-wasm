use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use moqt::{
    Session, SessionEvent, Subscriber, Subscription,
    fetch::{Fetch, FetchHandle, FetchOption},
    namespace::NamespaceInterest,
    object::{Location, Object},
    publish::{OriginalPublisher, Retention, TrackDemand},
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
    fetched_objects(&mut subscriber, handle).await
}

/// The objects of a standalone FETCH of `[start, end]`.
pub(crate) async fn fetch_range(session: &Session, start: Location, end: Location) -> Vec<Object> {
    let mut subscriber = session.subscriber();
    let handle = within(subscriber.fetch(
        ns(NAMESPACE),
        TrackName::from(TRACK),
        start,
        end,
        FetchOption::default(),
    ))
    .await
    .unwrap();
    fetched_objects(&mut subscriber, handle).await
}

async fn fetched_objects(subscriber: &mut Subscriber, handle: FetchHandle) -> Vec<Object> {
    let mut receiver = within(subscriber.accept_fetch_receiver(&handle))
        .await
        .unwrap();
    let mut objects = Vec::new();
    while let Fetch::Object(object) = within(receiver.receive()).await.unwrap() {
        objects.push(object);
    }
    objects
}

pub(crate) struct TrackPublisher {
    pub(crate) origin: OriginalPublisher,
    demand_receiver: mpsc::UnboundedReceiver<TrackDemand>,
    unsubscribe_receiver: mpsc::UnboundedReceiver<u64>,
    fetches: Arc<AtomicUsize>,
    events: JoinHandle<()>,
}

impl TrackPublisher {
    pub(crate) async fn run(relay: &RunningRelay) -> Self {
        Self::serve(relay, OriginalPublisher::default()).await
    }

    /// A publisher that serves a FETCH every object it wrote.
    pub(crate) async fn retaining_every_object(relay: &RunningRelay) -> Self {
        let retention = Retention::For(Duration::from_secs(3600));
        Self::serve_retaining(relay, OriginalPublisher::default(), retention).await
    }

    pub(crate) async fn serve(relay: &RunningRelay, origin: OriginalPublisher) -> Self {
        Self::serve_retaining(relay, origin, Retention::NewestOnly).await
    }

    /// A publisher that PUBLISHes the track in Forward State 0 and sends it
    /// only while the relay asks for it, serving a FETCH every object it wrote.
    pub(crate) async fn on_demand(session: Session) -> Self {
        Self::on_demand_holding(session, &[]).await
    }

    /// An `on_demand` publisher that wrote `payloads` as one group each before
    /// its PUBLISH.
    pub(crate) async fn on_demand_holding(session: Session, payloads: &[&'static str]) -> Self {
        let origin = OriginalPublisher::default();
        let retention = Retention::For(Duration::from_secs(3600));
        let (namespace, track) = (ns(NAMESPACE), TrackName::from(TRACK));
        origin
            .ensure_track(&namespace, &track, 0, retention)
            .await
            .unwrap();
        for payload in payloads {
            origin
                .write_group(&namespace, &track, Bytes::from_static(payload.as_bytes()))
                .await
                .unwrap();
        }
        let (demand_sender, demand_receiver) = mpsc::unbounded_channel();
        origin
            .publish_on_demand(&namespace, &track, demand_sender)
            .await
            .unwrap();
        let session = Arc::new(session);
        within(origin.publish(&session, &namespace, &track))
            .await
            .unwrap();
        Self::handle_events(session, origin, demand_receiver)
    }

    pub(crate) async fn serve_retaining(
        relay: &RunningRelay,
        origin: OriginalPublisher,
        retention: Retention,
    ) -> Self {
        let session = connect_client(relay).await;
        origin
            .ensure_track(&ns(NAMESPACE), &TrackName::from(TRACK), 0, retention)
            .await
            .unwrap();
        publish_namespace(&session, NAMESPACE).await;
        let (_, demand_receiver) = mpsc::unbounded_channel();
        Self::handle_events(Arc::new(session), origin, demand_receiver)
    }

    fn handle_events(
        session: Arc<Session>,
        origin: OriginalPublisher,
        demand_receiver: mpsc::UnboundedReceiver<TrackDemand>,
    ) -> Self {
        let (unsubscribe_sender, unsubscribe_receiver) = mpsc::unbounded_channel();
        let serving = origin.clone();
        let fetches = Arc::new(AtomicUsize::new(0));
        let received_fetches = fetches.clone();
        let events = tokio::spawn(async move {
            while let Ok(event) = session.receive_event().await {
                if let SessionEvent::Unsubscribe(handler) = &event {
                    let _ = unsubscribe_sender.send(handler.subscribe_id());
                }
                if matches!(event, SessionEvent::Fetch(_)) {
                    received_fetches.fetch_add(1, Ordering::SeqCst);
                }
                serving.handle(event).await;
            }
        });
        Self {
            origin,
            demand_receiver,
            unsubscribe_receiver,
            fetches,
            events,
        }
    }

    /// The FETCHes received so far, each counted before it is answered.
    pub(crate) fn fetches_received(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }

    /// Waits until the relay asks an on-demand publisher for the track, or
    /// stops asking.
    pub(crate) async fn demand(&mut self, wanted: bool) {
        within(async {
            while self
                .demand_receiver
                .recv()
                .await
                .expect("demand reports")
                .wanted
                != wanted
            {}
        })
        .await;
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
