use moqt::RequestErrorCode;
use moqt::object::ContentExists;

use crate::modules::{
    control_plane::sequences::subscribe::{is_latched_malformed, largest_known},
    data_plane::cache::store::TrackCacheStore,
    directory::InMemoryLocalPubSubDirectory,
    domain::track_key::TrackKey,
    session::handler::track_status::TrackStatusHandler,
};

pub(crate) struct TrackStatus;

impl TrackStatus {
    /// draft-14 §9.20 lets a relay without an active subscription forward the
    /// request or subscribe upstream (MAY); this relay does neither and only
    /// reports tracks it is already subscribed to.
    pub(crate) async fn handle(
        &self,
        table: &InMemoryLocalPubSubDirectory,
        cache_store: &TrackCacheStore,
        handler: &dyn TrackStatusHandler,
    ) {
        let track_key = TrackKey::new(
            handler.track_namespace().clone(),
            handler.track_name().clone(),
        );
        let response = match table.track_state(&track_key) {
            _ if is_latched_malformed(cache_store, &track_key) => {
                handler
                    .error(
                        RequestErrorCode::MalformedTrack,
                        "malformed track".to_string(),
                    )
                    .await
            }
            Some(upstream_track) => {
                let content_exists = largest_known(cache_store, &track_key)
                    .map_or(ContentExists::False, |location| ContentExists::True {
                        location,
                    });
                tracing::debug!(?content_exists, "answering TRACK_STATUS");
                handler
                    .ok(
                        upstream_track.expires().unwrap_or_default(),
                        content_exists,
                        // draft-18 §10.14: the set SUBSCRIBE_OK carries.
                        upstream_track.track_properties(),
                    )
                    .await
            }
            None => {
                handler
                    .error(
                        RequestErrorCode::NotSupported,
                        "track status is only known for subscribed tracks".to_string(),
                    )
                    .await
            }
        };
        if let Err(error) = response {
            tracing::warn!(?error, "failed to answer TRACK_STATUS");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use futures::future::BoxFuture;
    use moqt::AuthorizationToken;

    use super::*;
    use crate::modules::{
        directory::track::{ProducerState, SubscriptionInitiator},
        domain::{
            session_id::SessionId,
            track_key::{TrackKey, TrackName, TrackNamespace},
        },
        test_support::{
            directory_fixtures::{
                active_upstream, producer_caching, producer_with, table_with_upstream,
                upstream_carrying,
            },
            ns,
            relay_harness::fixtures::{
                cached_object::insert_closed_group,
                location,
                subscription::{unknown_track_properties, upstream_subscription_with},
            },
        },
    };

    #[derive(Debug, PartialEq)]
    enum Response {
        Ok {
            expires: Duration,
            content_exists: ContentExists,
            track_properties: moqt::TrackProperties,
        },
        Error(RequestErrorCode),
    }

    #[derive(Default)]
    struct MockTrackStatusHandler {
        responses: Mutex<Vec<Response>>,
    }

    impl MockTrackStatusHandler {
        fn responses(&self) -> Vec<Response> {
            std::mem::take(&mut self.responses.lock().unwrap())
        }
    }

    impl TrackStatusHandler for MockTrackStatusHandler {
        fn request_id(&self) -> u64 {
            7
        }

        fn track_namespace(&self) -> &TrackNamespace {
            static TRACK_NAMESPACE: LazyLock<TrackNamespace> = LazyLock::new(|| ns("ns"));
            &TRACK_NAMESPACE
        }

        fn track_name(&self) -> &TrackName {
            static TRACK_NAME: LazyLock<TrackName> = LazyLock::new(|| TrackName::from("track"));
            &TRACK_NAME
        }

        fn authorization_tokens(&self) -> &[AuthorizationToken] {
            &[]
        }

        fn ok(
            &self,
            expires: Duration,
            content_exists: ContentExists,
            track_properties: moqt::TrackProperties,
        ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
            Box::pin(async move {
                self.responses.lock().unwrap().push(Response::Ok {
                    expires,
                    content_exists,
                    track_properties,
                });
                Ok(())
            })
        }

        fn error(
            &self,
            code: RequestErrorCode,
            _reason_phrase: String,
        ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
            Box::pin(async move {
                self.responses.lock().unwrap().push(Response::Error(code));
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn subscribed_track_reports_the_largest_cached_location() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let cache_store = TrackCacheStore::new();
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        insert_closed_group(&cache, 4, &[0, 1]);
        insert_closed_group(&cache, 5, &[0]);
        let handler = MockTrackStatusHandler::default();

        // Act
        TrackStatus.handle(&table, &cache_store, &handler).await;

        // Assert
        assert_eq!(
            handler.responses(),
            vec![Response::Ok {
                expires: Duration::ZERO,
                content_exists: ContentExists::True {
                    location: location(5, 0)
                },
                track_properties: moqt::TrackProperties::default(),
            }]
        );
    }

    #[tokio::test]
    async fn subscribed_track_reports_the_larger_upstream_largest_location() {
        // Arrange: the cache holds (0, 1) while the live publisher announced (5, 0)
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache_store = TrackCacheStore::new();
        let cache = cache_store.get_or_create(&track_key);
        table.register_upstream_subscription(
            track_key.clone(),
            SessionId::new(1),
            producer_caching(
                ProducerState {
                    subscription: upstream_subscription_with(1, |subscription| {
                        subscription.content_exists = ContentExists::True {
                            location: location(5, 0),
                        };
                    }),
                    ..active_upstream(SubscriptionInitiator::Subscriber)
                },
                cache.clone(),
            ),
        );
        insert_closed_group(&cache, 0, &[1]);
        let handler = MockTrackStatusHandler::default();

        // Act
        TrackStatus.handle(&table, &cache_store, &handler).await;

        // Assert: draft-18 §10.2.11 MUST report the largest of the two
        assert_eq!(
            handler.responses(),
            vec![Response::Ok {
                expires: Duration::ZERO,
                content_exists: ContentExists::True {
                    location: location(5, 0)
                },
                track_properties: moqt::TrackProperties::default(),
            }]
        );
    }

    #[tokio::test]
    async fn subscribed_track_without_cached_objects_reports_the_upstream_status() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let handler = MockTrackStatusHandler::default();

        // Act
        TrackStatus
            .handle(&table, &TrackCacheStore::new(), &handler)
            .await;

        // Assert
        assert_eq!(
            handler.responses(),
            vec![Response::Ok {
                expires: Duration::ZERO,
                content_exists: ContentExists::False,
                track_properties: moqt::TrackProperties::default(),
            }]
        );
    }

    #[tokio::test]
    async fn a_subscribed_track_reports_the_track_properties_its_subscribe_ok_carries() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            TrackKey::new(ns("ns"), "track"),
            SessionId::new(1),
            producer_with(upstream_carrying(unknown_track_properties(1))),
        );
        let handler = MockTrackStatusHandler::default();

        // Act
        TrackStatus
            .handle(&table, &TrackCacheStore::new(), &handler)
            .await;

        // Assert: draft-18 §10.14, the Track Properties of a SUBSCRIBE_OK
        assert_eq!(
            handler.responses(),
            vec![Response::Ok {
                expires: Duration::ZERO,
                content_exists: ContentExists::False,
                track_properties: unknown_track_properties(1),
            }]
        );
    }

    #[tokio::test]
    async fn a_track_status_for_a_latched_track_is_answered_malformed_track() {
        // Arrange: the latch ended the track's upstream subscriptions
        let table = InMemoryLocalPubSubDirectory::new();
        let cache_store = TrackCacheStore::new();
        cache_store
            .get_or_create(&TrackKey::new(ns("ns"), "track"))
            .mark_malformed();
        let handler = MockTrackStatusHandler::default();

        // Act
        TrackStatus.handle(&table, &cache_store, &handler).await;

        // Assert: draft-18 §2.4.2, the track is malformed, not unknown
        assert_eq!(
            handler.responses(),
            vec![Response::Error(RequestErrorCode::MalformedTrack)]
        );
    }

    #[tokio::test]
    async fn track_without_an_active_subscription_is_not_supported() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let handler = MockTrackStatusHandler::default();

        // Act
        TrackStatus
            .handle(&table, &TrackCacheStore::new(), &handler)
            .await;

        // Assert
        assert_eq!(
            handler.responses(),
            vec![Response::Error(RequestErrorCode::NotSupported)]
        );
    }
}
