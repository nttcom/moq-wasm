use moqt::RequestErrorCode;
use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, QUIC, RequestFailure, Session,
    server::{CertificateFiles, write_self_signed_cert},
};

use crate::{
    RelayServer,
    config::{CacheConfig, DEFAULT_FETCH_FILL_TIMEOUT, DEFAULT_RENDEZVOUS_TIMEOUT},
    modules::{
        auth::{
            session_authenticator::SessionAuthenticator,
            token_verifier::{TokenVerifier, VerifyError},
            verified_token::{VerifiedToken, parse_namespace_path},
        },
        cascading::inter_relay_connection_manager::InterRelayClientConfig,
        cascading::route_registry::{NoopRelayRouteRegistry, RelayRouteRegistry},
        session::session_repository::SessionRepository,
        test_support::{
            directory_fixtures::unused_inter_relay_client_config,
            relay_harness::fixtures::disk_cache::TempDir,
        },
    },
    relay_server::{
        server::{DataPlaneConfig, RelayServerDeps},
        session_handler::SessionHandler,
    },
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn app_token(publish: Option<&str>, subscribe: Option<&str>) -> VerifiedToken {
    VerifiedToken {
        app_id: "APP".to_string(),
        publish: publish.map(parse_namespace_path),
        subscribe: subscribe.map(parse_namespace_path),
        is_relay: false,
        expires_at: None,
        relay_id: None,
        unrestricted: false,
    }
}

pub(crate) fn relay_token() -> VerifiedToken {
    VerifiedToken {
        is_relay: true,
        ..app_token(Some(""), Some(""))
    }
}

pub(crate) fn request_error_code(error: impl Into<anyhow::Error>) -> RequestErrorCode {
    let error = error.into();
    match error.downcast_ref::<RequestFailure>() {
        Some(RequestFailure::Rejected { code, .. }) => *code,
        _ => panic!("expected a request rejection, got {error:?}"),
    }
}

pub(crate) enum StubOutcome {
    Verified(VerifiedToken),
    Unauthorized,
    Unavailable,
}

pub(crate) struct StubVerifier(pub(crate) StubOutcome);

#[async_trait]
impl TokenVerifier for StubVerifier {
    async fn verify(&self, _token: &str) -> Result<VerifiedToken, VerifyError> {
        match &self.0 {
            StubOutcome::Verified(token) => Ok(token.clone()),
            StubOutcome::Unauthorized => {
                Err(VerifyError::Unauthorized("invalid_signature".to_string()))
            }
            StubOutcome::Unavailable => Err(VerifyError::Unavailable(anyhow::anyhow!(
                "connection refused"
            ))),
        }
    }
}

pub(crate) struct RunningRelay {
    pub(crate) port: u16,
    pub(crate) server: RelayServer,
    pub(crate) handler: SessionHandler,
    pub(crate) cert_path: PathBuf,
    _cert_dir: TempDir,
}

pub(crate) async fn spawn_relay_with_verifier(token: VerifiedToken) -> RunningRelay {
    spawn_relay(token, Arc::new(NoopRelayRouteRegistry)).await
}

pub(crate) const TEST_VERSIONS: &[moqt::Version] = &[moqt::Version::Draft18];

pub(crate) async fn spawn_relay(
    token: VerifiedToken,
    route_registry: Arc<dyn RelayRouteRegistry>,
) -> RunningRelay {
    spawn_relay_offering(token, route_registry, TEST_VERSIONS)
}

pub(crate) fn spawn_draft18_relay(token: VerifiedToken) -> RunningRelay {
    spawn_relay_offering(
        token,
        Arc::new(NoopRelayRouteRegistry),
        &[moqt::Version::Draft18],
    )
}

pub(crate) fn spawn_relay_offering(
    token: VerifiedToken,
    route_registry: Arc<dyn RelayRouteRegistry>,
    versions: &[moqt::Version],
) -> RunningRelay {
    spawn_relay_offering_with_rendezvous(
        token,
        route_registry,
        versions,
        DEFAULT_RENDEZVOUS_TIMEOUT,
    )
}

pub(crate) fn spawn_relay_offering_with_rendezvous(
    token: VerifiedToken,
    route_registry: Arc<dyn RelayRouteRegistry>,
    versions: &[moqt::Version],
    rendezvous_timeout: Duration,
) -> RunningRelay {
    serve_clients(relay_server_offering(
        token,
        route_registry,
        versions,
        rendezvous_timeout,
    ))
}

fn serve_clients(relay: OfferingRelay) -> RunningRelay {
    let OfferingRelay {
        server,
        cert_path,
        cert_dir,
    } = relay;
    let handler = server.spawn_client_transport::<QUIC>(0).unwrap();
    RunningRelay {
        port: handler.local_port,
        server,
        handler,
        cert_path,
        _cert_dir: cert_dir,
    }
}

pub(crate) struct OfferingRelay {
    pub(crate) server: RelayServer,
    pub(crate) cert_path: PathBuf,
    pub(crate) cert_dir: TempDir,
}

pub(crate) fn relay_server_offering(
    token: VerifiedToken,
    route_registry: Arc<dyn RelayRouteRegistry>,
    versions: &[moqt::Version],
    rendezvous_timeout: Duration,
) -> OfferingRelay {
    let authenticator = SessionAuthenticator {
        verifier: Arc::new(StubVerifier(StubOutcome::Verified(token))),
        disabled: false,
    };
    relay_server_authenticating(
        authenticator,
        route_registry,
        versions,
        rendezvous_timeout,
        unused_inter_relay_client_config(),
    )
}

/// A relay that dials other relays without checking their certificates.
pub(crate) fn spawn_relay_dialing(
    token: VerifiedToken,
    route_registry: Arc<dyn RelayRouteRegistry>,
) -> RunningRelay {
    let authenticator = SessionAuthenticator {
        verifier: Arc::new(StubVerifier(StubOutcome::Verified(token))),
        disabled: false,
    };
    serve_clients(relay_server_authenticating(
        authenticator,
        route_registry,
        TEST_VERSIONS,
        DEFAULT_RENDEZVOUS_TIMEOUT,
        InterRelayClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            ..unused_inter_relay_client_config()
        },
    ))
}

pub(crate) fn spawn_relay_without_authentication() -> RunningRelay {
    serve_clients(relay_server_authenticating(
        SessionAuthenticator::from_config(None).unwrap(),
        Arc::new(NoopRelayRouteRegistry),
        TEST_VERSIONS,
        DEFAULT_RENDEZVOUS_TIMEOUT,
        unused_inter_relay_client_config(),
    ))
}

fn relay_server_authenticating(
    authenticator: SessionAuthenticator,
    route_registry: Arc<dyn RelayRouteRegistry>,
    versions: &[moqt::Version],
    rendezvous_timeout: Duration,
    inter_relay_client: InterRelayClientConfig,
) -> OfferingRelay {
    let cert_dir = TempDir::new("auth-test");
    let CertificateFiles {
        cert_path,
        key_path,
    } = write_self_signed_cert(cert_dir.path(), &["localhost", "127.0.0.1"]).unwrap();
    let (session_added_sender, session_added_receiver) = tokio::sync::mpsc::unbounded_channel();
    let server = RelayServer::new_with_deps(
        &key_path,
        &cert_path,
        RelayServerDeps {
            repo: SessionRepository::new(session_added_sender),
            session_added_receiver,
            route_registry,
            authenticator,
            inter_relay_client,
            versions: versions.to_vec(),
            data_plane: DataPlaneConfig {
                cache: CacheConfig::default(),
                disk_cache: None,
                fetch_fill_timeout: DEFAULT_FETCH_FILL_TIMEOUT,
            },
            rendezvous_timeout,
        },
    );
    OfferingRelay {
        server,
        cert_path: PathBuf::from(&cert_path),
        cert_dir,
    }
}

pub(crate) fn client_endpoint(authorization_token: Option<String>) -> Endpoint<QUIC> {
    client_endpoint_offering(
        authorization_token,
        &[moqt::Version::Draft18, moqt::Version::Draft23],
    )
}

fn client_endpoint_offering(
    authorization_token: Option<String>,
    versions: &[moqt::Version],
) -> Endpoint<QUIC> {
    Endpoint::<QUIC>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        authorization_token: authorization_token.map(Into::into),
        follow_go_away: false,
        versions: versions.to_vec(),
        max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        max_filter_ranges: 0,
    })
    .unwrap()
}

pub(crate) async fn spawn_relay_and_connect_client(
    token: VerifiedToken,
) -> (RunningRelay, Session) {
    let relay = spawn_relay_with_verifier(token).await;
    let client = connect_client(&relay).await;
    (relay, client)
}

pub(crate) async fn connect_client(relay: &RunningRelay) -> Session {
    connect(relay.port, client_endpoint(Some("jwt".to_string()))).await
}

pub(crate) async fn connect_draft18_client(relay: &RunningRelay) -> Session {
    let endpoint = client_endpoint_offering(Some("jwt".to_string()), &[moqt::Version::Draft18]);
    connect(relay.port, endpoint).await
}

pub(crate) async fn connect_draft23_client(relay: &RunningRelay) -> Session {
    let endpoint = client_endpoint_offering(Some("jwt".to_string()), &[moqt::Version::Draft23]);
    connect(relay.port, endpoint).await
}

pub(crate) async fn connect(port: u16, endpoint: Endpoint<QUIC>) -> Session {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        endpoint
            .connect(&format!("moqt://127.0.0.1:{port}"))
            .await?
            .await
    })
    .await
    .expect("handshake timed out")
    .expect("handshake failed")
}
