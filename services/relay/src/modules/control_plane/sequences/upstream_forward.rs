use crate::modules::domain::request_key::UpstreamRequestKey;
use std::sync::Arc;

use tracing::Instrument;

use crate::modules::{
    control_plane::control_message_forwarder::ControlMessageForwarder,
    directory::InMemoryLocalPubSubDirectory,
    domain::{session_id::SessionId, track_key::TrackKey},
    session::{session_closed::session_left, session_queues::LatestJob},
};

pub(crate) struct UpstreamForward;

impl UpstreamForward {
    /// Queues the update for the publisher. The Forward State is taken when
    /// its turn comes, so changes made while it waits add no job.
    pub(crate) async fn handle(
        &self,
        publisher_session_id: SessionId,
        track_key: &TrackKey,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        forwarder: &ControlMessageForwarder,
    ) {
        let table = table.clone();
        let latest = LatestJob::ForwardState(track_key.clone());
        let track_key = track_key.clone();
        let send = |sender: ControlMessageForwarder| async move {
            let Some((subscription, resume)) =
                table.take_upstream_forward_update(&track_key, publisher_session_id)
            else {
                return;
            };
            let forward = resume.is_some();
            match sender
                .update_forward(publisher_session_id, &subscription, forward)
                .await
            {
                Ok(answered) => {
                    tracing::info!(
                        publisher_session_id = publisher_session_id.as_u64(),
                        track_namespace = %track_key.track_namespace,
                        track_name = %track_key.track_name,
                        request_id = subscription.request_id(),
                        forward,
                        "upstream Forward State updated"
                    );
                    let request_id = subscription.request_id();
                    // In a task: what else waits to be sent to the publisher
                    // does not wait for its answer. It ends within moqt's
                    // response timeout. A relay takes the Largest Object from
                    // the answer (draft-18 §10.2.11), and only there learns of
                    // what was published while the publisher was paused, which
                    // is never sent live.
                    tokio::spawn(
                        async move {
                            let largest = answered.await.unwrap_or_else(|error| {
                                tracing::warn!(
                                    %error,
                                    publisher_session_id = publisher_session_id.as_u64(),
                                    track_namespace = %track_key.track_namespace,
                                    track_name = %track_key.track_name,
                                    "the publisher did not accept the Forward State update"
                                );
                                None
                            });
                            table.forward_update_answered(
                                &track_key,
                                UpstreamRequestKey::new(publisher_session_id, request_id),
                                largest,
                                resume.as_ref(),
                            );
                        }
                        .instrument(tracing::Span::current()),
                    );
                    return;
                }
                Err(error) if session_left(&error) => tracing::debug!(
                    %error,
                    publisher_session_id = publisher_session_id.as_u64(),
                    track_namespace = %track_key.track_namespace,
                    track_name = %track_key.track_name,
                    request_id = subscription.request_id(),
                    forward,
                    "publisher left before its upstream Forward State was updated"
                ),
                Err(error) => tracing::warn!(
                    %error,
                    publisher_session_id = publisher_session_id.as_u64(),
                    track_namespace = %track_key.track_namespace,
                    track_name = %track_key.track_name,
                    request_id = subscription.request_id(),
                    forward,
                    "failed to update the upstream Forward State"
                ),
            }
            if let Some(resume) = resume {
                table.forward_update_answered(
                    &track_key,
                    UpstreamRequestKey::new(publisher_session_id, subscription.request_id()),
                    None,
                    Some(&resume),
                );
            }
        };
        forwarder
            .queue(publisher_session_id, Some(latest), send)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::domain::request_key::DownstreamRequestKey;
    use std::{sync::Arc, time::Duration};

    use tokio::sync::mpsc;

    use moqt::{
        Session, SessionEvent, Subscription,
        publish::{
            GroupBoundary, OriginalPublisher, OutgoingObject, PublishOption, Retention,
            WriteOutcome,
        },
        subscribe::SubscribeOption,
    };

    use super::*;
    use crate::modules::directory::track::{ProducerState, SubscriptionInitiator};
    use crate::modules::domain::{session_peer::SessionPeer, track_key::TrackName};
    use crate::modules::test_support::{
        directory_fixtures::{
            PUBLISHER_SESSION, active_upstream, delivery_control, downstream_subscription,
            producer_with, register_downstream, track_key,
        },
        mock_session::{session_repository_with_upstream_session, wait_until},
        ns,
    };
    use crate::modules::{
        auth::test_support::{
            app_token, connect_client, connect_draft18_client, spawn_draft18_relay,
            spawn_relay_with_verifier,
        },
        test_support::{
            relay_clients::{NAMESPACE, TRACK, next_event, subscribe_track},
            within,
        },
    };

    async fn publish_track(publisher: &Session, forward: bool) -> bool {
        let option = PublishOption {
            forward,
            ..PublishOption::default()
        };
        let published = within(publisher.publisher().publish(
            ns(NAMESPACE),
            TrackName::from(TRACK),
            option,
        ))
        .await
        .unwrap();
        matches!(published, Subscription::PublisherInitiated(published) if published.forward)
    }

    const NEXT_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

    async fn next_forward_update(publisher: &Session) -> bool {
        loop {
            if let SessionEvent::SubscribeUpdate(handler) = next_event(publisher).await {
                return handler.forward();
            }
        }
    }

    async fn is_sent_an_update(publisher: &Session) -> bool {
        tokio::time::timeout(Duration::from_millis(300), next_forward_update(publisher))
            .await
            .is_ok()
    }

    /// Subscribes while the publisher reads its events: the relay holds a
    /// draft-18 SUBSCRIBE until the publisher has answered the update. Returns
    /// the Forward State the publisher was asked for.
    async fn subscribe_while_publisher_resumes(
        publisher: &Session,
        subscriber: &Session,
    ) -> (Subscription, bool) {
        tokio::join!(
            subscribe_track(subscriber, SubscribeOption::default()),
            next_forward_update(publisher),
        )
    }

    async fn forward_states(publisher: &Session, subscriber: &Session) -> [bool; 3] {
        let published = publish_track(publisher, false).await;
        let (subscription, with_subscriber) =
            subscribe_while_publisher_resumes(publisher, subscriber).await;
        within(subscriber.subscriber().unsubscribe(&subscription))
            .await
            .unwrap();
        let without_subscriber = next_forward_update(publisher).await;
        [published, with_subscriber, without_subscriber]
    }

    #[tokio::test]
    async fn toggles_while_the_publisher_does_not_answer_leave_one_update_waiting() {
        // Arrange: an on-demand publisher that holds the first update
        const SUBSCRIBER: SessionId = SessionId::new(100);
        const SUBSCRIPTION: u64 = 10;
        let (repository, publisher) =
            session_repository_with_upstream_session(PUBLISHER_SESSION).await;
        let forwarder = ControlMessageForwarder {
            repository,
            queues: Default::default(),
        };
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let on_demand = ProducerState {
            on_demand: true,
            ..active_upstream(SubscriptionInitiator::Publisher)
        };
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(on_demand),
        );
        // Nobody wants the track yet, which pauses the publisher.
        table.take_upstream_forward_update(&track_key(), PUBLISHER_SESSION);
        let _signals = register_downstream(
            &table,
            SUBSCRIBER,
            SUBSCRIPTION,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(false),
        );
        let gate = publisher.hold_forward_updates();
        let toggle = async |forward| {
            table.update_downstream_delivery(
                DownstreamRequestKey::new(SUBSCRIBER, SUBSCRIPTION),
                delivery_control(forward),
                None,
            );
            UpstreamForward
                .handle(PUBLISHER_SESSION, &track_key(), &table, &forwarder)
                .await;
        };
        toggle(true).await;
        wait_until(|| publisher.forward_updates() == [true])
            .await
            .unwrap();

        // Act: far more changes than a session may have waiting, ending in 0
        for change in 0..20_001 {
            toggle(change % 2 == 1).await;
        }
        let waiting = forwarder.queues.waiting(PUBLISHER_SESSION);
        gate.add_permits(2);
        forwarder.queues.flushed(PUBLISHER_SESSION).await;

        // Assert
        assert_eq!(waiting, 1);
        assert!(publisher.closes().is_empty());
        assert_eq!(publisher.forward_updates(), [true, false]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_track_published_on_demand_is_forwarded_only_while_a_subscriber_takes_it() {
        // Arrange
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = connect_draft18_client(&relay).await;
        let subscriber = connect_draft18_client(&relay).await;

        // Act
        let forward = forward_states(&publisher, &subscriber).await;

        // Assert
        assert_eq!(forward, [false, true, false]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_draft14_track_published_on_demand_is_forwarded_only_while_a_subscriber_takes_it() {
        // Arrange
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
        let publisher = connect_client(&relay).await;
        let subscriber = connect_client(&relay).await;

        // Act
        let forward = forward_states(&publisher, &subscriber).await;

        // Assert
        assert_eq!(forward, [false, true, false]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unanswered_forward_update_does_not_hold_back_the_publisher_s_next_request() {
        // Arrange: the publisher keeps the update without answering it
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = connect_draft18_client(&relay).await;
        let subscriber = connect_draft18_client(&relay).await;
        publish_track(&publisher, false).await;
        // Its SUBSCRIBE_OK waits for the answer the publisher withholds.
        let _subscribing = tokio::spawn(async move {
            subscribe_track(&subscriber, SubscribeOption::default()).await;
        });
        let _unanswered = loop {
            if let SessionEvent::SubscribeUpdate(handler) = next_event(&publisher).await {
                break handler;
            }
        };

        // Act
        let announced = tokio::time::timeout(
            NEXT_REQUEST_TIMEOUT,
            publisher
                .publisher()
                .publish_namespace(ns(&format!("{NAMESPACE}/other"))),
        )
        .await;

        // Assert: the publisher's session worker answers it without waiting for the REQUEST_OK
        assert!(matches!(announced, Ok(Ok(()))), "{announced:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_subscriber_in_forward_state_0_does_not_make_the_publisher_send() {
        // Arrange
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = connect_draft18_client(&relay).await;
        let subscriber = connect_draft18_client(&relay).await;
        publish_track(&publisher, false).await;
        let option = SubscribeOption {
            forward: false,
            ..SubscribeOption::default()
        };

        // Act
        let subscription = subscribe_track(&subscriber, option).await;
        let updated_for_forward_0 = is_sent_an_update(&publisher).await;
        within(subscriber.subscriber().update_forward(&subscription, true))
            .await
            .unwrap();
        let forward_after_update = next_forward_update(&publisher).await;

        // Assert
        assert!(!updated_for_forward_0);
        assert!(forward_after_update);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_of_a_track_a_subscriber_takes_starts_forwarded() {
        // Arrange: the subscriber already takes the track from an earlier publisher
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let first_publisher = connect_draft18_client(&relay).await;
        let subscriber = connect_draft18_client(&relay).await;
        publish_track(&first_publisher, false).await;
        let _subscription = subscribe_while_publisher_resumes(&first_publisher, &subscriber).await;
        let second_publisher = connect_draft18_client(&relay).await;

        // Act
        let published_forward = publish_track(&second_publisher, false).await;

        // Assert: draft-18 §9.5
        assert!(published_forward);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_on_demand_origin_sends_its_track_only_while_a_subscriber_takes_it() {
        // Arrange
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = Arc::new(connect_draft18_client(&relay).await);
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
        let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
        origin
            .publish_on_demand(&ns(NAMESPACE), &TrackName::from(TRACK), demand_sender)
            .await
            .unwrap();
        within(origin.publish(&publisher, &ns(NAMESPACE), &TrackName::from(TRACK)))
            .await
            .unwrap();
        let events = tokio::spawn({
            let (publisher, origin) = (publisher.clone(), origin.clone());
            async move {
                while let Ok(event) = publisher.receive_event().await {
                    origin.handle(event).await;
                }
            }
        });
        let (namespace, track) = (ns(NAMESPACE), TrackName::from(TRACK));
        let write = |group, payload: &'static str| {
            origin.write(
                &namespace,
                &track,
                OutgoingObject::plain(group, payload.into()),
            )
        };
        let subscriber = connect_draft18_client(&relay).await;

        // Act: the track's group goes on while nobody takes it
        let without_subscriber = write(GroupBoundary::Next, "a").await.unwrap();
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;
        let wanted = async {
            while let Some(demand) = demand_receiver.recv().await {
                if demand.wanted {
                    break;
                }
            }
        };
        within(wanted).await;
        let with_subscriber = write(GroupBoundary::Within, "b").await.unwrap();
        let mut reader = subscriber.subscriber().track_reader(&subscription);
        let received = within(reader.next_object()).await.unwrap().unwrap();
        events.abort();

        // Assert
        assert_eq!(without_subscriber, WriteOutcome::NotSent);
        assert!(matches!(with_subscriber, WriteOutcome::Sent(_)));
        assert_eq!((received.object_id, received.payload), (1, "b".into()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_track_published_in_forward_state_1_stays_forwarded_without_a_subscriber() {
        // Arrange
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher = connect_draft18_client(&relay).await;
        let subscriber = connect_draft18_client(&relay).await;

        // Act
        let published_forward = publish_track(&publisher, true).await;
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;
        within(subscriber.subscriber().unsubscribe(&subscription))
            .await
            .unwrap();
        let updated = is_sent_an_update(&publisher).await;

        // Assert
        assert!(published_forward);
        assert!(!updated);
    }
}
