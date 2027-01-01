use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use moqt::CertificateVerification;
use telemetry_otlp::{Dependency, Outcome, counted_dependency_call};
use tracing::Instrument;

use crate::{
    INTER_RELAY_MAX_CONCURRENT_BIDI_STREAMS,
    logging::relay_hostname,
    modules::{
        auth::verified_token::VerifiedToken,
        cascading::route_registry::RelayInfo,
        domain::{
            session_id::{SessionId, generate_session_id},
            session_peer::SessionPeer,
        },
        session::session_repository::{NewSession, SessionRepository},
    },
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct InterRelayClientConfig {
    pub(crate) relay_token: String,
    pub(crate) certificate_verification: CertificateVerification,
    pub(crate) versions: Vec<moqt::Version>,
}

#[derive(Default)]
pub(crate) struct RelayDial {
    pub(crate) lock: tokio::sync::Mutex<()>,
    failures: AtomicU64,
}

pub(crate) struct InterRelayConnectionManager {
    repo: Arc<tokio::sync::Mutex<SessionRepository>>,
    client_config: InterRelayClientConfig,
    sessions: DashMap<String, SessionId>,
    dials: DashMap<String, Arc<RelayDial>>,
}

impl InterRelayConnectionManager {
    pub(crate) fn new(
        repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        client_config: InterRelayClientConfig,
    ) -> Self {
        Self {
            repo,
            client_config,
            sessions: DashMap::new(),
            dials: DashMap::new(),
        }
    }

    pub(crate) fn dialed_relay_ids(&self) -> HashMap<SessionId, String> {
        self.sessions
            .iter()
            .map(|entry| (*entry.value(), entry.key().clone()))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn record_dialed(&self, relay_id: &str, session_id: SessionId) {
        self.sessions.insert(relay_id.to_string(), session_id);
    }

    /// A test that holds its lock holds every dial of the relay.
    pub(crate) fn dial_of(&self, relay_id: &str) -> Arc<RelayDial> {
        self.dials.entry(relay_id.to_string()).or_default().clone()
    }

    pub(crate) async fn get_or_connect(&self, relay: &RelayInfo) -> anyhow::Result<SessionId> {
        let dial = self.dial_of(&relay.relay_id);
        let failures_before = dial.failures.load(Ordering::Relaxed);
        let _dialing = dial.lock.lock().await;
        let dialed = self.sessions.get(&relay.relay_id).map(|entry| *entry);
        if let Some(session_id) = dialed
            && self.repo.lock().await.has_session(session_id)
        {
            return Ok(session_id);
        }
        if dial.failures.load(Ordering::Relaxed) != failures_before {
            anyhow::bail!(
                "the dial of relay {} this request waited for failed",
                relay.relay_id
            );
        }
        let dialed =
            counted_dependency_call(Dependency::Relay, self.dial(relay), |dialed| match dialed {
                Ok(_) => Outcome::Ok,
                Err(error) if moqt::refuses_token(error) => Outcome::Refused,
                Err(_) => Outcome::Error,
            })
            .await;
        dialed.inspect_err(|_| {
            dial.failures.fetch_add(1, Ordering::Relaxed);
        })
    }

    async fn dial(&self, relay: &RelayInfo) -> anyhow::Result<SessionId> {
        let session_id = generate_session_id();
        let relay_hostname = relay_hostname();
        let session_span = tracing::info_span!(
            parent: None,
            "relay.inter_relay.session",
            peer_relay_id = %relay.relay_id,
            session_id = session_id.as_u64(),
            session_peer = "relay",
            relay_hostname = %relay_hostname,
            peer_relay_host = %relay.host,
            peer_relay_port = relay.port,
            moqt_version = tracing::field::Empty,
        );
        // quinn spawns the endpoint driver in the span current at creation, which
        // would hold the dialing request's span open for the endpoint's lifetime.
        let endpoint = session_span.in_scope(|| {
            moqt::Endpoint::<moqt::QUIC>::create_client(&moqt::ClientConfig {
                certificate_verification: self.client_config.certificate_verification.clone(),
                authorization_token: Some(self.client_config.relay_token.clone().into()),
                implementation: env!("CARGO_PKG_NAME").to_string(),
                follow_go_away: false,
                versions: self.client_config.versions.clone(),
                max_concurrent_bidi_streams: INTER_RELAY_MAX_CONCURRENT_BIDI_STREAMS,
            })
        })?;
        let session = tokio::time::timeout(CONNECT_TIMEOUT, async {
            endpoint
                .connect(&format!("moqt://{}:{}", relay.host, relay.port))
                .await?
                .await
        })
        .instrument(session_span.clone())
        .await
        .map_err(|_| anyhow::anyhow!("timed out connecting relay {}", relay.relay_id))??;

        self.repo.lock().await.add(NewSession {
            session_id,
            session: Box::new(session),
            session_span,
            peer: SessionPeer::Relay,
            verified_token: VerifiedToken {
                relay_id: Some(relay.relay_id.clone()),
                ..VerifiedToken::full_access()
            },
        });
        self.sessions.insert(relay.relay_id.clone(), session_id);
        tracing::info!(
            peer_relay_id = %relay.relay_id,
            peer_relay_host = %relay.host,
            peer_relay_port = relay.port,
            session_id = session_id.as_u64(),
            "inter-relay QUIC session established"
        );
        Ok(session_id)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use moqt::server::write_self_signed_cert;
    use telemetry_otlp::testing::take_dependency_calls;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::config::DEFAULT_RENDEZVOUS_TIMEOUT;
    use crate::modules::{
        auth::test_support::{
            TEST_VERSIONS, app_token, relay_server_offering, spawn_relay_with_verifier,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        test_support::{
            closed_spans::ClosedSpans, event_spans::EventSpans,
            mock_session::detached_session_repository,
            relay_harness::fixtures::disk_cache::TempDir,
        },
    };

    fn manager_trusting(trusted_cert_path: PathBuf) -> InterRelayConnectionManager {
        manager_offering(trusted_cert_path, TEST_VERSIONS)
    }

    fn manager_offering(
        trusted_cert_path: PathBuf,
        versions: &[moqt::Version],
    ) -> InterRelayConnectionManager {
        InterRelayConnectionManager::new(
            Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
            InterRelayClientConfig {
                relay_token: "relay-token".to_string(),
                certificate_verification: CertificateVerification::TrustedCertificates(
                    trusted_cert_path,
                ),
                versions: versions.to_vec(),
            },
        )
    }

    fn relay_info(port: u16) -> RelayInfo {
        RelayInfo {
            relay_id: "relay-1".to_string(),
            host: "127.0.0.1".to_string(),
            port,
        }
    }

    #[tokio::test]
    async fn the_request_that_dials_a_relay_closes_while_the_session_lives() {
        // Arrange
        let closed_spans = ClosedSpans::default();
        let _default = telemetry_otlp::testing::set_default(
            tracing_subscriber::registry().with(closed_spans.clone()),
        );
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
        let manager = manager_trusting(relay.cert_path.clone());
        let request_span = tracing::info_span!("relay.publish_namespace");

        // Act
        manager
            .get_or_connect(&relay_info(relay.port))
            .instrument(request_span.clone())
            .await
            .unwrap();
        drop(request_span);

        // Assert
        assert!(
            closed_spans.contains("relay.publish_namespace"),
            "closed spans: {:?}",
            closed_spans.names()
        );
    }

    #[tokio::test]
    async fn requests_that_need_the_same_relay_at_once_share_one_session() {
        // Arrange
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
        let manager = manager_trusting(relay.cert_path.clone());
        let relay_info = relay_info(relay.port);

        // Act
        let (first, second) = tokio::join!(
            manager.get_or_connect(&relay_info),
            manager.get_or_connect(&relay_info)
        );

        // Assert
        assert_eq!(first.unwrap(), second.unwrap());
    }

    #[tokio::test]
    async fn a_relay_whose_certificate_is_not_trusted_is_not_dialed() {
        // Arrange
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
        let other_cert_dir = TempDir::new("inter-relay-untrusted");
        let other_cert =
            write_self_signed_cert(other_cert_dir.path(), &["localhost", "127.0.0.1"]).unwrap();
        let manager = manager_trusting(PathBuf::from(other_cert.cert_path));

        take_dependency_calls();

        // Act
        let result = manager.get_or_connect(&relay_info(relay.port)).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("invalid peer certificate"), "{error}");
        assert!(manager.dialed_relay_ids().is_empty());
        assert_eq!(
            take_dependency_calls(),
            [(Dependency::Relay, Outcome::Error)]
        );
    }

    #[tokio::test]
    async fn a_dial_whose_relay_token_the_other_relay_refuses_is_counted_as_refused() {
        for version in [moqt::Version::Draft14, moqt::Version::Draft18] {
            // Arrange: the inter-relay port refuses a token that is not a relay's
            let other = relay_server_offering(
                app_token(Some(""), Some("")),
                Arc::new(NoopRelayRouteRegistry),
                &[version],
                DEFAULT_RENDEZVOUS_TIMEOUT,
            );
            let inner = other.server.spawn_inner_transport::<moqt::QUIC>(0).unwrap();
            let manager = manager_offering(other.cert_path.clone(), &[version]);
            take_dependency_calls();

            // Act
            let dialed = manager.get_or_connect(&relay_info(inner.local_port)).await;

            // Assert
            assert!(dialed.is_err(), "{version:?}");
            assert_eq!(
                take_dependency_calls(),
                [(Dependency::Relay, Outcome::Refused)],
                "{version:?}: {dialed:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_dial_given_up_before_the_relay_answers_is_counted_as_an_error() {
        // Arrange: a port that reads nothing and answers nothing
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let other_cert_dir = TempDir::new("inter-relay-silent");
        let cert =
            write_self_signed_cert(other_cert_dir.path(), &["localhost", "127.0.0.1"]).unwrap();
        let manager = manager_trusting(PathBuf::from(cert.cert_path));
        let relay = relay_info(silent.local_addr().unwrap().port());
        take_dependency_calls();

        // Act
        let dialed =
            tokio::time::timeout(Duration::from_millis(100), manager.get_or_connect(&relay)).await;

        // Assert
        assert!(dialed.is_err());
        assert_eq!(
            take_dependency_calls(),
            [(Dependency::Relay, Outcome::Error)]
        );
    }

    #[tokio::test]
    async fn a_request_that_waited_for_a_failed_dial_does_not_dial_again() {
        // Arrange: a relay whose certificate the manager does not trust
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
        let other_cert_dir = TempDir::new("inter-relay-shared-failure");
        let other_cert =
            write_self_signed_cert(other_cert_dir.path(), &["localhost", "127.0.0.1"]).unwrap();
        let manager = manager_trusting(PathBuf::from(other_cert.cert_path));
        let relay_info = relay_info(relay.port);

        // Act
        let (dialing, waiting) = tokio::join!(
            manager.get_or_connect(&relay_info),
            manager.get_or_connect(&relay_info)
        );

        // Assert
        let dialing = format!("{:#}", dialing.unwrap_err());
        let waiting = format!("{:#}", waiting.unwrap_err());
        assert!(dialing.contains("invalid peer certificate"), "{dialing}");
        assert!(waiting.contains("waited for failed"), "{waiting}");
    }

    #[tokio::test]
    async fn a_relay_dials_another_in_the_drafts_it_is_configured_with() {
        // Arrange: the other relay accepts draft-18 only
        let event_spans = EventSpans::default();
        let _default = telemetry_otlp::testing::set_default(
            tracing_subscriber::registry().with(event_spans.clone()),
        );
        let other = relay_server_offering(
            VerifiedToken::full_access(),
            Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft18],
            DEFAULT_RENDEZVOUS_TIMEOUT,
        );
        let inner = other.server.spawn_inner_transport::<moqt::QUIC>(0).unwrap();
        let manager = manager_offering(
            other.cert_path.clone(),
            &[moqt::Version::Draft18, moqt::Version::Draft14],
        );

        // Act
        let dialed = tokio::time::timeout(
            Duration::from_secs(5),
            manager.get_or_connect(&relay_info(inner.local_port)),
        )
        .await
        .expect("the dial should end");

        // Assert: the dialed session's span names the draft
        let session_id = dialed.unwrap();
        let session_span = manager.repo.lock().await.session_span(session_id).unwrap();
        session_span.in_scope(|| tracing::info!("in the dialed session"));
        let event = event_spans.events_of("in the dialed session").remove(0);
        assert_eq!(event.root_span_fields["moqt_version"], "draft-18");
    }
}
