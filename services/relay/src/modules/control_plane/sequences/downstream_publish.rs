pub(crate) mod downstream_publish_task;

use anyhow::{anyhow, bail};
use moqt::object::{ContentExists, Location};
use tokio::sync::oneshot;

use crate::modules::directory::{
    ForwardedPublish, TrackEntry,
    track::{DownstreamSubscription, TrackState},
};
#[cfg(test)]
use crate::modules::test_support::track_steps::TrackStep;
use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            drain_release::ReleaseUnwatchedPublishes, new_group_request::NewGroupRequest,
            start_egress, subscribe::largest_known,
        },
    },
    data_plane::egress::egress_task::EgressRequest,
    domain::{
        delivery_control::DeliveryControl,
        publish_done_reason::PublishDoneReason,
        request_key::{DownstreamRequestKey, UpstreamRequestKey},
        session_id::SessionId,
    },
    session::session_event::SessionEvent,
};

pub(crate) struct DownstreamPublish;

/// Why a session is offered a track.
pub(crate) enum PublishOffer {
    /// Its namespace subscription covers the track's namespace; whether it
    /// still does, and its Forward State, are resolved when the PUBLISH is
    /// sent (draft-18 §6.1).
    NamespaceSubscription,
    /// A remote subscriber relay found behind a namespace route; the Forward
    /// State is the publishing session's PUBLISH FORWARD (draft-18 §10.10).
    /// `largest` is the Largest Object as that PUBLISH arrived: while
    /// `publisher`'s PUBLISH still feeds the track, the relay is sent what
    /// follows it.
    RemoteRelay {
        publisher: UpstreamRequestKey,
        forward: bool,
        largest: Option<Location>,
    },
}

impl DownstreamPublish {
    /// moqt refuses a PUBLISH of a track the subscriber's SUBSCRIBE_TRACKS
    /// got PUBLISH_BLOCKED for (draft-18 §6.1).
    #[tracing::instrument(
        level = "info",
        name = "relay.sequence.downstream_publish",
        skip_all,
        fields(subscriber_session_id = %subscriber_session_id, track_namespace = %forwarding.entry().track_key.track_namespace, track_name = %forwarding.entry().track_key.track_name)
    )]
    pub(crate) async fn send(
        &self,
        ctx: &RelayContext,
        subscriber_session_id: SessionId,
        forwarding: ForwardedPublish,
        offer: PublishOffer,
    ) -> anyhow::Result<()> {
        let track_key = forwarding.entry().track_key.clone();
        // An announcement of the namespace still waiting for the subscriber
        // goes first: behind the PUBLISH, it would have the subscriber send a
        // SUBSCRIBE that the PUBLISH refuses.
        ctx.namespaces.announced(subscriber_session_id).await;
        let sent = match ctx.directory.track_state(&track_key) {
            Some(upstream_track) => {
                self.send_to(
                    ctx,
                    subscriber_session_id,
                    forwarding.entry(),
                    &upstream_track,
                    offer,
                )
                .await
            }
            None => Err(anyhow!("upstream track ended before PUBLISH was sent")),
        };
        // Drop the guard before notifying the worker so in-flight checks see it gone.
        drop(forwarding);
        let repository = ctx.forwarder.repository.lock().await;
        repository.send_event(subscriber_session_id, SessionEvent::ForwardedPublishEnded);
        ReleaseUnwatchedPublishes::ask_publishers(&ctx.directory, &repository, &track_key);
        sent
    }

    async fn send_to(
        &self,
        ctx: &RelayContext,
        subscriber_session_id: SessionId,
        entry: &TrackEntry,
        upstream_track: &TrackState,
        offer: PublishOffer,
    ) -> anyhow::Result<()> {
        let track_key = &entry.track_key;
        let largest_location = match offer {
            PublishOffer::NamespaceSubscription => largest_known(&ctx.cache_store, track_key),
            PublishOffer::RemoteRelay {
                publisher, largest, ..
            } if upstream_track.has_producer(publisher) => largest,
            PublishOffer::RemoteRelay { .. } => largest_known(&ctx.cache_store, track_key),
        };
        let content_exists = largest_location.map_or(ContentExists::False, |location| {
            ContentExists::True { location }
        });

        let published = ctx
            .forwarder
            .publish(
                subscriber_session_id,
                track_key.track_namespace.clone(),
                track_key.track_name.clone(),
                content_exists,
                upstream_track.track_properties(),
                || match offer {
                    PublishOffer::NamespaceSubscription => {
                        let subscription = ctx.namespaces.state().track_subscription(
                            subscriber_session_id,
                            &track_key.track_namespace,
                        )?;
                        ctx.directory
                            .offers_track(subscriber_session_id, &subscription, track_key)
                            .then_some(subscription.forward)
                    }
                    PublishOffer::RemoteRelay { forward, .. } => Some(forward),
                },
            )
            .await;
        let downstream_subscription = match published {
            Ok(Some(downstream_subscription)) => downstream_subscription,
            Ok(None) => {
                tracing::debug!(
                    subscriber_session_id = %subscriber_session_id,
                    track_namespace = %track_key.track_namespace,
                    track_name = %track_key.track_name,
                    "forwarded PUBLISH skipped: session no longer offers the track"
                );
                return Ok(());
            }
            Err(moqt::RequestFailure::PublishBlocked) => {
                tracing::debug!("PUBLISH_BLOCKED went to the subscriber instead of the PUBLISH");
                return Ok(());
            }
            // The subscriber's SUBSCRIBE of the track crossed this PUBLISH and
            // delivers it.
            Err(moqt::RequestFailure::DuplicateSubscription) => {
                tracing::debug!(
                    "the subscriber's SUBSCRIBE of the track takes the PUBLISH's place"
                );
                return Ok(());
            }
            Err(error @ moqt::RequestFailure::Rejected { .. }) => {
                tracing::debug!(%error, "forwarded PUBLISH rejected");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let request_id = downstream_subscription.request_id();
        let moqt::Subscription::PublisherInitiated(accepted) = &*downstream_subscription else {
            bail!("PUBLISH answered without a publisher-initiated subscription");
        };
        let (forward, new_group_request) = (accepted.forward, accepted.new_group_request);
        let delivery_timeout = accepted.delivery_timeout;
        let subscriber_peer = super::session_peer(subscriber_session_id, &ctx.forwarder).await;

        #[cfg(test)]
        ctx.directory
            .steps
            .before(TrackStep::ForwardedPublishAnswered)
            .await;
        let key = DownstreamRequestKey::new(subscriber_session_id, request_id);
        let filter_type = downstream_subscription.filter_type();
        let Some(runner_signals) = ctx.directory.register_downstream_subscription(
            entry,
            key,
            subscriber_peer,
            DownstreamSubscription {
                track_key: track_key.clone(),
                filter_type,
                joining_location: largest_location,
            },
            DeliveryControl::new(
                downstream_subscription.subscriber_priority(),
                forward,
                &filter_type,
                largest_location,
            )
            .with_delivery_timeout(delivery_timeout),
        ) else {
            // The relay no longer knows why the track went, and this reason
            // makes a downstream relay look publishers up again before it
            // ends its viewers.
            let publisher_lost = PublishDoneReason::publisher_session_closed();
            return ctx
                .forwarder
                .publish_done(
                    subscriber_session_id,
                    &downstream_subscription,
                    publisher_lost,
                )
                .await;
        };

        let (ready_sender, _ready_receiver) = oneshot::channel();
        let (publish_ok_sender, publish_ok_receiver) = oneshot::channel();
        let _ = publish_ok_sender.send(());
        if !start_egress(
            ctx,
            EgressRequest {
                key,
                track_key: track_key.clone(),
                downstream_subscription,
                ready_sender,
                runner_signals,
                subscribe_ok_receiver: publish_ok_receiver,
            },
        )
        .await
        {
            bail!("subscriber session left before its egress started");
        }
        if let Some(new_group_request) = new_group_request {
            NewGroupRequest
                .handle(ctx, subscriber_session_id, track_key, new_group_request)
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    use crate::modules::auth::verified_token::VerifiedToken;
    use crate::modules::domain::track_key::TrackName;
    use crate::modules::test_support::ns;
    use crate::modules::{
        directory::{InMemoryLocalPubSubDirectory, track::SubscriptionInitiator},
        domain::request_key::DownstreamRequestKey,
        session::session_repository::SessionRepository,
        test_support::{
            directory_fixtures::{
                DownstreamPublishContext, NAMESPACE_SUBSCRIBER_SESSION, PUBLISHER,
                PUBLISHER_SESSION, downstream_publish_context, producer_with, table_with_upstream,
                track_key, upstream_carrying,
            },
            mock_session::{
                PUBLISH_REQUEST_ID, SentPublish, mock_session_answering_publish,
                session_repository_with_session_and_mailbox, wait_until,
            },
            relay_harness::fixtures::{
                cached_object::insert_closed_group, location,
                subscription::unknown_track_properties,
            },
        },
    };
    use moqt::TrackProperties;

    fn published_table() -> Arc<InMemoryLocalPubSubDirectory> {
        Arc::new(table_with_upstream(SubscriptionInitiator::Publisher).0)
    }

    async fn context_accepting_publish() -> DownstreamPublishContext {
        downstream_publish_context(published_table(), || Ok(true)).await
    }

    async fn send_publish(ctx: &DownstreamPublishContext) -> anyhow::Result<()> {
        let Some(forwarding) = ctx
            .table
            .begin_forwarded_publish(&track_key(), NAMESPACE_SUBSCRIBER_SESSION)
        else {
            return Ok(());
        };
        DownstreamPublish
            .send(
                &ctx.relay_context(),
                NAMESPACE_SUBSCRIBER_SESSION,
                forwarding,
                PublishOffer::RemoteRelay {
                    publisher: PUBLISHER,
                    forward: true,
                    largest: largest_known(&ctx.cache_store, &track_key()),
                },
            )
            .await
    }

    fn egress_runs(ctx: &DownstreamPublishContext, idle_cache_references: usize) -> bool {
        Arc::strong_count(&ctx.cache_store.get_or_create(&track_key())) > idle_cache_references + 1
    }

    #[tokio::test]
    async fn forwarded_publish_carries_the_upstream_track_properties() {
        // Arrange
        let mut track_properties = unknown_track_properties(1);
        track_properties.set_max_cache_duration(Some(2_000));
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(upstream_carrying(track_properties.clone())),
        );
        let ctx = downstream_publish_context(Arc::new(table), || Ok(true)).await;

        // Act
        send_publish(&ctx).await.unwrap();

        // Assert
        let publishes = ctx.subscriber.publishes();
        assert_eq!(publishes.len(), 1);
        assert_eq!(publishes[0].track_properties, track_properties);
    }

    #[tokio::test]
    async fn a_publish_crossing_the_subscribers_subscribe_is_no_failure() {
        // Arrange
        let ctx = downstream_publish_context(published_table(), || {
            Err(moqt::RequestFailure::DuplicateSubscription)
        })
        .await;

        // Act
        let sent = send_publish(&ctx).await;

        // Assert
        sent.unwrap();
    }

    #[tokio::test]
    async fn publish_ok_registers_the_downstream_subscription_and_starts_its_egress() {
        // Arrange
        let ctx = context_accepting_publish().await;
        let idle_cache_references = Arc::strong_count(&ctx.cache_store.get_or_create(&track_key()));

        // Act
        send_publish(&ctx).await.unwrap();

        // Assert
        let registered = ctx
            .table
            .get_downstream_subscription(DownstreamRequestKey::new(
                NAMESPACE_SUBSCRIBER_SESSION,
                PUBLISH_REQUEST_ID,
            ))
            .expect("PUBLISH_OK should register a downstream subscription");
        assert_eq!(registered.track_key, track_key());
        wait_until(|| egress_runs(&ctx, idle_cache_references))
            .await
            .expect("the forwarded PUBLISH should start an egress runner");
    }

    #[tokio::test]
    async fn publish_advertises_the_largest_location_egress_starts_after() {
        // Arrange
        let ctx = context_accepting_publish().await;
        let cache = ctx.cache_store.get_or_create(&track_key());
        insert_closed_group(&cache, 4, &[0, 1]);

        // Act
        send_publish(&ctx).await.unwrap();

        // Assert
        assert_eq!(
            ctx.subscriber.publishes(),
            vec![SentPublish {
                track_namespace: ns("ns"),
                track_name: TrackName::from("track"),
                content_exists: ContentExists::True {
                    location: location(4, 1)
                },
                track_properties: TrackProperties::default(),
                forward: true,
            }]
        );
        assert_eq!(
            ctx.table
                .get_downstream_subscription(DownstreamRequestKey::new(
                    NAMESPACE_SUBSCRIBER_SESSION,
                    PUBLISH_REQUEST_ID
                ))
                .map(|registered| registered.joining_location),
            Some(Some(location(4, 1)))
        );
    }

    #[tokio::test]
    async fn egress_starts_with_the_forward_state_of_the_publish_ok() {
        // Arrange
        let ctx = downstream_publish_context(published_table(), || Ok(false)).await;

        // Act
        send_publish(&ctx).await.unwrap();

        // Assert
        let control = ctx
            .table
            .downstream_delivery_control(DownstreamRequestKey::new(
                NAMESPACE_SUBSCRIBER_SESSION,
                PUBLISH_REQUEST_ID,
            ))
            .expect("PUBLISH_OK should register a downstream subscription");
        assert!(!control.forward);
    }

    #[tokio::test]
    async fn publisher_session_cleanup_ends_the_forwarded_publish_with_publish_done() {
        // Arrange
        let ctx = context_accepting_publish().await;
        send_publish(&ctx).await.unwrap();

        // Act
        ctx.table.remove_session(PUBLISHER_SESSION);

        // Assert: the runner, stopped with a reason after its PUBLISH_OK, sends PUBLISH_DONE
        wait_until(|| {
            ctx.subscriber.publish_dones()
                == vec![(
                    PUBLISH_REQUEST_ID,
                    PublishDoneReason::publisher_session_closed(),
                )]
        })
        .await
        .expect("the runner should send PUBLISH_DONE TRACK_ENDED");
    }

    #[tokio::test]
    async fn publish_ok_after_the_upstream_ended_is_answered_with_publish_done() {
        // Arrange
        let table = published_table();
        let ended_table = table.clone();
        let ctx = downstream_publish_context(table, move || {
            ended_table.remove_session(PUBLISHER_SESSION);
            Ok(true)
        })
        .await;

        // Act
        send_publish(&ctx).await.unwrap();

        // Assert
        assert_eq!(
            ctx.subscriber.publish_dones(),
            vec![(
                PUBLISH_REQUEST_ID,
                PublishDoneReason::publisher_session_closed()
            )]
        );
        assert!(ctx.table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn a_track_gone_before_its_publish_is_sent_still_ends_the_forwarding() {
        // Arrange
        let (session, _subscriber) = mock_session_answering_publish(|| Ok(true));
        let (repository, mut mailbox) = session_repository_with_session_and_mailbox(
            NAMESPACE_SUBSCRIBER_SESSION,
            session,
            VerifiedToken::full_access(),
        );
        let table = published_table();
        let ctx = RelayContext {
            directory: table.clone(),
            ..RelayContext::for_test(repository)
        };
        let forwarding = table
            .begin_forwarded_publish(&track_key(), NAMESPACE_SUBSCRIBER_SESSION)
            .unwrap();
        table.remove_session(PUBLISHER_SESSION);

        // Act
        let sent = DownstreamPublish
            .send(
                &ctx,
                NAMESPACE_SUBSCRIBER_SESSION,
                forwarding,
                PublishOffer::RemoteRelay {
                    publisher: PUBLISHER,
                    forward: true,
                    largest: None,
                },
            )
            .await;

        // Assert: the worker takes up the requests it held for the PUBLISH
        assert!(sent.is_err());
        assert!(matches!(
            mailbox.try_recv(),
            Ok(SessionEvent::ForwardedPublishEnded)
        ));
    }

    #[tokio::test]
    async fn a_subscriber_cleaned_up_before_its_publish_ok_is_handled_keeps_no_subscription() {
        // Arrange
        let table = published_table();
        let repository = Arc::new(std::sync::OnceLock::new());
        let ctx = downstream_publish_context(table.clone(), {
            let repository = repository.clone();
            move || {
                let repository: &Arc<tokio::sync::Mutex<SessionRepository>> =
                    repository.get().unwrap();
                repository
                    .try_lock()
                    .unwrap()
                    .remove(NAMESPACE_SUBSCRIBER_SESSION);
                table.remove_session(NAMESPACE_SUBSCRIBER_SESSION);
                Ok(true)
            }
        })
        .await;
        let _ = repository.set(ctx.forwarder.repository.clone());

        // Act
        let _ = send_publish(&ctx).await;

        // Assert
        assert!(ctx.table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn a_subscriber_already_receiving_the_track_gets_no_second_publish() {
        // Arrange
        let ctx = context_accepting_publish().await;
        send_publish(&ctx).await.unwrap();

        // Act
        send_publish(&ctx).await.unwrap();

        // Assert
        assert_eq!(ctx.subscriber.publishes().len(), 1);
        assert_eq!(ctx.table.downstream_subscription_states().len(), 1);
    }

    #[tokio::test]
    async fn publish_error_registers_nothing() {
        // Arrange
        let ctx = downstream_publish_context(published_table(), || {
            Err(moqt::RequestFailure::Rejected {
                request_id: PUBLISH_REQUEST_ID,
                code: moqt::RequestErrorCode::Unauthorized,
                reason: "refused".to_string(),
            })
        })
        .await;

        // Act
        let result = send_publish(&ctx).await;

        // Assert: PUBLISH_ERROR answers the PUBLISH, so the sequence succeeds
        assert!(result.is_ok(), "{result:?}");
        assert!(ctx.table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn a_publish_on_a_closed_session_fails_and_registers_nothing() {
        // Arrange
        let ctx = downstream_publish_context(published_table(), || {
            Err(moqt::RequestFailure::SessionClosed(None))
        })
        .await;

        // Act
        let result = send_publish(&ctx).await;

        // Assert
        assert!(result.is_err());
        assert!(ctx.table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn a_publish_moqt_answers_with_publish_blocked_registers_nothing() {
        // Arrange
        let ctx = downstream_publish_context(published_table(), || {
            Err(moqt::RequestFailure::PublishBlocked)
        })
        .await;

        // Act
        let result = send_publish(&ctx).await;

        // Assert
        assert!(result.is_ok(), "{result:?}");
        assert!(ctx.table.downstream_subscription_states().is_empty());
    }
}
