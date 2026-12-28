use std::{future::Future, sync::Arc};

use futures::future::join_all;

use crate::modules::domain::{
    publisher_id::PublisherId, publisher_match::PublisherMatch, session_id::SessionId,
    session_peer::SessionPeer, track_key::TrackKey,
};
use crate::modules::{
    cascading::{
        inter_relay_connection_manager::InterRelayConnectionManager,
        route_registry::{RelayInfo, RelayRouteRegistry},
    },
    control_plane::sequences::connect_relay,
    directory::{InMemoryLocalPubSubDirectory, publisher_search::Attempt},
    namespace_registry::NamespaceRegistry,
};

#[derive(Clone, Debug)]
pub(crate) enum UpstreamPublisher {
    Session(SessionId),
    Relay(RelayInfo),
}

impl UpstreamPublisher {
    pub(crate) fn id(&self) -> PublisherId {
        match self {
            Self::Session(session_id) => PublisherId::Session(*session_id),
            Self::Relay(relay) => PublisherId::Relay(relay.relay_id.clone()),
        }
    }

    fn peer(&self) -> SessionPeer {
        match self {
            Self::Session(_) => SessionPeer::Client,
            Self::Relay(_) => SessionPeer::Relay,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedPublisher {
    pub(crate) publisher: UpstreamPublisher,
    pub(crate) match_kind: PublisherMatch,
}

impl ResolvedPublisher {
    pub(crate) fn new(publisher: UpstreamPublisher, match_kind: PublisherMatch) -> Self {
        Self {
            publisher,
            match_kind,
        }
    }

    pub(crate) fn attempt(&self) -> Attempt {
        Attempt {
            match_kind: self.match_kind,
            peer: self.publisher.peer(),
        }
    }
}

pub(crate) struct UpstreamPublisherResolver {
    route_registry: Arc<dyn RelayRouteRegistry>,
    inter_relay_connection_manager: Arc<InterRelayConnectionManager>,
}

impl UpstreamPublisherResolver {
    pub(crate) fn new(
        route_registry: Arc<dyn RelayRouteRegistry>,
        inter_relay_connection_manager: Arc<InterRelayConnectionManager>,
    ) -> Self {
        Self {
            route_registry,
            inter_relay_connection_manager,
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.upstream_publisher_resolver.resolve",
        skip_all,
        fields(
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name
        )
    )]
    pub(crate) async fn resolve(
        &self,
        table: &InMemoryLocalPubSubDirectory,
        namespaces: &NamespaceRegistry,
        track_key: &TrackKey,
        requester: SessionPeer,
    ) -> Vec<ResolvedPublisher> {
        let track_namespace = &track_key.track_namespace;
        let mut publishers: Vec<ResolvedPublisher> = {
            let state = namespaces.state();
            let mut local = state.client_publishers_of(track_namespace);
            let exact_track = table.client_track_publishers(track_key);
            local.extend(exact_track.iter().copied());
            local
                .into_iter()
                .rev()
                .map(|session_id| {
                    let match_kind = if state.session_publishes(track_namespace, session_id)
                        || exact_track.contains(&session_id)
                    {
                        PublisherMatch::Exact
                    } else {
                        PublisherMatch::Prefix
                    };
                    ResolvedPublisher::new(UpstreamPublisher::Session(session_id), match_kind)
                })
                .collect()
        };
        if requester == SessionPeer::Relay {
            return publishers;
        }
        publishers.extend(self.find_publisher_relays(track_key).await);
        publishers
    }

    /// The relays publishing the track, its namespace, or a prefix of its
    /// namespace (draft-18 §9.5).
    async fn find_publisher_relays(&self, track_key: &TrackKey) -> Vec<ResolvedPublisher> {
        let mut relays: Vec<(RelayInfo, PublisherMatch)> = Vec::new();
        let mut add = |found: Vec<RelayInfo>, match_kind: PublisherMatch| {
            for relay in found {
                if let Some((_, known_match)) = relays
                    .iter_mut()
                    .find(|(known, _)| known.relay_id == relay.relay_id)
                {
                    if match_kind == PublisherMatch::Exact {
                        *known_match = PublisherMatch::Exact;
                    }
                } else {
                    relays.push((relay, match_kind));
                }
            }
        };
        let namespace_lookups =
            track_key
                .track_namespace
                .prefixes()
                .map(|track_namespace| async move {
                    let found = Self::retry_failed_lookup(|| {
                        self.route_registry
                            .find_active_namespace_publishers(&track_namespace)
                    })
                    .await;
                    (track_namespace, found)
                });
        let (namespace_results, track_result) = tokio::join!(
            join_all(namespace_lookups),
            Self::retry_failed_lookup(|| {
                self.route_registry.find_active_track_publishers(track_key)
            })
        );
        for (track_namespace, result) in namespace_results {
            let match_kind = if track_namespace == track_key.track_namespace {
                PublisherMatch::Exact
            } else {
                PublisherMatch::Prefix
            };
            match result {
                Ok(found) => add(found, match_kind),
                Err(err) => {
                    tracing::warn!(error = ?err, %track_namespace, "failed to find publisher relays")
                }
            }
        }
        match track_result {
            Ok(found) => add(found, PublisherMatch::Exact),
            Err(err) => tracing::warn!(
                error = ?err,
                track_namespace = %track_key.track_namespace,
                track_name = %track_key.track_name,
                "failed to find track publisher relays"
            ),
        }
        relays
            .into_iter()
            .map(|(relay, match_kind)| {
                ResolvedPublisher::new(UpstreamPublisher::Relay(relay), match_kind)
            })
            .collect()
    }

    /// Concurrent lookups share one connection and fail together when it drops;
    /// the next command uses the new one.
    async fn retry_failed_lookup<T, Fut>(mut lookup: impl FnMut() -> Fut) -> anyhow::Result<T>
    where
        Fut: Future<Output = anyhow::Result<T>>,
    {
        match lookup().await {
            Err(error) => {
                tracing::warn!(?error, "retrying a failed publisher lookup");
                lookup().await
            }
            result => result,
        }
    }

    pub(crate) async fn session_of(&self, publisher: &UpstreamPublisher) -> Option<SessionId> {
        match publisher {
            UpstreamPublisher::Session(publisher_session_id) => Some(*publisher_session_id),
            UpstreamPublisher::Relay(relay) => {
                connect_relay(&self.inter_relay_connection_manager, relay).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::modules::test_support::directory_fixtures::{
        producer, unused_inter_relay_client_config,
    };
    use crate::modules::test_support::ns;
    use crate::modules::{
        directory::{InMemoryLocalPubSubDirectory, track::SubscriptionInitiator},
        domain::{
            request_key::UpstreamRequestKey, session_id::SessionId, session_peer::SessionPeer,
        },
        test_support::{
            mock_session::detached_session_repository,
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    fn make_resolver(lookup: PublisherLookup) -> UpstreamPublisherResolver {
        let repository = Arc::new(tokio::sync::Mutex::new(detached_session_repository()));
        UpstreamPublisherResolver::new(
            Arc::new(StubRouteRegistry::new(lookup)),
            Arc::new(InterRelayConnectionManager::new(
                repository,
                unused_inter_relay_client_config(),
            )),
        )
    }

    fn namespaces_with_publishers() -> NamespaceRegistry {
        let namespaces = NamespaceRegistry::default();
        {
            let mut state = namespaces.state();
            state.publish(
                UpstreamRequestKey::new(SessionId::new(3), 0),
                SessionPeer::Client,
                &ns("ns"),
            );
            state.publish(
                UpstreamRequestKey::new(SessionId::new(5), 0),
                SessionPeer::Client,
                &ns("ns"),
            );
            state.publish(
                UpstreamRequestKey::new(SessionId::new(7), 0),
                SessionPeer::Relay,
                &ns("ns"),
            );
        }
        namespaces
    }

    fn session_ids(publishers: &[ResolvedPublisher]) -> Vec<SessionId> {
        publishers
            .iter()
            .filter_map(|resolved| match resolved.publisher {
                UpstreamPublisher::Session(publisher_session_id) => Some(publisher_session_id),
                UpstreamPublisher::Relay(_) => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn resolves_every_local_client_publisher_newest_first() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = namespaces_with_publishers();
        let resolver = make_resolver(PublisherLookup::NotFound);

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("ns"), "track"),
                SessionPeer::Client,
            )
            .await;

        // Assert
        assert_eq!(session_ids(&resolved), [5, 3].map(SessionId::new));
    }

    #[tokio::test]
    async fn a_relay_requester_is_served_from_local_client_publishers_only() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = namespaces_with_publishers();
        let resolver = make_resolver(PublisherLookup::MustNotBeCalled);

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("ns"), "track"),
                SessionPeer::Relay,
            )
            .await;

        // Assert
        assert_eq!(session_ids(&resolved), [5, 3].map(SessionId::new));
    }

    #[tokio::test]
    async fn resolves_nothing_when_no_publisher_anywhere() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = NamespaceRegistry::default();
        let resolver = make_resolver(PublisherLookup::NotFound);

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("ns"), "track"),
                SessionPeer::Client,
            )
            .await;

        // Assert
        assert!(resolved.is_empty());
    }

    fn relay_ids(publishers: &[ResolvedPublisher]) -> Vec<String> {
        publishers
            .iter()
            .filter_map(|resolved| match &resolved.publisher {
                UpstreamPublisher::Relay(relay) => Some(relay.relay_id.clone()),
                UpstreamPublisher::Session(_) => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn resolves_relays_publishing_the_namespace_or_the_track_once_each() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = NamespaceRegistry::default();
        let resolver = make_resolver(PublisherLookup::Found {
            namespace_relay_ids: vec!["relay-a", "relay-b"],
            track_relay_ids: vec!["relay-b", "relay-c"],
        });

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("ns"), "track"),
                SessionPeer::Client,
            )
            .await;

        // Assert
        assert_eq!(relay_ids(&resolved), vec!["relay-a", "relay-b", "relay-c"]);
    }

    #[tokio::test]
    async fn looks_up_relays_publishing_the_namespace_or_a_prefix_of_it() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = NamespaceRegistry::default();
        let registry = Arc::new(StubRouteRegistry::new(PublisherLookup::Found {
            namespace_relay_ids: vec!["relay-a"],
            track_relay_ids: vec![],
        }));
        let resolver = UpstreamPublisherResolver::new(
            registry.clone(),
            Arc::new(InterRelayConnectionManager::new(
                Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                unused_inter_relay_client_config(),
            )),
        );

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("a/b/c"), "track"),
                SessionPeer::Client,
            )
            .await;

        // Assert: draft-18 §9.5; a relay found for several prefixes is one publisher
        assert_eq!(
            registry.namespace_publisher_lookups(),
            vec!["a/b/c", "a/b", "a"]
        );
        assert_eq!(relay_ids(&resolved), vec!["relay-a"]);
    }

    #[tokio::test]
    async fn a_publisher_is_found_when_its_lookup_fails_once() {
        // Arrange: the first call of each lookup fails, as when redis drops the shared connection
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = NamespaceRegistry::default();
        let registry = Arc::new(
            StubRouteRegistry::new(PublisherLookup::Found {
                namespace_relay_ids: vec!["relay-a"],
                track_relay_ids: vec!["relay-b"],
            })
            .failing_first_lookup(),
        );
        let resolver = UpstreamPublisherResolver::new(
            registry,
            Arc::new(InterRelayConnectionManager::new(
                Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                unused_inter_relay_client_config(),
            )),
        );

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("APP"), "video"),
                SessionPeer::Client,
            )
            .await;

        // Assert
        assert_eq!(relay_ids(&resolved), vec!["relay-a", "relay-b"]);
    }

    #[tokio::test(start_paused = true)]
    async fn every_publisher_lookup_starts_before_any_is_answered() {
        // Arrange: the three namespace prefixes and the track lookup are all held
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = NamespaceRegistry::default();
        let gate = Arc::new(tokio::sync::Barrier::new(4));
        let registry = Arc::new(
            StubRouteRegistry::new(PublisherLookup::NotFound)
                .holding_publisher_lookups(gate.clone()),
        );
        let resolver = UpstreamPublisherResolver::new(
            registry,
            Arc::new(InterRelayConnectionManager::new(
                Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                unused_inter_relay_client_config(),
            )),
        );

        // Act: the paused clock fails the wait if a lookup waits for another's answer
        let track_key = TrackKey::new(ns("a/b/c"), "track");
        let resolved = tokio::time::timeout(
            Duration::from_secs(1),
            resolver.resolve(&table, &namespaces, &track_key, SessionPeer::Client),
        )
        .await;

        // Assert
        assert!(
            resolved
                .expect("every lookup must start before one is answered")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_failing_route_registry_leaves_the_local_publishers() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = namespaces_with_publishers();
        let resolver = make_resolver(PublisherLookup::Fails);

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("ns"), "track"),
                SessionPeer::Client,
            )
            .await;

        // Assert
        assert_eq!(session_ids(&resolved), [5, 3].map(SessionId::new));
    }

    #[tokio::test]
    async fn a_client_publishing_the_namespace_and_the_track_is_one_publisher() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = NamespaceRegistry::default();
        for session_id in [1, 2].map(SessionId::new) {
            namespaces.state().publish(
                UpstreamRequestKey::new(session_id, 0),
                SessionPeer::Client,
                &ns("room/member"),
            );
            table.register_published_subscription(
                TrackKey::new(ns("room/member"), "video"),
                session_id,
                producer(SubscriptionInitiator::Publisher),
            );
        }
        let resolver = make_resolver(PublisherLookup::MustNotBeCalled);

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("room/member"), "video"),
                SessionPeer::Relay,
            )
            .await;

        // Assert
        assert_eq!(session_ids(&resolved), [2, 1].map(SessionId::new));
    }

    #[tokio::test]
    async fn marks_a_parent_namespace_publisher_as_a_prefix_match() {
        // Arrange: client 3 publishes the parent namespace and client 5 the track's exact namespace
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = NamespaceRegistry::default();
        {
            let mut state = namespaces.state();
            state.publish(
                UpstreamRequestKey::new(SessionId::new(3), 0),
                SessionPeer::Client,
                &ns("room"),
            );
            state.publish(
                UpstreamRequestKey::new(SessionId::new(5), 0),
                SessionPeer::Client,
                &ns("room/member"),
            );
        }
        let resolver = make_resolver(PublisherLookup::NotFound);

        // Act
        let resolved = resolver
            .resolve(
                &table,
                &namespaces,
                &TrackKey::new(ns("room/member"), "video"),
                SessionPeer::Client,
            )
            .await;

        // Assert: draft-18 §9.5, draft-14 §8.4; both receive the SUBSCRIBE, only the exact match holds the track
        assert_eq!(session_ids(&resolved), [5, 3].map(SessionId::new));
        assert_eq!(
            resolved
                .iter()
                .map(|resolved| resolved.match_kind)
                .collect::<Vec<_>>(),
            vec![PublisherMatch::Exact, PublisherMatch::Prefix]
        );
    }
}
