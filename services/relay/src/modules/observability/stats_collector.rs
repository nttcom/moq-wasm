use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use telemetry::relay_stats::{
    ProcessStats, RelaySnapshot, SessionPeer as SnapshotPeer, SessionStats, SubscriptionStats,
    TrackStats,
};

use crate::modules::{
    cascading::inter_relay_connection_manager::InterRelayConnectionManager,
    data_plane::cache::{store::TrackCacheStore, track_cache::IngressCounters},
    directory::{DownstreamSubscriptionState, InMemoryLocalPubSubDirectory},
    domain::{
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::{TrackKey, TrackName, TrackNamespace},
    },
    session::session_repository::{SessionRepository, SessionState},
};

pub(crate) struct StatsSources {
    pub(crate) repo: Arc<tokio::sync::Mutex<SessionRepository>>,
    pub(crate) directory: Arc<InMemoryLocalPubSubDirectory>,
    pub(crate) cache_store: Arc<TrackCacheStore>,
    pub(crate) inter_relay_connection_manager: Arc<InterRelayConnectionManager>,
}

pub(crate) struct StatsCollector {
    relay_id: String,
    sources: StatsSources,
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

impl StatsCollector {
    pub(crate) fn new(relay_id: String, sources: StatsSources) -> Self {
        Self { relay_id, sources }
    }

    pub(crate) async fn collect(&self, timestamp_ms: u64, rss_bytes: Option<u64>) -> RelaySnapshot {
        let (sessions, client_sessions) = {
            let repo = self.sources.repo.lock().await;
            (
                repo.session_states(),
                *repo.client_session_count().borrow() as u64,
            )
        };
        let dialed_relay_ids = self
            .sources
            .inter_relay_connection_manager
            .dialed_relay_ids();
        let upstream_tracks = self.sources.directory.active_upstream_tracks();
        let ingress = self.take_ingress_counters(&upstream_tracks);
        let mut newest_publisher_of: HashMap<&TrackKey, SessionId> = HashMap::new();
        for (publisher_session_id, track_key) in &upstream_tracks {
            newest_publisher_of
                .entry(track_key)
                .and_modify(|newest| *newest = (*newest).max(*publisher_session_id))
                .or_insert(*publisher_session_id);
        }
        let subscription_states = self.sources.directory.downstream_subscription_states();
        let subscriptions = subscription_states
            .into_iter()
            .map(|state| {
                let newest_received = ingress
                    .get(&state.track_key)
                    .and_then(|counters| counters.last_arrival);
                let publisher_session_id = newest_publisher_of.get(&state.track_key).copied();
                subscription_stats(state, publisher_session_id, newest_received)
            })
            .collect();
        let occupancy = self.sources.cache_store.occupancy();
        RelaySnapshot {
            relay_id: self.relay_id.clone(),
            timestamp_ms,
            process: ProcessStats {
                rss_bytes,
                cache_tracks: occupancy.tracks,
                cache_objects: occupancy.objects,
                cache_payload_bytes: occupancy.payload_bytes,
                disk_cache_bytes: occupancy.disk_payload_bytes,
                disk_cache_max_bytes: occupancy.disk_max_bytes,
                client_sessions,
                draining_since_ms: self.sources.directory.draining_since_ms(),
            },
            sessions: sessions
                .into_iter()
                .map(|session| {
                    let dialed_relay_id = dialed_relay_ids.get(&session.session_id).cloned();
                    session_stats(session, dialed_relay_id)
                })
                .collect(),
            tracks: upstream_tracks
                .iter()
                .map(|(publisher_session_id, track_key)| {
                    track_stats(
                        *publisher_session_id,
                        track_key,
                        ingress.get(track_key).copied(),
                    )
                })
                .collect(),
            subscriptions,
        }
    }

    fn take_ingress_counters(
        &self,
        upstream_tracks: &[(SessionId, TrackKey)],
    ) -> HashMap<TrackKey, IngressCounters> {
        let track_keys: HashSet<&TrackKey> = upstream_tracks
            .iter()
            .map(|(_, track_key)| track_key)
            .collect();
        track_keys
            .into_iter()
            .filter_map(|track_key| {
                let cache = self.sources.cache_store.get(track_key)?;
                Some((track_key.clone(), cache.ingress_stats().take()))
            })
            .collect()
    }
}

fn session_stats(session: SessionState, dialed_relay_id: Option<String>) -> SessionStats {
    let SessionState {
        session_id,
        peer,
        app_id,
        peer_setup,
        transport,
        addresses,
    } = session;
    SessionStats {
        session_id: session_id.as_u64(),
        peer: match peer {
            SessionPeer::Client => SnapshotPeer::Client,
            SessionPeer::Relay => SnapshotPeer::Relay,
        },
        app_id,
        moqt_version: peer_setup.as_ref().map(|setup| setup.version.to_string()),
        implementation: peer_setup.and_then(|setup| setup.implementation),
        remote_address: addresses.remote.map(|address| address.to_string()),
        local_ip: addresses.local_ip.map(|ip| ip.to_string()),
        dialed_relay_id,
        rtt_us: micros(transport.rtt),
        current_mtu: transport.current_mtu,
        sent_bytes: transport.sent_bytes,
        sent_packets: transport.sent_packets,
        lost_packets: transport.lost_packets,
        cwnd: transport.cwnd,
        congestion_events: transport.congestion_events,
        sent_stream_data_blocked: transport.sent_stream_data_blocked,
        sent_data_blocked: transport.sent_data_blocked,
        received_stop_sending: transport.received_stop_sending,
        received_bytes: transport.received_bytes,
        received_stream_data_blocked: transport.received_stream_data_blocked,
        received_data_blocked: transport.received_data_blocked,
        received_reset_stream: transport.received_reset_stream,
    }
}

fn track_stats(
    publisher_session_id: SessionId,
    track_key: &TrackKey,
    ingress: Option<IngressCounters>,
) -> TrackStats {
    TrackStats {
        namespace: slash_joined(&track_key.track_namespace),
        name: lossy_name(&track_key.track_name),
        publisher_session_id: publisher_session_id.as_u64(),
        bytes_received: ingress.map_or(0, |counters| counters.bytes_received),
        max_arrival_gap_since_last_snapshot_us: ingress
            .map_or(0, |counters| micros(counters.max_arrival_gap)),
    }
}

fn slash_joined(track_namespace: &TrackNamespace) -> String {
    track_namespace
        .fields()
        .iter()
        .map(|field| String::from_utf8_lossy(field))
        .collect::<Vec<_>>()
        .join("/")
}

fn lossy_name(track_name: &TrackName) -> String {
    String::from_utf8_lossy(track_name.as_bytes()).into_owned()
}

fn subscription_stats(
    state: DownstreamSubscriptionState,
    publisher_session_id: Option<SessionId>,
    newest_received: Option<tokio::time::Instant>,
) -> SubscriptionStats {
    let DownstreamSubscriptionState {
        subscriber_session_id,
        request_id,
        track_key,
        delivery,
    } = state;
    let lag = match (newest_received, delivery.last_sent_received_at) {
        (Some(newest), Some(sent)) => newest.saturating_duration_since(sent),
        _ => Duration::ZERO,
    };
    SubscriptionStats {
        namespace: slash_joined(&track_key.track_namespace),
        name: lossy_name(&track_key.track_name),
        publisher_session_id: publisher_session_id.map_or(0, SessionId::as_u64),
        subscriber_session_id: subscriber_session_id.as_u64(),
        request_id,
        bytes_sent: delivery.bytes_sent,
        streams_reset: delivery.streams_reset,
        datagrams_dropped: delivery.datagrams_dropped,
        lag_behind_newest_received_us: micros(lag),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use bytes::Bytes;
    use telemetry::relay_stats::SessionPeer as SnapshotPeer;

    use super::{StatsCollector, StatsSources};
    use crate::modules::test_support::directory_fixtures::delivery_control;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::test_support::directory_fixtures::register_downstream;
    use crate::modules::test_support::directory_fixtures::unused_inter_relay_client_config;
    use crate::modules::test_support::ns;
    use crate::modules::test_support::relay_harness::fixtures::subscription::upstream_subscription;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        cascading::inter_relay_connection_manager::InterRelayConnectionManager,
        data_plane::cache::store::TrackCacheStore,
        directory::{
            InMemoryLocalPubSubDirectory,
            track::{ProducerState, SubscriptionInitiator},
        },
        domain::{session_id::SessionId, session_peer::SessionPeer, track_key::TrackKey},
        session::session_repository::{NewSession, PeerSetup, SessionRepository},
        test_support::{
            directory_fixtures::producer_with,
            mock_session::{detached_session_repository, mock_session_with_transport_stats},
            relay_harness::fixtures::cached_object::{open_group, stream_object_with_payload},
        },
    };

    const RELAY_ID: &str = "relay-a";

    struct Fixture {
        repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        directory: Arc<InMemoryLocalPubSubDirectory>,
        cache_store: Arc<TrackCacheStore>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                repo: Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                directory: Arc::new(InMemoryLocalPubSubDirectory::new()),
                cache_store: Arc::new(TrackCacheStore::new()),
            }
        }

        fn collector(&self) -> StatsCollector {
            StatsCollector::new(
                RELAY_ID.to_string(),
                StatsSources {
                    repo: self.repo.clone(),
                    directory: self.directory.clone(),
                    cache_store: self.cache_store.clone(),
                    inter_relay_connection_manager: Arc::new(InterRelayConnectionManager::new(
                        self.repo.clone(),
                        unused_inter_relay_client_config(),
                    )),
                },
            )
        }

        async fn add_session(
            &self,
            session_id: SessionId,
            peer: SessionPeer,
            transport: moqt::TransportStats,
        ) {
            self.repo.lock().await.add(NewSession {
                session_id,
                session: mock_session_with_transport_stats(transport),
                session_span: tracing::Span::none(),
                peer,
                verified_token: VerifiedToken::full_access(),
            });
        }

        fn publish(
            &self,
            publisher_session_id: SessionId,
            namespace: &str,
            name: &str,
        ) -> TrackKey {
            let track_key = TrackKey::new(ns(namespace), name);
            self.directory.register_upstream_subscription(
                track_key.clone(),
                publisher_session_id,
                producer_with(ProducerState {
                    subscription: upstream_subscription(0),
                    initiator: SubscriptionInitiator::Publisher,
                    peer: SessionPeer::Client,
                    on_demand: false,
                }),
            );
            track_key
        }
    }

    #[tokio::test]
    async fn the_process_stats_count_the_client_sessions_and_report_the_drain() {
        // Arrange
        let fixture = Fixture::new();
        for (session_id, peer) in [
            (SessionId::new(1), SessionPeer::Client),
            (SessionId::new(2), SessionPeer::Client),
            (SessionId::new(3), SessionPeer::Relay),
        ] {
            fixture
                .add_session(session_id, peer, moqt::TransportStats::default())
                .await;
        }
        fixture.directory.begin_draining(1_000);

        // Act
        let snapshot = fixture.collector().collect(2_000, None).await;

        // Assert
        assert_eq!(snapshot.process.client_sessions, 2);
        assert_eq!(snapshot.process.draining_since_ms, Some(1_000));
    }

    #[tokio::test]
    async fn sessions_carry_their_peer_and_transport_stats() {
        // Arrange
        let fixture = Fixture::new();
        let client_transport = moqt::TransportStats {
            rtt: Duration::from_millis(12),
            lost_packets: 3,
            received_reset_stream: 2,
            ..moqt::TransportStats::default()
        };
        fixture
            .add_session(SessionId::new(1), SessionPeer::Client, client_transport)
            .await;
        fixture
            .add_session(
                SessionId::new(2),
                SessionPeer::Relay,
                moqt::TransportStats::default(),
            )
            .await;

        // Act
        let mut snapshot = fixture.collector().collect(1_000, Some(4_096)).await;

        // Assert
        snapshot.sessions.sort_by_key(|session| session.session_id);
        let [client, relay] = &snapshot.sessions[..] else {
            panic!("expected two sessions, got {:?}", snapshot.sessions);
        };
        assert_eq!(client.peer, SnapshotPeer::Client);
        assert_eq!(client.rtt_us, 12_000);
        assert_eq!(client.lost_packets, 3);
        assert_eq!(client.received_reset_stream, 2);
        assert_eq!(relay.peer, SnapshotPeer::Relay);
        assert_eq!(snapshot.relay_id, RELAY_ID);
        assert_eq!(snapshot.timestamp_ms, 1_000);
        assert_eq!(snapshot.process.rss_bytes, Some(4_096));
    }

    #[tokio::test]
    async fn an_accepted_session_reports_its_draft_and_implementation() {
        // Arrange
        let fixture = Fixture::new();
        fixture.repo.lock().await.add_accepted(
            NewSession {
                session_id: SessionId::new(1),
                session: mock_session_with_transport_stats(moqt::TransportStats::default()),
                session_span: tracing::Span::none(),
                peer: SessionPeer::Client,
                verified_token: VerifiedToken::full_access(),
            },
            PeerSetup::new(moqt::Version::Draft18, Some("moq-wasm-js/1.2.0")),
        );

        // Act
        let snapshot = fixture.collector().collect(1_000, None).await;

        // Assert
        let session = &snapshot.sessions[0];
        assert_eq!(session.moqt_version.as_deref(), Some("draft-18"));
        assert_eq!(session.implementation.as_deref(), Some("moq-wasm-js/1.2.0"));
    }

    #[tokio::test(start_paused = true)]
    async fn tracks_and_subscriptions_report_their_traffic_and_the_delivery_lag() {
        // Arrange
        let fixture = Fixture::new();
        let track_key = fixture.publish(SessionId::new(1), "app/live", "video");
        let cache = fixture
            .cache_store
            .get_or_create(&TrackKey::new(ns("app/live"), "video"));
        let open = open_group(&cache, 0, &[]);
        let first = stream_object_with_payload(0, 0, Bytes::from_static(b"1234"));
        let first_received_at = first.received_at;
        let _ = open.insert(first);
        tokio::time::advance(Duration::from_millis(250)).await;
        let _ = open.insert(stream_object_with_payload(0, 1, Bytes::from_static(b"56")));
        let signals = register_downstream(
            &fixture.directory,
            SessionId::new(9),
            4,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap();
        signals
            .delivery_stats
            .record_object_sent(4, first_received_at);

        // Act
        let snapshot = fixture.collector().collect(1_000, None).await;

        // Assert
        let [track] = &snapshot.tracks[..] else {
            panic!("expected one track, got {:?}", snapshot.tracks);
        };
        assert_eq!(
            (track.namespace.as_str(), track.name.as_str()),
            ("app/live", "video")
        );
        assert_eq!(track.bytes_received, 6);
        assert_eq!(track.max_arrival_gap_since_last_snapshot_us, 250_000);
        let [subscription] = &snapshot.subscriptions[..] else {
            panic!(
                "expected one subscription, got {:?}",
                snapshot.subscriptions
            );
        };
        assert_eq!(
            (subscription.subscriber_session_id, subscription.request_id),
            (9, 4)
        );
        assert_eq!(subscription.publisher_session_id, 1);
        assert_eq!(subscription.bytes_sent, 4);
        assert_eq!(subscription.lag_behind_newest_received_us, 250_000);
        assert_eq!(snapshot.process.cache_objects, 2);
        assert_eq!(snapshot.process.cache_payload_bytes, 6);
    }
}
