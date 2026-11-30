use std::{sync::Arc, time::Duration};

use tokio::{sync::mpsc, task::JoinHandle, time::Instant};

use crate::modules::{
    control_plane::upstream_publisher_resolver::UpstreamPublisherResolver,
    directory::{InMemoryLocalPubSubDirectory, RendezvousEvent, RendezvousWaiter},
    domain::{session_peer::SessionPeer, track_key::TrackKey},
    session::{handler::subscribe::SubscribeHandler, session_event::SessionEvent},
};

/// A SUBSCRIBE whose hold ended in a publisher appearing or the deadline,
/// handed back to its session's worker to be served or refused there, in
/// order with the session's UNSUBSCRIBE.
pub(crate) struct HeldSubscribe {
    pub(super) handler: Box<dyn SubscribeHandler>,
    /// Still registered, so an UNSUBSCRIBE the worker handles before `resume`
    /// cancels the hold.
    pub(super) waiter: RendezvousWaiter,
    pub(super) publisher_appeared: bool,
}

impl HeldSubscribe {
    pub(crate) fn request_id(&self) -> u64 {
        self.handler.subscribe_id()
    }
}

/// Waits for a publisher of one held SUBSCRIBE (draft-18 §10.2.6) and hands
/// the SUBSCRIBE back to its session's worker as `RendezvousEnded`. A
/// SUBSCRIBE cancelled meanwhile is left unanswered.
pub(super) struct RendezvousTask {
    _join_handle: JoinHandle<()>,
}

impl RendezvousTask {
    /// Register `waiter` in the session's worker before calling, so an
    /// UNSUBSCRIBE the worker handles afterwards finds it.
    pub(super) fn run(
        table: Arc<InMemoryLocalPubSubDirectory>,
        resolver: Arc<UpstreamPublisherResolver>,
        handler: Box<dyn SubscribeHandler>,
        mut waiter: RendezvousWaiter,
        requester: SessionPeer,
        timeout: Duration,
        mailbox_sender: mpsc::UnboundedSender<SessionEvent>,
    ) -> Self {
        let join_handle = tokio::spawn(async move {
            let track_key = TrackKey::new(handler.track_namespace(), handler.track_name());
            let wait = wait_for_publisher(
                &table,
                &resolver,
                &track_key,
                requester,
                timeout,
                &mut waiter,
            )
            .await;
            let publisher_appeared = match wait {
                Wait::PublisherAppeared => true,
                Wait::TimedOut => false,
                Wait::SubscriberGone => {
                    handler.cancelled();
                    return;
                }
            };
            let ended = SessionEvent::RendezvousEnded(HeldSubscribe {
                handler,
                waiter,
                publisher_appeared,
            });
            if let Err(mpsc::error::SendError(SessionEvent::RendezvousEnded(held))) =
                mailbox_sender.send(ended)
            {
                // The session left; nobody awaits an answer.
                held.handler.cancelled();
            }
        });
        Self {
            _join_handle: join_handle,
        }
    }
}

enum Wait {
    PublisherAppeared,
    SubscriberGone,
    TimedOut,
}

/// Waits until the track has a publisher. `waiter` is registered before
/// the first lookup, so a publisher appearing meanwhile wakes it.
///
/// For a client, the namespace is marked watched first, so a publisher on
/// another relay is announced here (PUBLISH_NAMESPACE or PUBLISH) and
/// wakes the waiter; one that appeared before is found by the lookup.
async fn wait_for_publisher(
    table: &InMemoryLocalPubSubDirectory,
    resolver: &UpstreamPublisherResolver,
    track_key: &TrackKey,
    requester: SessionPeer,
    timeout: Duration,
    waiter: &mut RendezvousWaiter,
) -> Wait {
    let deadline = Instant::now() + timeout;
    if requester == SessionPeer::Client {
        resolver
            .watched_namespace_routes
            .watch(&track_key.track_namespace)
            .await;
    }
    loop {
        let publishers = resolver
            .resolve(
                table,
                &track_key.track_namespace,
                &track_key.track_name,
                requester,
            )
            .await;
        if !publishers.is_empty() {
            return Wait::PublisherAppeared;
        }
        tokio::select! {
            event = waiter.next_event() => match event {
                RendezvousEvent::Cancelled => return Wait::SubscriberGone,
                RendezvousEvent::PublisherAppeared => {}
            },
            _ = tokio::time::sleep_until(deadline) => return Wait::TimedOut,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::*;
    use crate::modules::{
        cascading::route_registry::{NoopRelayRouteRegistry, RelayRouteRegistry},
        domain::session_id::SessionId,
        test_support::{
            directory_fixtures::publisher_resolver_on,
            mock_session::MockSubscribeHandler,
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    const SUBSCRIBER_SESSION: SessionId = 2;
    const REQUEST_ID: u64 = 100;

    fn track_key() -> TrackKey {
        TrackKey::new("ns", "track")
    }

    type Deps = (
        Arc<InMemoryLocalPubSubDirectory>,
        Arc<UpstreamPublisherResolver>,
    );

    fn deps() -> Deps {
        deps_on(Arc::new(NoopRelayRouteRegistry))
    }

    fn deps_on(route_registry: Arc<dyn RelayRouteRegistry>) -> Deps {
        (
            Arc::new(InMemoryLocalPubSubDirectory::new()),
            Arc::new(publisher_resolver_on(route_registry)),
        )
    }

    /// Holds a client's SUBSCRIBE of `track_key()` in a task, handing it back
    /// on the returned mailbox.
    fn run_held(
        (table, resolver): Deps,
        handler: MockSubscribeHandler,
        timeout: Duration,
    ) -> (RendezvousTask, mpsc::UnboundedReceiver<SessionEvent>) {
        let waiter = table.register_rendezvous_waiter(
            SUBSCRIBER_SESSION,
            REQUEST_ID,
            track_key(),
            SessionPeer::Client,
        );
        let (mailbox_sender, mailbox_receiver) = mpsc::unbounded_channel();
        let task = RendezvousTask::run(
            table,
            resolver,
            Box::new(handler),
            waiter,
            SessionPeer::Client,
            timeout,
            mailbox_sender,
        );
        (task, mailbox_receiver)
    }

    #[tokio::test(start_paused = true)]
    async fn a_publisher_appearing_ends_the_wait() {
        // Arrange
        let (table, resolver) = deps();
        let publisher = table.clone();
        let waiting = tokio::spawn(async move {
            let mut waiter = table.register_rendezvous_waiter(
                SUBSCRIBER_SESSION,
                REQUEST_ID,
                track_key(),
                SessionPeer::Client,
            );
            wait_for_publisher(
                &table,
                &resolver,
                &track_key(),
                SessionPeer::Client,
                Duration::from_secs(10),
                &mut waiter,
            )
            .await
        });
        tokio::task::yield_now().await;

        // Act
        publisher.register_publish_namespace(
            SUBSCRIBER_SESSION,
            0,
            "ns".to_string(),
            SessionPeer::Client,
        );

        // Assert: the notification ends the wait without waiting out the deadline
        let outcome = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the appearing publisher should end the wait")
            .unwrap();
        assert!(matches!(outcome, Wait::PublisherAppeared));
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_wait_is_announced_to_other_relays_before_it_looks() {
        // Arrange
        let registry = Arc::new(StubRouteRegistry::new(PublisherLookup::NotFound));
        let (table, resolver) = deps_on(registry.clone());
        let mut waiter = table.register_rendezvous_waiter(
            SUBSCRIBER_SESSION,
            REQUEST_ID,
            track_key(),
            SessionPeer::Client,
        );

        // Act
        wait_for_publisher(
            &table,
            &resolver,
            &track_key(),
            SessionPeer::Client,
            Duration::from_millis(200),
            &mut waiter,
        )
        .await;

        // Assert: a publisher relay now sends PUBLISH_NAMESPACE here
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unsubscribed_hold_is_left_unanswered() {
        // Arrange
        let deps = deps();
        let table = deps.0.clone();
        let handler = MockSubscribeHandler::default();
        let cancelled = handler.cancelled.clone();
        let errors = handler.subscribe_errors.clone();
        let (_task, mut mailbox) = run_held(deps, handler, Duration::from_secs(10));
        tokio::task::yield_now().await;

        // Act
        table.cancel_rendezvous_waiter(SUBSCRIBER_SESSION, REQUEST_ID);
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Assert: no answer goes to a SUBSCRIBE its subscriber cancelled
        assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(errors.lock().unwrap().is_empty());
        assert!(mailbox.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ended_hold_is_handed_back_to_the_session_still_registered() {
        // Arrange
        let deps = deps();
        let table = deps.0.clone();
        let (_task, mut mailbox) = run_held(
            deps,
            MockSubscribeHandler::default(),
            Duration::from_millis(200),
        );

        // Act
        let ended = mailbox.recv().await;

        // Assert: the worker answers it, and an UNSUBSCRIBE it handles first
        // still finds the hold
        let Some(SessionEvent::RendezvousEnded(mut held)) = ended else {
            panic!("expected the hold to be handed back");
        };
        assert!(!held.publisher_appeared);
        assert!(table.cancel_rendezvous_waiter(SUBSCRIBER_SESSION, REQUEST_ID));
        assert!(held.waiter.is_cancelled());
    }
}
