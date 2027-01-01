use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::{Semaphore, watch};
use tracing::Instrument;

use crate::modules::extensions::mutex::lock_ignoring_poison;
use crate::modules::moqt::domains::namespace_watchers::NamespaceWatchers;
#[cfg(test)]
use std::sync::atomic::AtomicBool;

#[cfg(test)]
use crate::modules::test_support::{
    follow_steps::{FollowStep, FollowSteps},
    route_steps::{RouteStep, RouteSteps},
};
use crate::{
    RequestErrorCode, Session, SessionEvent, TrackName, TrackNamespace,
    modules::{
        client::event_handler::{EventHandler, HandlerId},
        executor,
        telemetry::join_trace,
    },
    publish::OriginalPublisher,
};

type TrackKey = (TrackNamespace, TrackName);

pub(super) struct Unsubscribing {
    routes: Arc<Routes>,
    prefix: TrackNamespace,
}

impl Drop for Unsubscribing {
    fn drop(&mut self) {
        self.routes.unsubscribing.send_modify(|prefixes| {
            if let Some(index) = prefixes.iter().position(|prefix| *prefix == self.prefix) {
                prefixes.swap_remove(index);
            }
        });
    }
}

#[derive(Default)]
pub(super) struct Routes {
    pub(super) origin: OriginalPublisher,
    handlers: Mutex<Vec<(HandlerId, Arc<dyn EventHandler>)>>,
    next_handler_id: AtomicU64,
    pub(super) watchers: NamespaceWatchers,
    subscriber_watchers: Mutex<HashMap<TrackKey, Arc<Semaphore>>>,
    ended_sender: watch::Sender<bool>,
    unsubscribing: watch::Sender<Vec<TrackNamespace>>,
    #[cfg(test)]
    pub(super) steps: Arc<FollowSteps>,
    #[cfg(test)]
    pub(super) route_steps: RouteSteps,
    #[cfg(test)]
    route_finished: AtomicBool,
}

impl Routes {
    pub(super) fn add_handler(&self, handler: Arc<dyn EventHandler>) -> HandlerId {
        let id = HandlerId(self.next_handler_id.fetch_add(1, Ordering::Relaxed));
        let mut handlers = lock_ignoring_poison(&self.handlers);
        // `end` sets `ended` while holding this lock, so a registration either
        // joins that clear or is dropped, which ends its watch.
        if *self.ended_sender.borrow() {
            drop(handlers);
            drop(handler);
            return id;
        }
        handlers.push((id, handler));
        id
    }

    pub(super) fn remove_handler(&self, id: HandlerId) {
        lock_ignoring_poison(&self.handlers).retain(|(added, _)| *added != id);
    }

    pub(super) fn watch_subscribers(
        &self,
        namespace: &TrackNamespace,
        track: &TrackName,
    ) -> Arc<Semaphore> {
        let subscribers = Arc::new(Semaphore::new(0));
        let mut watchers = lock_ignoring_poison(&self.subscriber_watchers);
        // `end` sets `ended` while holding this lock, so a registration either
        // joins that drain or is born closed.
        if *self.ended_sender.borrow() {
            subscribers.close();
            return subscribers;
        }
        let replaced =
            watchers.insert((namespace.clone(), track.clone()), Arc::clone(&subscribers));
        drop(watchers);
        if let Some(replaced) = replaced {
            replaced.close();
        }
        subscribers
    }

    pub(super) fn unwatch_subscribers(
        &self,
        namespace: &TrackNamespace,
        track: &TrackName,
        subscribers: &Arc<Semaphore>,
    ) {
        let mut watchers = lock_ignoring_poison(&self.subscriber_watchers);
        let key = (namespace.clone(), track.clone());
        if watchers
            .get(&key)
            .is_some_and(|watched| Arc::ptr_eq(watched, subscribers))
        {
            watchers.remove(&key);
        }
    }

    /// Draft-14 UNSUBSCRIBE_NAMESPACE names only the prefix, so one sent after a
    /// new SUBSCRIBE_NAMESPACE of the same prefix would end the new one.
    fn unsubscribing(self: &Arc<Self>, prefix: TrackNamespace) -> Unsubscribing {
        self.unsubscribing
            .send_modify(|prefixes| prefixes.push(prefix.clone()));
        Unsubscribing {
            routes: self.clone(),
            prefix,
        }
    }

    /// Sends the UNSUBSCRIBE_NAMESPACE of a dropped watch from a spawned
    /// task, or nothing outside a tokio runtime.
    pub(super) fn unsubscribe_dropped(
        self: &Arc<Self>,
        session: Arc<Session>,
        prefix: TrackNamespace,
    ) {
        let unsubscribing = self.unsubscribing(prefix.clone());
        executor::try_spawn("unsubscribe a dropped watch", async move {
            let _unsubscribing = unsubscribing;
            if let Err(error) = session
                .subscriber()
                .unsubscribe_namespace(prefix.clone())
                .await
            {
                tracing::debug!(%error, track_namespace_prefix = %prefix, "UNSUBSCRIBE_NAMESPACE of a dropped watch failed");
            }
        });
    }

    pub(super) async fn wait_unsubscribed(&self, prefix: &TrackNamespace) {
        let _ = self
            .unsubscribing
            .subscribe()
            .wait_for(|prefixes| !prefixes.iter().any(|unsubscribing| unsubscribing == prefix))
            .await;
    }

    pub(super) fn ended(&self) -> watch::Receiver<bool> {
        self.ended_sender.subscribe()
    }

    pub(super) async fn route(&self, session: &Session) {
        loop {
            #[cfg(test)]
            self.route_steps.before(RouteStep::Waiting).await;
            let Ok(event) = session.receive_event().await else {
                break;
            };
            let subscribing = match &event {
                SessionEvent::Subscribe(handler) => Some((
                    (handler.track_namespace.clone(), handler.track_name.clone()),
                    (handler.session_context.id, handler.request_id),
                )),
                _ => None,
            };
            let event = match self.pass_handlers(event).await {
                Some(event) => {
                    #[cfg(test)]
                    self.route_steps.before(RouteStep::BeforeOrigin).await;
                    self.origin.handle(event).await
                }
                None => None,
            };
            let Some(event) = event else {
                if let Some((track, request)) = subscribing
                    && self.origin.is_subscribed(request).await
                {
                    self.notify_subscribed(&track);
                }
                continue;
            };
            #[cfg(test)]
            self.route_steps.before(RouteStep::BeforeWatchers).await;
            let Some(event) = self.watchers.handle(event).await else {
                continue;
            };
            #[cfg(test)]
            self.route_steps.before(RouteStep::BeforeAnswer).await;
            if !self.answer(event).await {
                break;
            }
        }
        #[cfg(test)]
        self.steps.before(FollowStep::EndRoutes).await;
        self.end();
        #[cfg(test)]
        self.route_finished.store(true, Ordering::SeqCst);
    }

    pub(super) fn end(&self) {
        self.watchers.close();
        {
            let mut handlers = lock_ignoring_poison(&self.handlers);
            self.ended_sender.send_replace(true);
            handlers.clear();
        }
        let mut subscribers = lock_ignoring_poison(&self.subscriber_watchers);
        self.ended_sender.send_replace(true);
        for (_, subscribers) in subscribers.drain() {
            subscribers.close();
        }
    }

    async fn pass_handlers(&self, event: SessionEvent) -> Option<SessionEvent> {
        let handlers: Vec<_> = lock_ignoring_poison(&self.handlers)
            .iter()
            .map(|(id, handler)| (*id, handler.clone()))
            .collect();
        #[cfg(test)]
        {
            if !handlers.is_empty() {
                let mut ids = handlers.iter().map(|(id, _)| id.0);
                let first = ids.next().unwrap_or(u64::MAX);
                let second = ids.next().unwrap_or(u64::MAX);
                self.route_steps
                    .before(RouteStep::Snapshot { first, second })
                    .await;
            }
        }
        let mut event = event;
        for (id, handler) in handlers {
            self.before_handler(id).await;
            event = handler.handle(event).await?;
        }
        Some(event)
    }

    #[cfg(test)]
    async fn before_handler(&self, id: HandlerId) {
        self.route_steps
            .before(RouteStep::Handler { id: id.0 })
            .await;
    }

    #[cfg(not(test))]
    async fn before_handler(&self, _id: HandlerId) {}

    async fn answer(&self, event: SessionEvent) -> bool {
        match event {
            SessionEvent::SubscribeNameSpace(handler) => {
                let span = tracing::info_span!(
                    parent: None,
                    "moqt.client.subscribe_namespace",
                    track_namespace_prefix = %handler.track_namespace_prefix,
                );
                join_trace(&span, handler.trace_context());
                async {
                    if let Err(error) = handler.ok().await {
                        tracing::debug!(%error, "failed to acknowledge SUBSCRIBE_NAMESPACE");
                    }
                }
                .instrument(span)
                .await;
            }
            SessionEvent::Subscribe(handler) => {
                let span = tracing::info_span!(
                    parent: None,
                    "moqt.client.subscribe",
                    request_id = handler.request_id(),
                    track_namespace = %handler.track_namespace,
                    track_name = %handler.track_name,
                );
                join_trace(&span, handler.trace_context());
                let reason = format!("{} is not published here", handler.track_name);
                let _ = handler
                    .error(RequestErrorCode::TrackDoesNotExist, reason)
                    .instrument(span)
                    .await;
            }
            SessionEvent::Publish(handler) => {
                let span = tracing::info_span!(
                    parent: None,
                    "moqt.client.publish",
                    request_id = handler.request_id,
                    track_namespace = %handler.track_namespace,
                    track_name = %handler.track_name,
                );
                join_trace(&span, handler.trace_context());
                let _ = handler
                    .error(
                        RequestErrorCode::Uninterested,
                        "this session takes no PUBLISH".to_string(),
                    )
                    .instrument(span)
                    .await;
            }
            SessionEvent::Disconnected() | SessionEvent::ProtocolViolation() => return false,
            event => tracing::debug!(?event, "session event ignored"),
        }
        true
    }

    #[cfg(test)]
    pub(super) fn subscriber_watchers_is_empty(&self) -> bool {
        lock_ignoring_poison(&self.subscriber_watchers).is_empty()
    }

    #[cfg(test)]
    pub(super) fn handler_count(&self) -> usize {
        lock_ignoring_poison(&self.handlers).len()
    }

    #[cfg(test)]
    pub(super) fn handler_ids(&self) -> Vec<u64> {
        lock_ignoring_poison(&self.handlers)
            .iter()
            .map(|(id, _)| id.0)
            .collect()
    }

    #[cfg(test)]
    pub(super) fn route_finished(&self) -> bool {
        self.route_finished.load(Ordering::SeqCst)
    }

    pub(super) fn notify_subscribed(&self, track: &TrackKey) {
        if let Some(subscribers) = lock_ignoring_poison(&self.subscriber_watchers).get(track) {
            subscribers.add_permits(1);
        }
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, sync::atomic::AtomicUsize};

    use futures::FutureExt;
    use tracing::Span;

    use super::*;
    use crate::{
        RequestFailure, Subscription,
        client::{HandlerFuture, PublishTrackOptions, Session as ClientSession},
        modules::{
            moqt::control_plane::control_messages::messages::parameters::trace_context::TEST_TRACEPARENT,
            test_support::{
                capture_telemetry, provide_trace_context, spawn_connected_native_sessions, within,
            },
        },
        publish::{OriginalPublisher, PublishOption},
        set_trace_context_joiner,
        subscribe::SubscribeOption,
    };

    async fn routed_sessions(name: &str) -> (ClientSession, Session) {
        let (client, server) = spawn_connected_native_sessions(name).await;
        (ClientSession::new(client), server)
    }

    async fn subscribe_from(server: &Session, track: &str) -> Result<Subscription, RequestFailure> {
        within(server.subscriber().subscribe(
            TrackNamespace::from(["ns"]),
            TrackName::from(track),
            SubscribeOption::default(),
        ))
        .await
    }

    fn rejection_code<T>(result: Result<T, RequestFailure>) -> Option<RequestErrorCode> {
        match result {
            Err(RequestFailure::Rejected { code, .. }) => Some(code),
            _ => None,
        }
    }

    struct RejectSubscribes;

    impl EventHandler for RejectSubscribes {
        fn handle(&self, event: SessionEvent) -> HandlerFuture<'_> {
            Box::pin(async move {
                let SessionEvent::Subscribe(handler) = event else {
                    return Some(event);
                };
                let _ = handler
                    .error(RequestErrorCode::Unauthorized, "rejected".to_string())
                    .await;
                None
            })
        }
    }

    struct AcceptThroughOrigin(OriginalPublisher);

    impl EventHandler for AcceptThroughOrigin {
        fn handle(&self, event: SessionEvent) -> HandlerFuture<'_> {
            Box::pin(async move {
                let SessionEvent::Subscribe(handler) = event else {
                    return Some(event);
                };
                self.0
                    .accept_subscribe(handler)
                    .await
                    .expect("accept SUBSCRIBE");
                None
            })
        }
    }

    #[derive(Default)]
    struct CountEvents(AtomicUsize);

    impl EventHandler for CountEvents {
        fn handle(&self, event: SessionEvent) -> HandlerFuture<'_> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
                Some(event)
            })
        }
    }

    #[tokio::test]
    async fn a_subscribe_the_origin_answers_reaches_the_track_s_next_subscriber() {
        // Arrange
        let (client, server) = routed_sessions("client-next-subscriber").await;
        let writer = client
            .publish_track(&["ns"], "track", PublishTrackOptions::default())
            .await
            .unwrap();
        let other_track = client
            .publish_track(&["ns"], "other", PublishTrackOptions::default())
            .await
            .unwrap();

        // Act
        subscribe_from(&server, "track").await.unwrap();
        let subscribed = within(writer.next_subscriber()).await;

        // Assert: a writer of another track hears nothing
        assert!(subscribed);
        assert_eq!(other_track.next_subscriber().now_or_never(), None);
    }

    #[tokio::test]
    async fn a_subscribe_a_handler_accepts_through_the_origin_reaches_the_track_s_next_subscriber()
    {
        // Arrange
        let (client, server) = routed_sessions("client-handler-accepts").await;
        let writer = client
            .publish_track(&["ns"], "track", PublishTrackOptions::default())
            .await
            .unwrap();
        let origin = client.original_publisher().clone();
        client.add_handler(Arc::new(AcceptThroughOrigin(origin)));

        // Act
        let subscribed = subscribe_from(&server, "track").await;
        let woken = within(writer.next_subscriber()).await;

        // Assert
        assert!(subscribed.is_ok());
        assert!(woken);
    }

    #[tokio::test]
    async fn a_subscribe_a_handler_rejects_does_not_wake_the_track_s_next_subscriber() {
        // Arrange
        let (client, server) = routed_sessions("client-handler-rejects").await;
        let writer = client
            .publish_track(&["ns"], "track", PublishTrackOptions::default())
            .await
            .unwrap();
        client.add_handler(Arc::new(RejectSubscribes));

        // Act
        let rejected = subscribe_from(&server, "track").await;

        // Assert
        assert_eq!(
            rejection_code(rejected),
            Some(RequestErrorCode::Unauthorized)
        );
        assert_eq!(writer.next_subscriber().now_or_never(), None);
    }

    #[tokio::test]
    async fn a_subscribe_for_a_track_not_published_here_is_rejected_as_track_does_not_exist() {
        // Arrange
        let (_client, server) = routed_sessions("client-reject-subscribe").await;

        // Act
        let subscribed = subscribe_from(&server, "track").await;

        // Assert
        assert_eq!(
            rejection_code(subscribed),
            Some(RequestErrorCode::TrackDoesNotExist)
        );
    }

    #[tokio::test]
    async fn a_handler_takes_a_subscribe_before_the_origin_until_it_is_removed() {
        // Arrange
        let (client, server) = routed_sessions("client-handler-order").await;
        client
            .publish_track(&["ns"], "track", PublishTrackOptions::default())
            .await
            .unwrap();
        let handler = client.add_handler(Arc::new(RejectSubscribes));

        // Act
        let while_added = subscribe_from(&server, "track").await;
        client.remove_handler(handler);
        let after_removal = subscribe_from(&server, "track").await;

        // Assert
        assert_eq!(
            rejection_code(while_added),
            Some(RequestErrorCode::Unauthorized)
        );
        assert!(after_removal.is_ok());
    }

    #[tokio::test]
    async fn an_event_every_handler_returns_reaches_the_origin() {
        // Arrange
        let (client, server) = routed_sessions("client-handler-pass").await;
        client
            .publish_track(&["ns"], "track", PublishTrackOptions::default())
            .await
            .unwrap();
        let first = Arc::new(CountEvents::default());
        let second = Arc::new(CountEvents::default());
        client.add_handler(first.clone());
        client.add_handler(second.clone());

        // Act
        let subscribed = subscribe_from(&server, "track").await;

        // Assert
        assert!(subscribed.is_ok());
        assert_eq!(first.0.load(Ordering::Relaxed), 1);
        assert_eq!(second.0.load(Ordering::Relaxed), 1);
    }

    thread_local! {
        static JOINED: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    }

    fn record_join(span: &Span, traceparent: &str) {
        let name = span.metadata().map_or("", |metadata| metadata.name());
        JOINED.with_borrow_mut(|joined| joined.push((name.to_string(), traceparent.to_string())));
    }

    #[tokio::test]
    async fn a_publish_is_rejected_as_uninterested_in_a_span_that_joins_the_peer_s_trace() {
        // Arrange
        let (_telemetry, _default) = capture_telemetry();
        provide_trace_context();
        set_trace_context_joiner(record_join);
        let (_client, server) = routed_sessions("client-publish-trace").await;

        // Act
        let published = within(server.publisher().publish(
            TrackNamespace::from(["ns"]),
            TrackName::from("track"),
            PublishOption::default(),
        ))
        .await;

        // Assert
        assert_eq!(
            rejection_code(published),
            Some(RequestErrorCode::Uninterested)
        );
        assert_eq!(
            JOINED.with_borrow(Clone::clone),
            [(
                "moqt.client.publish".to_string(),
                TEST_TRACEPARENT.to_string()
            )]
        );
    }
}
