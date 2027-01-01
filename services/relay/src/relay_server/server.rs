use std::{sync::Arc, time::Duration};

use moqt::server::{CertificateFiles, ServerConfig};
use tokio::sync::mpsc;

use crate::{
    INTER_RELAY_MAX_CONCURRENT_BIDI_STREAMS, RelayConfig,
    config::{CacheConfig, DiskCacheConfig},
    modules::{
        auth::session_authenticator::SessionAuthenticator,
        cascading::{
            inter_relay_connection_manager::{InterRelayClientConfig, InterRelayConnectionManager},
            namespace_routes::NamespaceRoutes,
            route_registry::{
                NoopRelayRouteRegistry, RedisRelayRouteRegistry, RelayInfo, RelayRouteRegistry,
            },
            watched_namespace_job::WatchedNamespaceJob,
        },
        control_plane::{
            control_message_forwarder::ControlMessageForwarder,
            lost_track_lookup_job::LostTrackLookupJob, relay_context::RelayContext,
            session_workers::SessionWorkers,
            upstream_publisher_resolver::UpstreamPublisherResolver,
        },
        data_plane::cache::{
            disk_cache::{DiskCacheTask, create_directory_without_segments},
            eviction_job::EvictionJob,
            store::TrackCacheStore,
        },
        directory::InMemoryLocalPubSubDirectory,
        domain::session_peer::SessionPeer,
        namespace_registry::NamespaceRegistry,
        observability::{
            relay_token_expiry::RelayTokenExpiryTask,
            stats_collector::{StatsCollector, StatsSources},
            stats_export_task::{StatsExportTask, unix_millis_now},
        },
        session::session_repository::{SessionAdded, SessionRepository},
    },
    relay_server::{
        drain::{drain_client_sessions, withdraw_and_find_staying_relays},
        session_handler::{SessionHandler, SessionIntake},
    },
};

/// An inter-relay connection carries many tracks.
const INTER_RELAY_CONNECTION_RECEIVE_WINDOW: u32 = 128 * 1024 * 1024;

pub(crate) struct DataPlaneConfig {
    pub(crate) cache: CacheConfig,
    pub(crate) disk_cache: Option<DiskCacheConfig>,
    pub(crate) fetch_fill_timeout: Duration,
}

pub(crate) struct RelayServerDeps {
    pub(crate) repo: SessionRepository,
    pub(crate) session_added_receiver: mpsc::UnboundedReceiver<SessionAdded>,
    pub(crate) route_registry: Arc<dyn RelayRouteRegistry>,
    pub(crate) authenticator: SessionAuthenticator,
    pub(crate) inter_relay_client: InterRelayClientConfig,
    pub(crate) versions: Vec<moqt::Version>,
    pub(crate) data_plane: DataPlaneConfig,
    pub(crate) rendezvous_timeout: Duration,
    pub(crate) relay_token_expiry: Option<RelayTokenExpiryTask>,
}

pub struct RelayServer {
    ctx: RelayContext,
    authenticator: Arc<SessionAuthenticator>,
    key_path: String,
    cert_path: String,
    inner_certificate: Option<CertificateFiles>,
    versions: Vec<moqt::Version>,
    _session_workers: SessionWorkers,
    _evict_job: EvictionJob,
    _watched_namespace_job: WatchedNamespaceJob,
    _lost_track_lookup_job: LostTrackLookupJob,
    _disk_cache: Option<DiskCacheTask>,
    relay_token_expiry: Option<RelayTokenExpiryTask>,
}

impl RelayServer {
    pub async fn new_with_config(
        key_path: &str,
        cert_path: &str,
        config: RelayConfig,
    ) -> anyhow::Result<Self> {
        let relay = RelayInfo {
            relay_id: config.relay_id,
            host: config.advertise_host,
            port: config.inner_port,
        };
        // Only a relay with a route registry dials other relays with its token.
        let relay_token_expiry = match (&config.redis_url, &config.auth) {
            (Some(_), Some(auth)) => {
                RelayTokenExpiryTask::run(relay.relay_id.clone(), &auth.relay_token)
            }
            _ => None,
        };
        let (session_added_sender, session_added_receiver) = mpsc::unbounded_channel();
        let repo = SessionRepository::new(session_added_sender);
        let route_registry: Arc<dyn RelayRouteRegistry> = if let Some(redis_url) = config.redis_url
        {
            RedisRelayRouteRegistry::connect(
                &redis_url,
                relay,
                config.public_host,
                repo.client_session_count(),
            )
            .await?
        } else {
            Arc::new(NoopRelayRouteRegistry)
        };
        let authenticator = SessionAuthenticator::from_config(config.auth.as_ref())?;
        if let Some(disk_cache) = &config.disk_cache {
            create_directory_without_segments(&disk_cache.dir).await?;
            tracing::info!(disk_cache_dir = %disk_cache.dir.display(), disk_cache_max_bytes = disk_cache.max_bytes, "disk cache enabled");
        }
        Ok(Self::new_with_deps(
            key_path,
            cert_path,
            RelayServerDeps {
                repo,
                session_added_receiver,
                route_registry,
                authenticator,
                inter_relay_client: InterRelayClientConfig {
                    relay_token: config.auth.map(|auth| auth.relay_token).unwrap_or_default(),
                    certificate_verification: config.inner_certificate_verification,
                    versions: config.moqt_versions.clone(),
                },
                versions: config.moqt_versions,
                data_plane: DataPlaneConfig {
                    cache: config.cache,
                    disk_cache: config.disk_cache,
                    fetch_fill_timeout: config.fetch_fill_timeout,
                },
                rendezvous_timeout: config.rendezvous_timeout,
                relay_token_expiry,
            },
        ))
    }

    pub(crate) fn new_with_deps(key_path: &str, cert_path: &str, deps: RelayServerDeps) -> Self {
        let RelayServerDeps {
            repo,
            session_added_receiver,
            route_registry,
            authenticator,
            inter_relay_client,
            versions,
            data_plane,
            rendezvous_timeout,
            relay_token_expiry,
        } = deps;
        let repo = Arc::new(tokio::sync::Mutex::new(repo));
        let disk_cache = data_plane.disk_cache.map(DiskCacheTask::run);
        let cache_store = Arc::new(TrackCacheStore::with_disk(
            disk_cache.as_ref().map(DiskCacheTask::handle),
            data_plane.cache.memory_cache_bytes,
        ));
        let inter_relay_connection_manager = Arc::new(InterRelayConnectionManager::new(
            repo.clone(),
            inter_relay_client,
        ));
        let upstream_publisher_resolver = Arc::new(UpstreamPublisherResolver::new(
            route_registry.clone(),
            inter_relay_connection_manager.clone(),
        ));
        let directory = Arc::new(InMemoryLocalPubSubDirectory::new());
        let namespaces = Arc::new(NamespaceRegistry::default());
        let namespace_routes = Arc::new(NamespaceRoutes::new(route_registry.clone()));
        let watched_namespace_job =
            WatchedNamespaceJob::run(namespace_routes.clone(), directory.clone());
        let ctx = RelayContext {
            forwarder: ControlMessageForwarder {
                repository: repo,
                queues: Default::default(),
            },
            directory,
            namespaces,
            namespace_routes,
            upstream_publisher_resolver,
            cache_store,
            route_registry,
            inter_relay_connection_manager,
            token_verifier: authenticator.verifier.clone(),
            fetch_fill_timeout: data_plane.fetch_fill_timeout,
            rendezvous_timeout,
        };
        let session_workers = SessionWorkers::run(session_added_receiver, ctx.clone());
        let evict_job = EvictionJob::run(ctx.cache_store.clone(), data_plane.cache);
        let lost_track_lookup_job = LostTrackLookupJob::run(ctx.clone());
        Self {
            ctx,
            authenticator: Arc::new(authenticator),
            key_path: key_path.to_string(),
            cert_path: cert_path.to_string(),
            inner_certificate: None,
            versions,
            _session_workers: session_workers,
            _evict_job: evict_job,
            _watched_namespace_job: watched_namespace_job,
            _lost_track_lookup_job: lost_track_lookup_job,
            _disk_cache: disk_cache,
            relay_token_expiry,
        }
    }

    /// Serves the inner port with `certificate` instead of the client port's,
    /// for relays that reach each other under names a public certificate
    /// cannot carry. `certificate` must name this relay's `advertise_host`.
    pub fn with_inner_certificate(mut self, certificate: CertificateFiles) -> Self {
        self.inner_certificate = Some(certificate);
        self
    }

    fn spawn_transport<T: moqt::TransportProtocol>(
        &self,
        server_config: ServerConfig,
        accepted_peer: SessionPeer,
    ) -> anyhow::Result<SessionHandler> {
        tracing::debug!(
            listen_port = server_config.port,
            session_peer = accepted_peer.kind(),
            supported_versions = ?self.versions,
            "spawning transport handler"
        );
        SessionHandler::run::<T>(
            server_config,
            SessionIntake {
                repo: self.ctx.forwarder.repository.clone(),
                accepted_peer,
                authenticator: self.authenticator.clone(),
            },
        )
    }

    /// Fails when the endpoint cannot bind `port` or load the certificate.
    pub fn spawn_client_transport<T: moqt::TransportProtocol>(
        &self,
        port: u16,
    ) -> anyhow::Result<SessionHandler> {
        self.spawn_transport::<T>(self.client_port_config(port), SessionPeer::Client)
    }

    /// Fails when the endpoint cannot bind `port` or load the certificate.
    pub fn spawn_inner_transport<T: moqt::TransportProtocol>(
        &self,
        port: u16,
    ) -> anyhow::Result<SessionHandler> {
        self.spawn_transport::<T>(self.inner_port_config(port), SessionPeer::Relay)
    }

    fn client_port_config(&self, port: u16) -> ServerConfig {
        ServerConfig {
            port,
            cert_path: self.cert_path.clone(),
            key_path: self.key_path.clone(),
            keep_alive_interval_sec: 15,
            versions: self.versions.clone(),
            max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            connection_receive_window: moqt::DEFAULT_CONNECTION_RECEIVE_WINDOW,
        }
    }

    fn inner_port_config(&self, port: u16) -> ServerConfig {
        let (cert_path, key_path) = match &self.inner_certificate {
            Some(certificate) => (&certificate.cert_path, &certificate.key_path),
            None => (&self.cert_path, &self.key_path),
        };
        ServerConfig {
            cert_path: cert_path.clone(),
            key_path: key_path.clone(),
            max_concurrent_bidi_streams: INTER_RELAY_MAX_CONCURRENT_BIDI_STREAMS,
            connection_receive_window: INTER_RELAY_CONNECTION_RECEIVE_WINDOW,
            ..self.client_port_config(port)
        }
    }

    /// Sends GOAWAY to every client session and resolves once they have all
    /// left or `timeout` has passed, closing the rest with GOAWAY_TIMEOUT.
    /// `timeout` counts from the first GOAWAY, sent up to 3 s after the call.
    /// Stop the client transport's accept loop first, so that no session
    /// arrives after the GOAWAYs were sent.
    pub async fn drain(&self, timeout: Duration) {
        let repository = &self.ctx.forwarder.repository;
        let route_registry = self.ctx.route_registry.as_ref();
        let candidates = withdraw_and_find_staying_relays(repository, route_registry).await;
        self.ctx.directory.begin_draining(unix_millis_now());
        drain_client_sessions(repository, route_registry, &candidates, timeout).await;
    }

    #[cfg(test)]
    pub(crate) async fn go_away_clients(&self, new_session_uri: &str) {
        let clients = self
            .ctx
            .forwarder
            .repository
            .lock()
            .await
            .sessions_with_peer(SessionPeer::Client);
        for (_, session) in clients {
            session.go_away(new_session_uri.to_string()).await.unwrap();
        }
    }

    #[cfg(test)]
    pub(crate) fn cache_store(&self) -> &Arc<TrackCacheStore> {
        &self.ctx.cache_store
    }

    #[cfg(test)]
    pub(crate) fn directory(&self) -> &InMemoryLocalPubSubDirectory {
        &self.ctx.directory
    }

    #[cfg(test)]
    pub(crate) fn namespaces(&self) -> &Arc<NamespaceRegistry> {
        &self.ctx.namespaces
    }

    pub fn spawn_stats_exporter(
        &self,
        relay_id: String,
        event_logger: telemetry_otlp::EventLogger,
        process_gauges: crate::ProcessGauges,
    ) -> StatsExportTask {
        let collector = StatsCollector::new(
            relay_id,
            StatsSources {
                repo: self.ctx.forwarder.repository.clone(),
                directory: self.ctx.directory.clone(),
                cache_store: self.ctx.cache_store.clone(),
                inter_relay_connection_manager: self.ctx.inter_relay_connection_manager.clone(),
            },
        );
        let expires_at = self
            .relay_token_expiry
            .as_ref()
            .map(RelayTokenExpiryTask::expires_at);
        StatsExportTask::run(
            collector,
            event_logger,
            process_gauges.with_relay_token_expiry(expires_at),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc, time::Duration};

    use moqt::{SessionEvent, TerminationErrorCode, server::write_self_signed_cert};

    use crate::{
        config::DEFAULT_RENDEZVOUS_TIMEOUT,
        modules::{
            auth::{
                test_support::{
                    OfferingRelay, relay_server_offering, spawn_relay_and_connect_client,
                },
                verified_token::VerifiedToken,
            },
            cascading::route_registry::NoopRelayRouteRegistry,
            test_support::relay_harness::fixtures::disk_cache::TempDir,
        },
        relay_server::drain::STOP_SIGNAL_SPREAD,
    };

    const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

    fn draft18_relay() -> OfferingRelay {
        relay_server_offering(
            VerifiedToken::full_access(),
            Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft18],
            DEFAULT_RENDEZVOUS_TIMEOUT,
        )
    }

    async fn handshake_trusting(port: u16, trusted_cert_path: PathBuf) -> bool {
        let other_relay = moqt::Endpoint::<moqt::QUIC>::create_client(&moqt::ClientConfig {
            certificate_verification: moqt::CertificateVerification::TrustedCertificates(
                trusted_cert_path,
            ),
            authorization_token: Some("relay-token".to_string().into()),
            versions: vec![moqt::Version::Draft18],
            ..Default::default()
        })
        .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, async {
            other_relay
                .connect(&format!("moqt://127.0.0.1:{port}"))
                .await?
                .await
        })
        .await
        .expect("the handshake should end")
        .is_ok()
    }

    #[tokio::test]
    async fn the_inner_port_takes_more_streams_and_unread_data_than_the_client_port() {
        // Arrange
        let relay = draft18_relay();

        // Act
        let client = relay.server.client_port_config(0);
        let inner = relay.server.inner_port_config(0);

        // Assert
        assert_eq!(client.max_concurrent_bidi_streams, 1_000);
        assert_eq!(client.connection_receive_window, 16 * 1024 * 1024);
        assert_eq!(inner.max_concurrent_bidi_streams, 10_000);
        assert_eq!(inner.connection_receive_window, 128 * 1024 * 1024);
    }

    #[tokio::test]
    async fn the_inner_transport_serves_the_client_certificate_unless_given_its_own() {
        // Arrange
        let relay = draft18_relay();
        let inner = relay.server.spawn_inner_transport::<moqt::QUIC>(0).unwrap();

        // Act
        let trusted = handshake_trusting(inner.local_port, relay.cert_path.clone()).await;

        // Assert
        assert!(trusted);
    }

    #[tokio::test]
    async fn only_the_inner_transport_serves_the_inner_certificate() {
        // Arrange
        let relay = draft18_relay();
        let inner_cert_dir = TempDir::new("inner-certificate");
        let inner_certificate =
            write_self_signed_cert(inner_cert_dir.path(), &["localhost", "127.0.0.1"]).unwrap();
        let inner_cert_path = PathBuf::from(&inner_certificate.cert_path);
        let server = relay.server.with_inner_certificate(inner_certificate);
        let inner = server.spawn_inner_transport::<moqt::QUIC>(0).unwrap();
        let client = server.spawn_client_transport::<moqt::QUIC>(0).unwrap();

        // Act
        let inner_trusted = handshake_trusting(inner.local_port, inner_cert_path.clone()).await;
        let client_trusted = handshake_trusting(client.local_port, inner_cert_path).await;

        // Assert
        assert!(inner_trusted);
        assert!(!client_trusted);
    }

    #[tokio::test]
    async fn the_inner_transport_accepts_the_drafts_relay_moqt_versions_names() {
        // Arrange
        let relay = draft18_relay();
        let inner = relay.server.spawn_inner_transport::<moqt::QUIC>(0).unwrap();
        let other_relay = moqt::Endpoint::<moqt::QUIC>::create_client(&moqt::ClientConfig {
            certificate_verification: moqt::CertificateVerification::Disabled,
            authorization_token: Some("relay-token".to_string().into()),
            versions: vec![moqt::Version::Draft18],
            ..Default::default()
        })
        .unwrap();

        // Act
        let connected = tokio::time::timeout(EVENT_TIMEOUT, async {
            other_relay
                .connect(&format!("moqt://127.0.0.1:{}", inner.local_port))
                .await?
                .await
        })
        .await
        .expect("the handshake should end");

        // Assert: a draft-18-only relay can cascade to it
        assert!(connected.is_ok(), "{:?}", connected.err());
    }

    async fn receive_go_away(client: &moqt::Session) -> String {
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                if let SessionEvent::GoAway(go_away) = client.receive_event().await.unwrap() {
                    return go_away.new_session_uri().to_string();
                }
            }
        })
        .await
        .expect("GOAWAY must reach the client")
    }

    #[tokio::test]
    async fn drain_sends_go_away_and_closes_a_lingering_client_with_goaway_timeout() {
        // Arrange
        let (mut relay, client) = spawn_relay_and_connect_client(VerifiedToken::anonymous()).await;
        relay.handler.stop_accepting();

        let started = tokio::time::Instant::now();

        // Act
        relay.server.drain(Duration::from_millis(200)).await;

        // Assert: no route registry, so the client is told to reuse its URI
        assert!(started.elapsed() >= STOP_SIGNAL_SPREAD);
        assert_eq!(receive_go_away(&client).await, "");
        let close = tokio::time::timeout(EVENT_TIMEOUT, client.closed())
            .await
            .expect("the relay must close the lingering session");
        assert_eq!(close.code, Some(0x10));
    }

    #[tokio::test]
    async fn drain_returns_when_the_client_closes_after_go_away() {
        // Arrange
        let (mut relay, client) = spawn_relay_and_connect_client(VerifiedToken::anonymous()).await;
        relay.handler.stop_accepting();
        let client_leaves = tokio::spawn(async move {
            receive_go_away(&client).await;
            client.close_with_error(TerminationErrorCode::NoError, "migrated");
            client
        });

        // Act
        let drained =
            tokio::time::timeout(EVENT_TIMEOUT, relay.server.drain(Duration::from_secs(30))).await;

        // Assert
        assert!(
            drained.is_ok(),
            "drain must return once the client has left"
        );
        let client = client_leaves.await.unwrap();
        drop(client);
        let idle = tokio::time::timeout(EVENT_TIMEOUT, relay.handler.wait_idle()).await;
        assert!(
            idle.is_ok(),
            "the client endpoint must become idle after the drain"
        );
    }
}
