use std::sync::Arc;

use moqt::{CertificateVerification, namespace::NamespaceInterest};

use crate::modules::test_support::ns;
use crate::modules::{
    auth::{test_support::TEST_VERSIONS, verified_token::VerifiedToken},
    cascading::{
        inter_relay_connection_manager::{InterRelayClientConfig, InterRelayConnectionManager},
        namespace_routes::NamespaceRoutes,
    },
    control_plane::{
        control_message_forwarder::ControlMessageForwarder,
        relay_context::RelayContext,
        sequences::{IngestRequest, start_ingest},
    },
    data_plane::{cache::store::TrackCacheStore, ingress::ingest_task::IngestTask},
    directory::{
        InMemoryLocalPubSubDirectory, TrackEntry,
        publisher_search::{Attempt, AttemptId},
        track::{
            DownstreamSubscription, Producer, ProducerState, SubscriptionInitiator, TrackState,
        },
    },
    domain::{
        delivery_control::DeliveryControl,
        publisher_id::PublisherId,
        publisher_match::PublisherMatch,
        request_key::{DownstreamRequestKey, UpstreamRequestKey},
        runner_signals::DownstreamRunnerSignals,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::TrackKey,
    },
    namespace_registry::{NamespaceRegistry, namespace_state::NamespaceSubscription},
    session::{
        Session,
        session_repository::{NewSession, SessionRepository},
    },
    test_support::{
        mock_session::{
            MockUpstreamSession, RecordedControlMessages, mock_session_answering_publish,
            session_repository, session_repository_with_upstream_session, wait_until,
        },
        relay_harness::fixtures::subscription::{
            upstream_subscription, upstream_subscription_with,
        },
    },
};

pub(crate) const PREFIX_CLIENT: Attempt = Attempt {
    match_kind: PublisherMatch::Prefix,
    peer: SessionPeer::Client,
};
pub(crate) const PUBLISHER_SESSION: SessionId = SessionId::new(1);
pub(crate) const NAMESPACE_SUBSCRIBER_SESSION: SessionId = SessionId::new(2);
pub(crate) const UPSTREAM_REQUEST_ID: u64 = 42;
pub(crate) const PUBLISHER: UpstreamRequestKey =
    UpstreamRequestKey::new(PUBLISHER_SESSION, UPSTREAM_REQUEST_ID);
pub(crate) const VIEWER: DownstreamRequestKey = DownstreamRequestKey::new(SessionId::new(2), 100);

pub(crate) fn namespaces_and_tracks(peer: SessionPeer) -> NamespaceSubscription {
    NamespaceSubscription {
        interest: NamespaceInterest::NamespacesAndTracks,
        peer,
        forward: true,
        request_id: 0,
    }
}

pub(crate) fn client_subscription(interest: NamespaceInterest) -> NamespaceSubscription {
    NamespaceSubscription {
        interest,
        peer: SessionPeer::Client,
        forward: true,
        request_id: 0,
    }
}

/// Starts the attempt of an upstream SUBSCRIBE to a publisher no test uses, so
/// no lookup skips a publisher for it.
pub(crate) fn start_attempt(
    table: &InMemoryLocalPubSubDirectory,
    entry: &TrackEntry,
    attempt: Attempt,
) -> AttemptId {
    table.start_attempts(
        entry,
        [(PublisherId::Session(SessionId::new(u64::MAX)), attempt)],
    )[0]
}

/// A Standalone FETCH of `track_key()`.
pub(crate) fn standalone_fetch_params(
    start_location: moqt::object::Location,
    end_location: moqt::object::Location,
) -> moqt::fetch::FetchParams {
    moqt::fetch::FetchParams::Standalone {
        track_namespace: ns("ns"),
        track_name: crate::modules::domain::track_key::TrackName::from("track"),
        start_location,
        end_location,
    }
}

pub(crate) fn track_key() -> TrackKey {
    TrackKey::new(ns("ns"), "track")
}

pub(crate) fn delivery_control(forward: bool) -> DeliveryControl {
    DeliveryControl::new(
        128,
        forward,
        &moqt::subscribe::FilterType::LargestObject,
        None,
    )
}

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
        DownstreamRequestKey::new(downstream_session_id, downstream_subscribe_id),
        subscriber_peer,
        subscription,
        delivery_control,
    )
}

/// Registers `VIEWER`, a client subscriber in Forward State 1.
pub(crate) fn register_viewer(
    table: &InMemoryLocalPubSubDirectory,
    track_key: TrackKey,
    joining_location: Option<moqt::object::Location>,
) -> Option<DownstreamRunnerSignals> {
    register_downstream(
        table,
        VIEWER.session_id,
        VIEWER.request_id,
        SessionPeer::Client,
        downstream_subscription(track_key, joining_location),
        delivery_control(true),
    )
}

pub(crate) fn active_upstream(initiator: SubscriptionInitiator) -> ProducerState {
    ProducerState {
        subscription: upstream_subscription(UPSTREAM_REQUEST_ID),
        initiator,
        peer: SessionPeer::Client,
        on_demand: false,
    }
}

pub(crate) fn upstream_carrying(track_properties: moqt::TrackProperties) -> ProducerState {
    ProducerState {
        subscription: upstream_subscription_with(UPSTREAM_REQUEST_ID, |subscription| {
            subscription.track_properties = track_properties;
        }),
        ..active_upstream(SubscriptionInitiator::Subscriber)
    }
}

pub(crate) fn producer_with(state: ProducerState) -> Producer {
    Producer::new(state, IngestTask::idle())
}

/// A producer whose ingest fills `cache`, so what it reports reaches it.
pub(crate) fn producer_caching(
    state: ProducerState,
    cache: Arc<crate::modules::data_plane::cache::track_cache::TrackCache>,
) -> Producer {
    Producer::new(state, IngestTask::idle_caching(cache))
}

pub(crate) fn producer(initiator: SubscriptionInitiator) -> Producer {
    producer_with(active_upstream(initiator))
}

pub(crate) fn upstream_track(initiator: SubscriptionInitiator) -> TrackState {
    let mut upstream_track = TrackState {
        receives_the_track: true,
        ..TrackState::default()
    };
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

pub(crate) async fn upstream_release_context(
    initiator: SubscriptionInitiator,
) -> UpstreamReleaseContext {
    let (repository, recorded) = session_repository_with_upstream_session(PUBLISHER_SESSION).await;
    let ctx = UpstreamReleaseContext {
        table: Arc::new(InMemoryLocalPubSubDirectory::new()),
        forwarder: ControlMessageForwarder {
            repository,
            queues: Default::default(),
        },
        cache_store: Arc::new(TrackCacheStore::new()),
        recorded,
    };
    ctx.feed(PUBLISHER_SESSION, active_upstream(initiator), &ctx.recorded)
        .await;
    ctx
}

impl UpstreamReleaseContext {
    pub(crate) fn relay_context(&self, namespace_routes: Arc<NamespaceRoutes>) -> RelayContext {
        RelayContext {
            directory: self.table.clone(),
            cache_store: self.cache_store.clone(),
            namespace_routes,
            forwarder: self.forwarder.clone(),
            ..RelayContext::for_test(self.forwarder.repository.clone())
        }
    }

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
                subscriber_session_id: SessionId::new(2),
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

pub(crate) fn inter_relay_connection_manager(
    repository: Arc<tokio::sync::Mutex<SessionRepository>>,
) -> Arc<InterRelayConnectionManager> {
    Arc::new(InterRelayConnectionManager::new(
        repository,
        unused_inter_relay_client_config(),
    ))
}

pub(crate) struct DownstreamPublishContext {
    pub(crate) table: Arc<InMemoryLocalPubSubDirectory>,
    pub(crate) namespaces: Arc<NamespaceRegistry>,
    pub(crate) forwarder: ControlMessageForwarder,
    pub(crate) cache_store: Arc<TrackCacheStore>,
    pub(crate) subscriber: RecordedControlMessages,
}

impl DownstreamPublishContext {
    pub(crate) fn relay_context(&self) -> RelayContext {
        RelayContext {
            directory: self.table.clone(),
            namespaces: self.namespaces.clone(),
            cache_store: self.cache_store.clone(),
            forwarder: self.forwarder.clone(),
            ..RelayContext::for_test(self.forwarder.repository.clone())
        }
    }

    pub(crate) async fn wait_registered(&self, request_id: u64) {
        wait_until(|| {
            self.table
                .get_downstream_subscription(DownstreamRequestKey::new(
                    NAMESPACE_SUBSCRIBER_SESSION,
                    request_id,
                ))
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

pub(crate) async fn downstream_publish_context_for(
    peer: SessionPeer,
    table: Arc<InMemoryLocalPubSubDirectory>,
    answer_publish: impl Fn() -> Result<bool, moqt::RequestFailure> + Send + Sync + 'static,
) -> DownstreamPublishContext {
    let (session, subscriber) = mock_session_answering_publish(answer_publish);
    downstream_publish_context_with_session(peer, table, session, subscriber)
}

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
        forwarder: ControlMessageForwarder {
            repository,
            queues: Default::default(),
        },
        cache_store: Arc::new(TrackCacheStore::new()),
        subscriber,
    }
}
