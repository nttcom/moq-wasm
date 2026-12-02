use std::sync::Arc;

use moqt::{CertificateVerification, namespace::NamespaceInterest, object::ContentExists};

use crate::modules::{
    auth::{test_support::TEST_VERSIONS, verified_token::VerifiedToken},
    cascading::{
        inter_relay_connection_manager::{InterRelayClientConfig, InterRelayConnectionManager},
        namespace_routes::NamespaceRoutes,
        route_registry::{NoopRelayRouteRegistry, RelayRouteRegistry},
    },
    control_plane::{
        control_message_forwarder::ControlMessageForwarder,
        relay_context::RelayContext,
        sequences::{IngestRequest, start_ingest},
        upstream_publisher_resolver::UpstreamPublisherResolver,
    },
    data_plane::{cache::store::TrackCacheStore, ingress::ingest_task::IngestTask},
    directory::{
        InMemoryLocalPubSubDirectory,
        track::{
            DownstreamSubscription, Producer, ProducerState, SubscriptionInitiator, TrackState,
        },
    },
    domain::{
        delivery_control::DeliveryControl, runner_signals::DownstreamRunnerSignals,
        session_id::SessionId, session_peer::SessionPeer, track_key::TrackKey,
    },
    namespace_registry::{NamespaceRegistry, namespace_state::NamespaceSubscription},
    session::{
        Session,
        session_repository::{NewSession, SessionRepository},
    },
    test_support::{
        mock_session::{
            MockUpstreamSession, RecordedControlMessages, detached_session_repository,
            mock_session_answering_publish, session_repository,
            session_repository_with_upstream_session, wait_until,
        },
        relay_harness::fixtures::subscription::{
            upstream_subscription, upstream_subscription_with_track_properties,
        },
    },
};

pub(crate) const PUBLISHER_SESSION: SessionId = 1;
pub(crate) const NAMESPACE_SUBSCRIBER_SESSION: SessionId = 2;
pub(crate) const UPSTREAM_REQUEST_ID: u64 = 42;

/// A namespace subscription as draft-14 makes it: namespaces and tracks,
/// Forward State 1, the subscriber's own tracks echoed back.
pub(crate) fn namespaces_and_tracks(peer: SessionPeer) -> NamespaceSubscription {
    NamespaceSubscription {
        interest: NamespaceInterest::NamespacesAndTracks,
        peer,
        forward: true,
    }
}

/// A draft-18 SUBSCRIBE_NAMESPACE (`Namespaces`) or SUBSCRIBE_TRACKS
/// (`Tracks`, Forward State 1) of a client.
pub(crate) fn client_subscription(interest: NamespaceInterest) -> NamespaceSubscription {
    NamespaceSubscription {
        interest,
        peer: SessionPeer::Client,
        forward: true,
    }
}

pub(crate) fn track_key() -> TrackKey {
    TrackKey::new("ns", "track")
}

/// An open-ended subscription starting at {0, 0}.
pub(crate) fn delivery_control(forward: bool) -> DeliveryControl {
    DeliveryControl::new(
        128,
        forward,
        &moqt::subscribe::FilterType::LargestObject,
        None,
    )
}

/// A Largest Object subscription to `track_key` accepted at `joining_location`.
pub(crate) fn downstream_subscription(
    track_key: TrackKey,
    joining_location: Option<moqt::object::Location>,
) -> DownstreamSubscription {
    DownstreamSubscription {
        track_key,
        filter_type: moqt::subscribe::FilterType::LargestObject,
        joining_location,
    }
}

/// Registers the subscription on the entry its track has now, as a
/// SUBSCRIBE that has just found it would.
pub(crate) fn register_downstream(
    table: &InMemoryLocalPubSubDirectory,
    downstream_session_id: SessionId,
    downstream_subscribe_id: u64,
    subscriber_peer: SessionPeer,
    subscription: DownstreamSubscription,
    delivery_control: DeliveryControl,
) -> Option<DownstreamRunnerSignals> {
    let entry = table.track_entry(&subscription.track_key)?;
    table.register_downstream_subscription(
        &entry,
        downstream_session_id,
        downstream_subscribe_id,
        subscriber_peer,
        subscription,
        delivery_control,
    )
}

pub(crate) fn active_upstream(initiator: SubscriptionInitiator) -> ProducerState {
    ProducerState {
        subscription: upstream_subscription(UPSTREAM_REQUEST_ID),
        expires: None,
        content_exists: ContentExists::False,
        initiator,
        peer: SessionPeer::Client,
        forward: true,
        on_demand: false,
    }
}

/// A SUBSCRIBE_OK'd upstream subscription whose answer said
/// `track_properties`.
pub(crate) fn upstream_carrying(track_properties: moqt::TrackProperties) -> ProducerState {
    ProducerState {
        subscription: upstream_subscription_with_track_properties(
            UPSTREAM_REQUEST_ID,
            track_properties,
        ),
        ..active_upstream(SubscriptionInitiator::Subscriber)
    }
}

pub(crate) fn producer_with(state: ProducerState) -> Producer {
    Producer::new(state, IngestTask::idle())
}

pub(crate) fn producer(initiator: SubscriptionInitiator) -> Producer {
    producer_with(active_upstream(initiator))
}

pub(crate) fn upstream_track(initiator: SubscriptionInitiator) -> TrackState {
    let mut upstream_track = TrackState::default();
    upstream_track
        .producers
        .insert(PUBLISHER_SESSION, active_upstream(initiator));
    upstream_track
}

pub(crate) fn table_with_upstream(
    initiator: SubscriptionInitiator,
) -> (InMemoryLocalPubSubDirectory, TrackKey) {
    let table = InMemoryLocalPubSubDirectory::new();
    table.register_upstream_subscription(track_key(), PUBLISHER_SESSION, producer(initiator));
    (table, track_key())
}

pub(crate) struct UpstreamReleaseContext {
    pub(crate) table: Arc<InMemoryLocalPubSubDirectory>,
    pub(crate) forwarder: ControlMessageForwarder,
    pub(crate) cache_store: Arc<TrackCacheStore>,
    pub(crate) recorded: RecordedControlMessages,
}

/// `PUBLISHER_SESSION` feeds `ns/track` through an ingest reading the mock
/// session, so `recorded` sees the ingest start and stop.
pub(crate) async fn upstream_release_context(
    initiator: SubscriptionInitiator,
) -> UpstreamReleaseContext {
    let (repository, recorded) = session_repository_with_upstream_session(PUBLISHER_SESSION).await;
    let ctx = UpstreamReleaseContext {
        table: Arc::new(InMemoryLocalPubSubDirectory::new()),
        forwarder: ControlMessageForwarder { repository },
        cache_store: Arc::new(TrackCacheStore::new()),
        recorded,
    };
    ctx.feed(PUBLISHER_SESSION, active_upstream(initiator), &ctx.recorded)
        .await;
    ctx
}

impl UpstreamReleaseContext {
    /// A relay context over this directory, cache and repository.
    pub(crate) fn relay_context(&self, namespace_routes: Arc<NamespaceRoutes>) -> RelayContext {
        RelayContext {
            directory: self.table.clone(),
            cache_store: self.cache_store.clone(),
            namespace_routes,
            ..RelayContext::for_test(self.forwarder.repository.clone())
        }
    }

    /// Adds a mock publisher session feeding the track through its own ingest.
    pub(crate) async fn add_publisher(
        &self,
        session_id: SessionId,
        upstream_request_id: u64,
    ) -> RecordedControlMessages {
        let recorded = RecordedControlMessages::default();
        self.forwarder.repository.lock().await.add(NewSession {
            session_id,
            session: Box::new(MockUpstreamSession::new(recorded.clone())),
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        });
        let state = ProducerState {
            subscription: upstream_subscription(upstream_request_id),
            ..active_upstream(SubscriptionInitiator::Subscriber)
        };
        self.feed(session_id, state, &recorded).await;
        recorded
    }

    async fn feed(
        &self,
        session_id: SessionId,
        state: ProducerState,
        recorded: &RecordedControlMessages,
    ) {
        let upstream_request_id = state.subscription.request_id();
        let ingest = start_ingest(
            &self.forwarder,
            &self.cache_store,
            IngestRequest {
                subscriber_session_id: 2,
                publisher_session_id: session_id,
                track_key: track_key(),
                subscription: state.subscription.clone(),
            },
        )
        .await
        .expect("the publisher session is in the repository");
        self.table.register_upstream_subscription(
            track_key(),
            session_id,
            Producer::new(state, ingest),
        );
        recorded.wait_ingest_started(upstream_request_id).await;
    }
}

pub(crate) fn unused_inter_relay_client_config() -> InterRelayClientConfig {
    InterRelayClientConfig {
        relay_token: "unused-relay-token".to_string(),
        certificate_verification: CertificateVerification::NativeRoots,
        versions: TEST_VERSIONS.to_vec(),
    }
}

/// Dials no relay; call `InterRelayConnectionManager::record_dialed` to make
/// it return a relay session of `repository`.
pub(crate) fn inter_relay_connection_manager(
    repository: Arc<tokio::sync::Mutex<SessionRepository>>,
) -> Arc<InterRelayConnectionManager> {
    Arc::new(InterRelayConnectionManager::new(
        repository,
        unused_inter_relay_client_config(),
    ))
}

pub(crate) fn local_publisher_resolver() -> UpstreamPublisherResolver {
    publisher_resolver_on(Arc::new(NoopRelayRouteRegistry))
}

/// A resolver whose relay routes come from `route_registry`; it dials no
/// relay.
pub(crate) fn publisher_resolver_on(
    route_registry: Arc<dyn RelayRouteRegistry>,
) -> UpstreamPublisherResolver {
    UpstreamPublisherResolver::new(
        route_registry,
        Arc::new(InterRelayConnectionManager::new(
            Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
            unused_inter_relay_client_config(),
        )),
    )
}

pub(crate) struct DownstreamPublishContext {
    pub(crate) table: Arc<InMemoryLocalPubSubDirectory>,
    pub(crate) namespaces: Arc<NamespaceRegistry>,
    pub(crate) forwarder: ControlMessageForwarder,
    pub(crate) cache_store: Arc<TrackCacheStore>,
    pub(crate) subscriber: RecordedControlMessages,
}

impl DownstreamPublishContext {
    /// A relay context over this directory, namespace registry, cache and
    /// repository.
    pub(crate) fn relay_context(&self) -> RelayContext {
        RelayContext {
            directory: self.table.clone(),
            namespaces: self.namespaces.clone(),
            cache_store: self.cache_store.clone(),
            ..RelayContext::for_test(self.forwarder.repository.clone())
        }
    }

    /// Resolves once the forwarded PUBLISH `request_id` is registered for the
    /// namespace subscriber.
    pub(crate) async fn wait_registered(&self, request_id: u64) {
        wait_until(|| {
            self.table
                .get_downstream_subscription(NAMESPACE_SUBSCRIBER_SESSION, request_id)
                .is_some()
        })
        .await
        .expect("the forwarded PUBLISH should be registered");
    }
}

pub(crate) async fn downstream_publish_context(
    table: Arc<InMemoryLocalPubSubDirectory>,
    answer_publish: impl Fn() -> Result<bool, moqt::RequestFailure> + Send + Sync + 'static,
) -> DownstreamPublishContext {
    downstream_publish_context_for(SessionPeer::Client, table, answer_publish).await
}

/// `NAMESPACE_SUBSCRIBER_SESSION` is a session of `peer`.
pub(crate) async fn downstream_publish_context_for(
    peer: SessionPeer,
    table: Arc<InMemoryLocalPubSubDirectory>,
    answer_publish: impl Fn() -> Result<bool, moqt::RequestFailure> + Send + Sync + 'static,
) -> DownstreamPublishContext {
    let (session, subscriber) = mock_session_answering_publish(answer_publish);
    downstream_publish_context_with_session(peer, table, session, subscriber)
}

/// `NAMESPACE_SUBSCRIBER_SESSION` is `session`, a session of `peer`.
pub(crate) fn downstream_publish_context_with_session(
    peer: SessionPeer,
    table: Arc<InMemoryLocalPubSubDirectory>,
    session: Box<dyn Session>,
    subscriber: RecordedControlMessages,
) -> DownstreamPublishContext {
    let (mut repository, _session_added_receiver) = session_repository();
    repository.add(NewSession {
        session_id: NAMESPACE_SUBSCRIBER_SESSION,
        session,
        session_span: tracing::Span::none(),
        peer,
        verified_token: VerifiedToken::full_access(),
    });
    let repository = Arc::new(tokio::sync::Mutex::new(repository));
    DownstreamPublishContext {
        table,
        namespaces: Arc::default(),
        forwarder: ControlMessageForwarder { repository },
        cache_store: Arc::new(TrackCacheStore::new()),
        subscriber,
    }
}
