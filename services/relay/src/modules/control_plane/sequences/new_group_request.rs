use super::subscribe::largest_known;
use crate::modules::{
    control_plane::{
        control_message_forwarder::ControlMessageForwarder, relay_context::RelayContext,
    },
    domain::{session_id::SessionId, track_key::TrackKey},
    session::session_queues::LatestJob,
};

pub(crate) struct NewGroupRequest;

impl NewGroupRequest {
    /// Passes a subscriber's NEW_GROUP_REQUEST for a track with an
    /// established upstream subscription to its publishers, in a
    /// REQUEST_UPDATE (draft-18 §10.2.13). Nothing is sent for a track
    /// without dynamic groups, nor for a request the track's
    /// `NewGroupRequestGate` does not admit. One job waits per publisher and
    /// track, and it sends the last request admitted when its turn comes.
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        track_key: &TrackKey,
        new_group_request: u64,
    ) {
        let RelayContext {
            directory: table,
            cache_store,
            forwarder,
            ..
        } = ctx;
        let largest_group = largest_known(cache_store, track_key).map(|location| location.group_id);
        let publisher_session_ids =
            table.admit_new_group_request(track_key, new_group_request, largest_group);
        if publisher_session_ids.is_empty() {
            tracing::debug!(
                subscriber_session_id = session_id.as_u64(),
                track_namespace = %track_key.track_namespace,
                track_name = %track_key.track_name,
                new_group_request,
                ?largest_group,
                "NEW_GROUP_REQUEST not forwarded"
            );
            return;
        }
        for publisher_session_id in publisher_session_ids {
            let table = table.clone();
            let latest = LatestJob::NewGroupRequest(track_key.clone());
            let track_key = track_key.clone();
            let send = |sender: ControlMessageForwarder| async move {
                let Some((subscription, new_group_request)) =
                    table.admitted_new_group_request(&track_key, publisher_session_id)
                else {
                    return;
                };
                match sender
                    .new_group_request(publisher_session_id, &subscription, new_group_request)
                    .await
                {
                    Ok(true) => tracing::info!(
                        subscriber_session_id = session_id.as_u64(),
                        publisher_session_id = publisher_session_id.as_u64(),
                        track_namespace = %track_key.track_namespace,
                        track_name = %track_key.track_name,
                        request_id = subscription.request_id(),
                        new_group_request,
                        "NEW_GROUP_REQUEST forwarded"
                    ),
                    Ok(false) => tracing::debug!(
                        publisher_session_id = publisher_session_id.as_u64(),
                        "NEW_GROUP_REQUEST not forwarded: the publisher's session cannot carry it"
                    ),
                    Err(error) => tracing::warn!(
                        %error,
                        publisher_session_id = publisher_session_id.as_u64(),
                        track_namespace = %track_key.track_namespace,
                        track_name = %track_key.track_name,
                        "failed to forward NEW_GROUP_REQUEST"
                    ),
                }
            };
            forwarder
                .queue(publisher_session_id, Some(latest), send)
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use moqt::{
        Session, SessionEvent,
        namespace::NamespaceInterest,
        publish::{GroupBoundary, MIN_GROUP_OBJECTS, OriginalPublisher, OutgoingObject, Retention},
        subscribe::{FilterType, SubscribeOption},
    };
    use tokio::{sync::Notify, task::JoinHandle};

    use super::*;
    use crate::modules::domain::track_key::TrackName;
    use crate::modules::test_support::{
        directory_fixtures::{PUBLISHER_SESSION, producer_with, track_key, upstream_carrying},
        mock_session::session_repository_with_upstream_session,
        ns,
    };
    use crate::modules::{
        auth::test_support::{app_token, connect_draft18_client, spawn_draft18_relay},
        test_support::{
            relay_clients::{NAMESPACE, TRACK, next_event, publish_namespace, subscribe_track},
            within,
        },
    };

    struct DynamicGroupPublisher {
        session: Arc<Session>,
        origin: OriginalPublisher,
        requested: Arc<Notify>,
        request_updates: Arc<AtomicUsize>,
        events: JoinHandle<()>,
    }

    impl DynamicGroupPublisher {
        async fn run(session: Session) -> Self {
            let session = Arc::new(session);
            let origin = OriginalPublisher::default();
            origin
                .ensure_track(
                    &ns(NAMESPACE),
                    &TrackName::from(TRACK),
                    0,
                    Retention::NewestOnly,
                )
                .await
                .unwrap();
            let requested = Arc::new(Notify::new());
            origin
                .accept_new_group_requests(
                    &ns(NAMESPACE),
                    &TrackName::from(TRACK),
                    requested.clone(),
                )
                .await
                .unwrap();
            publish_namespace(&session, NAMESPACE).await;
            let request_updates = Arc::new(AtomicUsize::new(0));
            let events = tokio::spawn({
                let (session, origin) = (session.clone(), origin.clone());
                let request_updates = request_updates.clone();
                async move {
                    while let Ok(event) = session.receive_event().await {
                        if matches!(event, SessionEvent::SubscribeUpdate(_)) {
                            request_updates.fetch_add(1, Ordering::Relaxed);
                        }
                        origin.handle(event).await;
                    }
                }
            });
            Self {
                session,
                origin,
                requested,
                request_updates,
                events,
            }
        }

        async fn publish(&self) {
            within(
                self.origin
                    .publish(&self.session, &ns(NAMESPACE), &TrackName::from(TRACK)),
            )
            .await
            .unwrap();
            self.write_group().await;
        }

        async fn write_group(&self) {
            for object_id in 0..MIN_GROUP_OBJECTS {
                let group = if object_id == 0 {
                    GroupBoundary::Next
                } else {
                    GroupBoundary::Within
                };
                let object = OutgoingObject::plain(group, "a".into());
                self.origin
                    .write(&ns(NAMESPACE), &TrackName::from(TRACK), object)
                    .await
                    .unwrap();
            }
        }

        async fn is_asked_for_a_new_group(&self) -> bool {
            tokio::time::timeout(Duration::from_millis(500), self.requested.notified())
                .await
                .is_ok()
        }

        async fn request_updates(&self) -> usize {
            tokio::time::sleep(Duration::from_millis(500)).await;
            self.request_updates.load(Ordering::Relaxed)
        }
    }

    impl Drop for DynamicGroupPublisher {
        fn drop(&mut self) {
            self.events.abort();
        }
    }

    #[tokio::test]
    async fn requests_while_the_publisher_is_busy_leave_one_waiting() {
        // Arrange: something else waits for the publisher's answer
        let (repository, publisher) =
            session_repository_with_upstream_session(PUBLISHER_SESSION).await;
        let ctx = RelayContext::for_test(repository);
        let mut dynamic_groups = moqt::TrackProperties::default();
        dynamic_groups.set_dynamic_groups(true);
        ctx.directory.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(upstream_carrying(dynamic_groups)),
        );
        let answered = Arc::new(Notify::new());
        let busy = {
            let answered = answered.clone();
            async move { answered.notified().await }
        };
        ctx.forwarder.queue(PUBLISHER_SESSION, None, |_| busy).await;
        tokio::task::yield_now().await;

        // Act: each request names a later group than the one before
        for group in 1..=20_000 {
            NewGroupRequest
                .handle(&ctx, SessionId::new(100), &track_key(), group)
                .await;
        }
        let waiting = ctx.forwarder.queues.waiting(PUBLISHER_SESSION);
        answered.notify_one();
        ctx.forwarder.queues.flushed(PUBLISHER_SESSION).await;

        // Assert
        assert_eq!(waiting, 1);
        assert!(publisher.closes().is_empty());
        assert_eq!(publisher.new_group_requests(), [20_000]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_group_request_reaches_the_publisher_of_a_published_track() {
        // Arrange
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = DynamicGroupPublisher::run(connect_draft18_client(&relay).await).await;
        publisher.publish().await;
        let subscriber = connect_draft18_client(&relay).await;
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;

        // Act
        let sent = subscriber
            .subscriber()
            .request_new_group(&subscription, None)
            .await
            .unwrap();
        let asked = publisher.is_asked_for_a_new_group().await;

        // Assert
        assert!(sent, "the relay did not pass DYNAMIC_GROUPS downstream");
        assert!(asked);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_group_request_in_a_publish_ok_reaches_the_publisher() {
        // Arrange: the subscriber asks for the PUBLISH of each track in the namespace
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = DynamicGroupPublisher::run(connect_draft18_client(&relay).await).await;
        publisher.publish().await;
        let subscriber = connect_draft18_client(&relay).await;
        within(
            subscriber
                .subscriber()
                .subscribe_namespace(ns(NAMESPACE), NamespaceInterest::Tracks),
        )
        .await
        .unwrap();
        let SessionEvent::Publish(mut handler) = next_event(&subscriber).await else {
            panic!("expected PUBLISH from the relay");
        };
        handler.new_group_request = Some(0);

        // Act
        let _subscription = within(handler.ok(128, FilterType::LargestObject, true))
            .await
            .unwrap();
        let asked = publisher.is_asked_for_a_new_group().await;

        // Assert
        assert!(asked);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_group_request_stays_at_the_relay_while_another_is_outstanding() {
        // Arrange: one subscriber's request went upstream, and the publisher started no group
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = DynamicGroupPublisher::run(connect_draft18_client(&relay).await).await;
        publisher.publish().await;
        let subscriber = connect_draft18_client(&relay).await;
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;
        let requester = subscriber.subscriber();
        requester
            .request_new_group(&subscription, None)
            .await
            .unwrap();
        assert!(publisher.is_asked_for_a_new_group().await);

        // Act
        requester
            .request_new_group(&subscription, None)
            .await
            .unwrap();
        let request_updates = publisher.request_updates().await;

        // Assert: only the first request went upstream
        assert_eq!(request_updates, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_upstream_subscribe_carries_the_new_group_request_of_the_first_subscriber() {
        // Arrange: the track is announced but not published, so the relay subscribes to it
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = DynamicGroupPublisher::run(connect_draft18_client(&relay).await).await;
        let subscriber = connect_draft18_client(&relay).await;
        let option = SubscribeOption {
            new_group_request: Some(0),
            ..SubscribeOption::default()
        };

        // Act
        let _subscription = subscribe_track(&subscriber, option).await;
        let asked = publisher.is_asked_for_a_new_group().await;
        let request_updates = publisher.request_updates().await;

        // Assert: the SUBSCRIBE carried it, and no REQUEST_UPDATE repeated it
        assert!(asked);
        assert_eq!(request_updates, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_group_request_stays_at_the_relay_while_the_one_of_the_upstream_subscribe_is_outstanding()
     {
        // Arrange: the publisher is in a group when the upstream SUBSCRIBE asks it for a new one
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = DynamicGroupPublisher::run(connect_draft18_client(&relay).await).await;
        publisher.write_group().await;
        let subscriber = connect_draft18_client(&relay).await;
        let option = SubscribeOption {
            new_group_request: Some(0),
            ..SubscribeOption::default()
        };
        let subscription = subscribe_track(&subscriber, option).await;
        assert!(publisher.is_asked_for_a_new_group().await);

        // Act: the publisher has not started the group yet
        let sent = subscriber
            .subscriber()
            .request_new_group(&subscription, None)
            .await
            .unwrap();
        let request_updates = publisher.request_updates().await;

        // Assert
        assert!(sent, "the relay did not pass DYNAMIC_GROUPS downstream");
        assert_eq!(request_updates, 0);
    }
}
