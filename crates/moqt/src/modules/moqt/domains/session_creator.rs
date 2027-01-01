use std::{pin::pin, sync::Arc};

use anyhow::Context;
use tracing::{Instrument, Span};

use crate::TerminationErrorCode;
use crate::modules::executor::{self, BoxFuture, MaybeSend, MaybeSync};
use crate::modules::moqt::domains::connection::{Connection, Lineage};
use crate::modules::moqt::domains::endpoint::AuthorizationTokenSource;
use crate::modules::moqt::domains::session::{Follow, Session};
use crate::modules::moqt::domains::session_context::SessionContext;
use crate::modules::moqt::domains::session_events::{self, SessionEventSender};
use crate::modules::moqt::protocol::TransportProtocol;
use crate::modules::moqt::version::{self, ClientSetupInput, ControlReceiver, Version};
use crate::modules::transport::accept_error::AcceptError;
use crate::modules::transport::connect_target::{ClientTransport, ConnectTarget};
use crate::modules::transport::connect_timing::{ConnectPhase, ConnectTiming};
use crate::modules::transport::max_ledger_objects;
use crate::modules::transport::transport_connection::BoxedConnection;
use crate::modules::transport::transport_connection::TransportClose;
use crate::modules::transport::transport_connection_creator::TransportConnectionCreator;
use std::time::Duration;

use crate::{Connecting, server::Accepting, server::Handshake};

const CLOSE_REASON_TIMEOUT: Duration = Duration::from_secs(1);
/// QUIC's idle timeout does not end the handshake of a peer that answers
/// keep-alives but withholds the WebTransport CONNECT.
const TRANSPORT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Nor does it end a connection whose peer never sends CLIENT_SETUP. The wait
/// includes the client's token provider, which runs once the transport is open.
const CLIENT_SETUP_TIMEOUT: Duration = setup_timeout(Duration::from_secs(10));
/// Nor a client's wait for SERVER_SETUP from a server that answers keep-alives
/// but not CLIENT_SETUP: 30 s, as long as quinn's default idle timeout and the
/// WebSocket client's `DIAL_TIMEOUT`.
const SERVER_SETUP_TIMEOUT: Duration = setup_timeout(Duration::from_secs(30));

/// The deadline tests wait on the real clock: pausing tokio's clock over QUIC
/// would race quinn's timers and UDP delivery.
const fn setup_timeout(production: Duration) -> Duration {
    if cfg!(test) {
        Duration::from_secs(2)
    } else {
        production
    }
}

#[derive(Debug, thiserror::Error)]
#[error("peer closed the connection before SERVER_SETUP (code {code}: {reason})")]
pub(crate) struct SetupRejected {
    pub(crate) version: Version,
    pub(crate) code: u32,
    pub(crate) reason: String,
}

impl SetupRejected {
    pub(crate) fn refuses_token(&self) -> bool {
        [
            TerminationErrorCode::Unauthorized,
            TerminationErrorCode::ExpiredAuthToken,
        ]
        .into_iter()
        .any(|code| self.version.termination_code(code) == self.code)
    }
}

/// Takes the error of awaiting the [`Connecting`] of
/// [`Endpoint::connect`](crate::Endpoint::connect). True when the server closed
/// the connection before SERVER_SETUP arrived with UNAUTHORIZED or
/// EXPIRED_AUTH_TOKEN (draft-14 §13.1.1, draft-18 §15.10.1). False for a
/// [`ConnectError`](crate::client::ConnectError), which has its own variant.
pub fn refuses_token(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<SetupRejected>()
        .is_some_and(SetupRejected::refuses_token)
}

fn connect_span(url: &str) -> Span {
    let span = tracing::info_span!(
        parent: None,
        "moqt.session.connect",
        url = %url,
        outcome = tracing::field::Empty,
    );
    span.follows_from(Span::current());
    span
}

fn log_connect_failure(target: &ConnectTarget, error: &anyhow::Error) {
    tracing::warn!(
        url = %target.url,
        error = %format!("{error:#}"),
        "session connect failed"
    );
}

fn dial_transport(target: &ConnectTarget) -> &'static str {
    match target.transport {
        ClientTransport::Quic => "QUIC",
        ClientTransport::WebTransport => "WebTransport",
        ClientTransport::WebSocket => "WebSocket",
    }
}

pub(crate) struct SessionCreator<T: TransportProtocol> {
    pub(crate) transport_creator: T::ConnectionCreator,
    pub(crate) authorization_token: Option<AuthorizationTokenSource>,
    implementation: String,
    pub(crate) follow_go_away: bool,
    pub(super) web_socket_head_start: Option<Duration>,
    pub(crate) versions: Vec<Version>,
    /// The endpoint's `max_concurrent_bidi_streams`. It sizes the duplicate
    /// checkers of a session on either side. On the accepting side only, it
    /// also bounds the requests a draft-14 peer keeps open, as draft-18's
    /// streams do.
    max_concurrent_bidi_streams: u32,
}

pub(crate) trait ClientEndpoint: MaybeSend + MaybeSync {
    fn authorization_token(&self) -> Option<&AuthorizationTokenSource>;

    fn yields_new_token(self: Arc<Self>) -> BoxFuture<bool>;

    fn connect(
        self: Arc<Self>,
        url: String,
        lineage: Lineage,
        event_sender: SessionEventSender,
    ) -> BoxFuture<anyhow::Result<(Connection, ControlReceiver)>>;

    fn wait_idle(self: Arc<Self>) -> BoxFuture<()>;
}

impl<T: TransportProtocol> ClientEndpoint for SessionCreator<T> {
    fn authorization_token(&self) -> Option<&AuthorizationTokenSource> {
        self.authorization_token.as_ref()
    }

    fn yields_new_token(self: Arc<Self>) -> BoxFuture<bool> {
        Box::pin(async move {
            match &self.authorization_token {
                Some(source) => source.yields_new_token().await,
                None => false,
            }
        })
    }

    fn connect(
        self: Arc<Self>,
        url: String,
        lineage: Lineage,
        event_sender: SessionEventSender,
    ) -> BoxFuture<anyhow::Result<(Connection, ControlReceiver)>> {
        Box::pin(async move {
            let target = ConnectTarget::parse(&url)?;
            let connect_span = connect_span(&url);
            let transport_conn = self.open_transport_for(&target, &connect_span).await?;
            let (connection, control_receiver) = self
                .set_up_in(connect_span, transport_conn, &target, lineage, event_sender)
                .await?;
            Ok((connection, control_receiver))
        })
    }

    fn wait_idle(self: Arc<Self>) -> BoxFuture<()> {
        Box::pin(async move { self.transport_creator.wait_idle().await })
    }
}

impl<T: TransportProtocol> SessionCreator<T> {
    pub(crate) fn new(
        transport_creator: T::ConnectionCreator,
        authorization_token: Option<AuthorizationTokenSource>,
        implementation: String,
        follow_go_away: bool,
        versions: Vec<Version>,
        max_concurrent_bidi_streams: u32,
    ) -> Self {
        Self {
            transport_creator,
            authorization_token,
            implementation,
            follow_go_away,
            web_socket_head_start: T::ConnectionCreator::WEB_SOCKET_HEAD_START,
            versions,
            max_concurrent_bidi_streams,
        }
    }

    pub(crate) async fn create_new_connection(
        self: &Arc<Self>,
        url: &str,
    ) -> anyhow::Result<Connecting> {
        let target = ConnectTarget::parse(url)?;
        let connect_span = connect_span(url);
        let transport_conn = self.open_transport_for(&target, &connect_span).await?;
        let creator = self.clone();
        let url = url.to_string();
        let handshake = async move {
            let (event_sender, event_receiver) = session_events::channel();
            let (connection_event_sender, follow) = if creator.follow_go_away {
                let (connection_event_sender, connection_events) = session_events::channel();
                let follow = Follow {
                    reconnect: creator.clone(),
                    url,
                    connection_events,
                };
                (connection_event_sender, Some(follow))
            } else {
                (event_sender.clone(), None)
            };
            let (connection, control_receiver) = creator
                .set_up_in(
                    connect_span,
                    transport_conn,
                    &target,
                    Lineage::first(creator.follow_go_away),
                    connection_event_sender,
                )
                .await?;
            let session = Session::new(
                control_receiver,
                SessionContext::new(connection, event_sender, creator.follow_go_away)
                    .with_max_ledger_objects(max_ledger_objects(
                        creator.max_concurrent_bidi_streams,
                    )),
                event_receiver,
                follow,
                Some(creator.clone()),
                Span::current(),
            );
            tracing::info!("session established");
            Ok(session)
        };
        Ok(Box::pin(handshake))
    }

    /// Opens the transport outside `connect_span`: quinn runs a connection's
    /// driver in the span current when it connects, which would hold the
    /// connect span open for as long as the connection lives. The
    /// "transport connected" event uses `in_scope` rather than `parent:`
    /// because the browser's telemetry attaches a log to the current span.
    async fn open_transport_for(
        &self,
        target: &ConnectTarget,
        connect_span: &Span,
    ) -> anyhow::Result<BoxedConnection> {
        let mut connect = ConnectTiming::connect();
        let opened = self.open_transport(target, &mut connect).await;
        match &opened {
            Ok(connection) => connect_span.in_scope(|| {
                let transport = connection.negotiated_protocol().transport_name();
                connect.set_transport(transport);
                if let Some(remote) = connection.addresses().remote {
                    connect.set_remote_address(remote);
                }
                connect.finish(&opened);
                #[cfg(target_arch = "wasm32")]
                tracing::info!(
                    transport,
                    remote_address = ?connection.addresses().remote,
                    "transport connected"
                )
            }),
            Err(error) => {
                connect_span.record("outcome", "failed");
                connect_span.in_scope(|| {
                    connect.finish(&opened);
                    log_connect_failure(target, error)
                });
            }
        }
        opened
    }

    async fn set_up_in(
        &self,
        connect_span: Span,
        transport_conn: BoxedConnection,
        target: &ConnectTarget,
        lineage: Lineage,
        event_sender: SessionEventSender,
    ) -> anyhow::Result<(Connection, ControlReceiver)> {
        let set_up = self
            .set_up(transport_conn, target, lineage, event_sender)
            .instrument(connect_span.clone())
            .await;
        let outcome = match &set_up {
            Ok(_) => "ok",
            Err(error) if error.downcast_ref::<SetupRejected>().is_some() => "rejected",
            Err(_) => "failed",
        };
        connect_span.record("outcome", outcome);
        if let Err(error) = &set_up {
            connect_span.in_scope(|| log_connect_failure(target, error));
        }
        set_up
    }

    async fn open_transport(
        &self,
        target: &ConnectTarget,
        connect: &mut ConnectTiming,
    ) -> anyhow::Result<BoxedConnection> {
        let head_start = self
            .web_socket_head_start
            .filter(|_| target.web_socket_fallback().is_some());
        let Some(head_start) = head_start else {
            connect.enter(ConnectPhase::Transport);
            let attempt = connect.attempt(dial_transport(target));
            let (attempt, connection) = self.dial(target, attempt).await?;
            connect.take_over(attempt);
            return Ok(connection);
        };
        if !target.is_resolved() {
            connect.enter(ConnectPhase::Dns);
        }
        let target = target.clone().resolved().await?;
        let web_socket = target
            .web_socket_fallback()
            .expect("a target that falls back still does once resolved");
        connect.enter(ConnectPhase::Transport);
        self.race(&target, &web_socket, head_start, connect).await
    }

    async fn dial(
        &self,
        target: &ConnectTarget,
        mut attempt: ConnectTiming,
    ) -> anyhow::Result<(ConnectTiming, BoxedConnection)> {
        let dialed = self
            .transport_creator
            .create_new_transport(target, &mut attempt)
            .await;
        attempt.complete(&dialed);
        match dialed {
            Ok(connection) => Ok((attempt, connection)),
            Err(error) => {
                drop(attempt);
                Err(error)
            }
        }
    }

    async fn race(
        &self,
        target: &ConnectTarget,
        web_socket: &ConnectTarget,
        head_start: Duration,
        connect: &mut ConnectTiming,
    ) -> anyhow::Result<BoxedConnection> {
        let primary_attempt = connect.attempt(dial_transport(target));
        let mut primary = pin!(self.dial(target, primary_attempt));
        let early_failure = match executor::timeout(head_start, primary.as_mut()).await {
            Ok(Ok((attempt, connection))) => {
                connect.take_over(attempt);
                return Ok(connection);
            }
            Ok(Err(error)) => Some(error),
            Err(()) => None,
        };
        let fallback_attempt = connect.attempt(dial_transport(web_socket));
        let mut fallback = pin!(self.dial(web_socket, fallback_attempt));
        let primary_error = match early_failure {
            Some(error) => error,
            None => tokio::select! {
                biased;
                result = primary.as_mut() => match result {
                    Ok((attempt, connection)) => {
                        connect.take_over(attempt);
                        return Ok(connection);
                    }
                    Err(error) => error,
                },
                result = fallback.as_mut() => match result {
                    Ok((attempt, connection)) => {
                        connect.take_over(attempt);
                        tracing::warn!(
                            url = %target.url,
                            fallback_url = %web_socket.url,
                            "WebSocket won the transport race"
                        );
                        return Ok(connection);
                    }
                    Err(web_socket_error) => {
                        return match primary.await {
                            Ok((attempt, connection)) => {
                                connect.take_over(attempt);
                                Ok(connection)
                            }
                            Err(error) => Err(Self::both_failed(
                                target,
                                &error,
                                web_socket,
                                &web_socket_error,
                            )),
                        };
                    }
                },
            },
        };
        match fallback.await {
            Ok((attempt, connection)) => {
                connect.take_over(attempt);
                tracing::warn!(
                    url = %target.url,
                    fallback_url = %web_socket.url,
                    error = %format!("{primary_error:#}"),
                    "falling back to WebSocket"
                );
                Ok(connection)
            }
            Err(web_socket_error) => Err(Self::both_failed(
                target,
                &primary_error,
                web_socket,
                &web_socket_error,
            )),
        }
    }

    fn both_failed(
        target: &ConnectTarget,
        error: &anyhow::Error,
        web_socket: &ConnectTarget,
        web_socket_error: &anyhow::Error,
    ) -> anyhow::Error {
        anyhow::anyhow!(
            "{} failed: {error:#}; {} failed: {web_socket_error:#}",
            target.url,
            web_socket.url
        )
    }

    async fn set_up(
        &self,
        transport_conn: BoxedConnection,
        target: &ConnectTarget,
        lineage: Lineage,
        event_sender: SessionEventSender,
    ) -> anyhow::Result<(Connection, ControlReceiver)> {
        let token = match &self.authorization_token {
            Some(source) => Some(
                source
                    .token()
                    .await
                    .context("the authorization token provider failed")?,
            ),
            None => None,
        };
        let input = ClientSetupInput {
            authorization_token: token.as_deref(),
            implementation: &self.implementation,
            target,
        };
        let connecting = version::connect(&transport_conn, &self.versions, &input);
        let (control, control_receiver) = match executor::timeout(SERVER_SETUP_TIMEOUT, connecting)
            .await
        {
            Ok(Ok(established)) => established,
            Ok(Err(error)) => {
                return Err(
                    Self::explain_rejected_setup(&transport_conn, &self.versions, error).await,
                );
            }
            Err(()) => {
                close_timed_out_setup(&transport_conn, &self.versions, "SERVER_SETUP timed out")
                    .await?;
                anyhow::bail!("the server sent no SERVER_SETUP within {SERVER_SETUP_TIMEOUT:?}")
            }
        };
        Ok((
            Connection::new(transport_conn, control, false, lineage, event_sender),
            control_receiver,
        ))
    }

    async fn explain_rejected_setup(
        transport_conn: &BoxedConnection,
        versions: &[Version],
        error: anyhow::Error,
    ) -> anyhow::Error {
        let Ok(version) = version::negotiated_version(transport_conn, versions) else {
            return error;
        };
        match executor::timeout(CLOSE_REASON_TIMEOUT, transport_conn.closed()).await {
            Ok(TransportClose {
                code: Some(code),
                reason,
            }) => error.context(SetupRejected {
                version,
                code,
                reason,
            }),
            _ => error,
        }
    }

    pub(crate) async fn accept_new_connection(&self) -> Result<Accepting, AcceptError> {
        let transport_accepting = self.transport_creator.accept_new_transport().await?;
        let versions = self.versions.clone();
        let max_open_peer_requests = self.max_concurrent_bidi_streams;
        let handshake = async move {
            let transport_conn =
                executor::timeout(TRANSPORT_HANDSHAKE_TIMEOUT, transport_accepting)
                    .await
                    .map_err(|()| anyhow::anyhow!("the transport handshake timed out"))??;
            let setup = accept_setup(&transport_conn, &versions).await?;
            Ok(Handshake {
                transport_connection: transport_conn,
                setup,
                max_open_peer_requests,
            })
        };
        Ok(Box::pin(handshake))
    }
}

async fn accept_setup(
    transport_conn: &BoxedConnection,
    accepted: &[Version],
) -> anyhow::Result<version::ServerHandshake> {
    if let Ok(setup) = executor::timeout(
        CLIENT_SETUP_TIMEOUT,
        version::accept(transport_conn, accepted),
    )
    .await
    {
        return setup;
    }
    close_timed_out_setup(transport_conn, accepted, "CLIENT_SETUP timed out").await?;
    anyhow::bail!("the peer sent no CLIENT_SETUP within {CLIENT_SETUP_TIMEOUT:?}")
}

async fn close_timed_out_setup(
    transport_conn: &BoxedConnection,
    versions: &[Version],
    reason: &str,
) -> anyhow::Result<()> {
    let version = version::negotiated_version(transport_conn, versions)?;
    close_setup(
        transport_conn,
        version,
        TerminationErrorCode::ControlMessageTimeout,
        reason,
    )
    .await;
    Ok(())
}

pub(crate) async fn close_setup(
    transport_conn: &BoxedConnection,
    version: Version,
    code: TerminationErrorCode,
    reason: &str,
) {
    transport_conn.close(version.termination_code(code), reason);
    // WebTransport sends the code only while the connection outlives the
    // close, as in `Handshake::reject`.
    let _closed = executor::timeout(CLOSE_REASON_TIMEOUT, transport_conn.closed()).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::{
        AuthorizationTokenSource, CertificateVerification, ClientConfig, Endpoint, NATIVE, Session,
        TerminationErrorCode,
        modules::{
            moqt::{
                control_plane::{
                    constants::MOQ_TRANSPORT_VERSION,
                    control_messages::messages::parameters::authorization_token::AuthorizationToken,
                },
                domains::connection::WireRequestId,
                version::application_protocols,
            },
            test_support::{
                Captured, DRAFTS, HANDSHAKE_TIMEOUT, TEST_VERSIONS, WEB_SOCKET_ONLY,
                capture_telemetry, client_with_config, connect_sessions_from, connected_sessions,
                insecure_client_config, native_client, native_client_with_config,
                self_signed_server_config, silent_quic_peer, slow_udp_path,
                spawn_connected_native_sessions, spawn_native_server,
                spawn_native_server_handshake, spawn_native_server_handshake_offering,
                spawn_server, udp_blocked_server, within,
            },
        },
    };

    fn falling_back_client() -> Endpoint<NATIVE> {
        native_client_with_config(ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            follow_go_away: false,
            ..ClientConfig::default()
        })
    }

    fn refusing_server(name: &str) -> u16 {
        let server = Endpoint::<NATIVE>::create_server(&self_signed_server_config(name)).unwrap();
        let port = server.local_port().unwrap();
        server.refuse_new_connections();
        tokio::spawn(async move { while server.accept().await.is_ok() {} });
        port
    }

    fn accept_sessions(
        server: Endpoint<WEB_SOCKET_ONLY>,
    ) -> tokio::sync::mpsc::UnboundedReceiver<Session> {
        let (session_sender, session_receiver) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(accepting) = server.accept().await {
                let session = accepting
                    .await
                    .unwrap()
                    .accept(&tracing::Span::current())
                    .await
                    .unwrap();
                if session_sender.send(session).is_err() {
                    return;
                }
            }
        });
        session_receiver
    }

    #[tokio::test]
    async fn a_moqt_url_falls_back_to_web_socket_when_quic_gets_no_answer() {
        // Arrange
        let blocked = udp_blocked_server("fallback-moqt");
        let mut accepted = accept_sessions(blocked.server);
        let client = falling_back_client().with_web_socket_head_start(Duration::from_millis(100));

        // Act
        let session = within(async {
            client
                .connect(&format!("moqt://127.0.0.1:{}", blocked.port))
                .await?
                .await
        })
        .await
        .unwrap();
        let server_session = within(accepted.recv()).await.unwrap();

        // Assert
        assert_eq!(session.url_scheme(), "wss");
        assert_eq!(server_session.url_scheme(), "wss");
    }

    #[tokio::test]
    async fn an_https_url_falls_back_to_web_socket_when_web_transport_gets_no_answer() {
        // Arrange
        let blocked = udp_blocked_server("fallback-https");
        let mut accepted = accept_sessions(blocked.server);
        let client = falling_back_client().with_web_socket_head_start(Duration::from_millis(100));

        // Act
        let session = within(async {
            client
                .connect(&format!("https://127.0.0.1:{}/moq", blocked.port))
                .await?
                .await
        })
        .await
        .unwrap();

        // Assert
        assert_eq!(session.url_scheme(), "wss");
        within(accepted.recv()).await.unwrap();
    }

    #[tokio::test]
    async fn quic_that_opens_after_its_head_start_still_beats_a_web_socket_that_does_not() {
        // Arrange
        let (server_port, accept) = spawn_native_server("race-quic-wins");
        let path = slow_udp_path(server_port, Duration::from_millis(300)).await;
        let client = falling_back_client().with_web_socket_head_start(Duration::from_millis(50));

        // Act
        let session = within(async {
            client
                .connect(&format!("moqt://127.0.0.1:{}", path.port))
                .await?
                .await
        })
        .await
        .unwrap();

        // Assert
        assert_eq!(session.url_scheme(), "moqt");
        within(accept).await.unwrap();
    }

    #[tokio::test]
    async fn both_failures_are_reported_when_web_socket_fails_too() {
        // Arrange
        let port = refusing_server("fallback-both-fail");
        let client = falling_back_client();

        // Act
        let error = within(client.connect(&format!("moqt://127.0.0.1:{port}")))
            .await
            .err()
            .expect("the server refuses both");

        // Assert
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!("moqt://127.0.0.1:{port} failed")),
            "{message}"
        );
        assert!(
            message.contains(&format!("wss://127.0.0.1:{port}/ failed")),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_transport_that_fails_to_open_is_logged_in_the_connect_span() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let port = refusing_server("connect-failure-log-transport");
        let client = falling_back_client();

        // Act
        let _ = within(client.connect(&format!("moqt://127.0.0.1:{port}"))).await;

        // Assert: the error includes the wss:// fallback's failure
        let logged = telemetry.events("session connect failed");
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0].span(), Some("moqt.session.connect"));
        assert!(
            logged[0]
                .field("error")
                .is_some_and(|error| error.contains(&format!("wss://127.0.0.1:{port}/ failed"))),
            "{:?}",
            logged[0].field("error")
        );
    }

    fn logged_over<'a>(logged: &'a [Captured], transport: &str) -> &'a Captured {
        logged
            .iter()
            .find(|event| event.field("transport") == Some(transport))
            .unwrap_or_else(|| panic!("nothing was logged over {transport}"))
    }

    #[tokio::test]
    async fn a_dial_and_its_accept_log_the_same_attempt_id_and_their_phases() {
        // Arrange: the long head start keeps the fallback from dialing
        let (telemetry, _guard) = capture_telemetry();
        for (transport, scheme, path, dial_phases, accept_phases) in [
            (
                "QUIC",
                "moqt",
                "",
                &["quic_handshake_ms"][..],
                &["quic_handshake_ms"][..],
            ),
            (
                "WebTransport",
                "https",
                "/moq",
                &["quic_handshake_ms", "web_transport_connect_ms"][..],
                &[
                    "quic_handshake_ms",
                    "web_transport_accept_ms",
                    "web_transport_respond_ms",
                ][..],
            ),
            (
                "WebSocket",
                "wss",
                "/moq",
                &[
                    "dns_ms",
                    "tcp_connect_ms",
                    "tls_handshake_ms",
                    "web_socket_upgrade_ms",
                    "qmux_setup_ms",
                ][..],
                &["tls_handshake_ms", "web_socket_upgrade_ms", "qmux_setup_ms"][..],
            ),
        ] {
            let (port, accept) = spawn_native_server(&format!("connect-timing-{scheme}"));
            let client = falling_back_client().with_web_socket_head_start(HANDSHAKE_TIMEOUT);

            // Act
            connect_sessions_from(
                &client,
                &format!("{scheme}://127.0.0.1:{port}{path}"),
                accept,
            )
            .await
            .unwrap();

            // Assert
            let accepts = telemetry.events("transport accept finished");
            let accepted = logged_over(&accepts, transport);
            let connects = telemetry.events("transport connected");
            let connected = logged_over(&connects, transport);
            assert_eq!(connected.level(), Some(tracing::Level::INFO));
            assert_eq!(connected.span(), Some("moqt.session.connect"));
            assert_eq!(connected.field("outcome"), Some("ok"));
            assert_eq!(connected.field("pending_phase"), None, "{transport}");
            assert_eq!(connected.field("pending_phase_ms"), None, "{transport}");
            assert!(connected.field("connect_id").is_some(), "{transport}");
            assert!(
                connected.field("connect_attempt_id").is_some(),
                "{transport}"
            );
            assert!(
                connected
                    .field("start_offset_ms")
                    .is_some_and(|offset| offset.parse::<u64>().is_ok()),
                "{transport}"
            );
            assert!(connected.field("remote_address").is_some(), "{transport}");
            assert_eq!(
                connected.field("connect_attempt_id"),
                accepted.field("connect_attempt_id"),
                "{transport}"
            );
            assert_eq!(accepted.level(), Some(tracing::Level::INFO));
            for (logged, phases) in [(connected, dial_phases), (accepted, accept_phases)] {
                assert_eq!(logged.field("outcome"), Some("ok"), "{transport}");
                assert_eq!(logged.field("pending_phase"), None, "{transport}");
                assert_eq!(logged.field("pending_phase_ms"), None, "{transport}");
                for phase in phases {
                    assert!(logged.field(phase).is_some(), "{transport} {phase}");
                }
            }
            assert!(accepted.field("remote_address").is_some(), "{transport}");
            let info_connected = telemetry
                .events("transport connected")
                .into_iter()
                .filter(|event| {
                    event.field("transport") == Some(transport)
                        && event.level() == Some(tracing::Level::INFO)
                })
                .count();
            assert_eq!(info_connected, 1, "{transport}");
        }
        assert!(telemetry.events("transport attempt finished").is_empty());
    }

    #[tokio::test]
    async fn the_attempt_that_loses_the_race_is_logged_as_cancelled() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let blocked = udp_blocked_server("connect-timing-race");
        let _accepted = accept_sessions(blocked.server);
        let client = falling_back_client().with_web_socket_head_start(Duration::from_millis(100));

        // Act
        let _session = within(async {
            client
                .connect(&format!("https://127.0.0.1:{}/moq", blocked.port))
                .await?
                .await
        })
        .await
        .unwrap();

        // Assert
        let attempts = telemetry.events("transport attempt finished");
        let primary = logged_over(&attempts, "WebTransport");
        assert_eq!(primary.level(), Some(tracing::Level::INFO));
        assert_eq!(primary.field("outcome"), Some("cancelled"));
        assert_eq!(primary.field("pending_phase"), Some("quic_handshake"));
        let pending_ms = primary
            .field("pending_phase_ms")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let elapsed_ms = primary.field("elapsed_ms").unwrap().parse::<u64>().unwrap();
        assert!(pending_ms > 0 && pending_ms <= elapsed_ms);
        assert_eq!(primary.field("quic_handshake_ms"), None);
        assert!(
            attempts
                .iter()
                .all(|event| event.field("transport") != Some("WebSocket"))
        );
        let connects = telemetry.events("transport connected");
        let connected = logged_over(&connects, "WebSocket");
        assert_eq!(connected.level(), Some(tracing::Level::INFO));
        assert_eq!(connected.field("outcome"), Some("ok"));
        assert!(primary.field("connect_id").is_some());
        assert_eq!(primary.field("connect_id"), connected.field("connect_id"));
        assert_ne!(
            primary.field("connect_attempt_id"),
            connected.field("connect_attempt_id")
        );
        let fallback_start: u64 = connected.field("start_offset_ms").unwrap().parse().unwrap();
        assert!(fallback_start >= 100, "{fallback_start}");
        assert!(telemetry.events("transport connect finished").is_empty());
    }

    #[tokio::test]
    async fn attempts_that_fail_are_logged_with_the_phase_they_failed_in() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let port = refusing_server("connect-timing-failed");
        let client = falling_back_client();

        // Act
        let _ = within(client.connect(&format!("moqt://127.0.0.1:{port}"))).await;

        // Assert
        let attempts = telemetry.events("transport attempt finished");
        for (transport, phase) in [
            ("QUIC", "quic_handshake"),
            ("WebSocket", "web_socket_upgrade"),
        ] {
            let attempt = logged_over(&attempts, transport);
            assert_eq!(attempt.level(), Some(tracing::Level::INFO), "{transport}");
            assert_eq!(attempt.field("outcome"), Some("failed"), "{transport}");
            assert_eq!(attempt.field("pending_phase"), Some(phase), "{transport}");
            assert!(attempt.field("pending_phase_ms").is_some(), "{transport}");
            assert!(attempt.field("error").is_some(), "{transport}");
        }
        let connects = telemetry.events("transport connect finished");
        assert_eq!(connects[0].level(), Some(tracing::Level::DEBUG));
        assert_eq!(connects[0].field("outcome"), Some("failed"));
        assert!(connects[0].field("error").is_some());
        assert!(connects[0].field("dns_ms").is_some()); // resolving before the race is timed
    }

    #[tokio::test]
    async fn a_dropped_connect_is_logged_as_cancelled() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let silent = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("moqt://127.0.0.1:{}", silent.local_addr().unwrap().port());
        let client = falling_back_client().with_web_socket_head_start(HANDSHAKE_TIMEOUT);

        // Act
        let timed_out =
            tokio::time::timeout(Duration::from_millis(100), client.connect(&url)).await;

        // Assert
        assert!(timed_out.is_err());
        for (message, phase, level) in [
            (
                "transport attempt finished",
                "quic_handshake",
                tracing::Level::INFO,
            ),
            (
                "transport connect finished",
                "transport",
                tracing::Level::DEBUG,
            ),
        ] {
            let logged = telemetry.events(message);
            assert_eq!(logged.len(), 1, "{message}");
            assert_eq!(logged[0].level(), Some(level), "{message}");
            assert_eq!(logged[0].field("outcome"), Some("cancelled"));
            assert_eq!(logged[0].field("pending_phase"), Some(phase));
            assert_eq!(logged[0].field("error"), None, "{message}");
        }
    }

    #[tokio::test]
    async fn a_tcp_connect_and_close_to_the_web_socket_listener_logs_no_info() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (port, accept) = spawn_native_server_handshake("websocket-probe-close");

        // Act: a readiness probe connects to TCP and closes before TLS
        drop(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap(),
        );

        // Assert
        let accepted = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let events = telemetry.events("transport accept finished");
                if !events.is_empty() {
                    return events;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the WebSocket listener logs the failed accept");
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].level(), Some(tracing::Level::DEBUG));
        assert_eq!(accepted[0].field("transport"), Some("WebSocket"));
        assert_eq!(accepted[0].field("pending_phase"), Some("tls_handshake"));
        assert!(accepted[0].field("error").is_some());
        assert!(accepted[0].field("remote_address").is_some());
        assert!(
            telemetry
                .events("transport accept finished")
                .iter()
                .all(|event| event.level() != Some(tracing::Level::INFO))
        );
        accept.abort();
    }

    #[tokio::test]
    async fn a_server_accepts_the_authority_and_path_of_a_moqt_url() {
        for version in DRAFTS {
            // Arrange
            let (port, accept) = spawn_server("connect-with-path", version);
            let client = client_with_config(insecure_client_config(), version);

            // Act
            let connected = connect_sessions_from(
                &client,
                &format!("moqt://localhost:{port}/moq|x?room=1&t={{a}}"),
                accept,
            )
            .await;

            // Assert
            connected.unwrap();
        }
    }

    #[tokio::test]
    async fn connect_sends_authorization_token_in_client_setup() {
        // Arrange
        let (port, accept) = spawn_native_server_handshake("client-setup-with-token");
        let url = format!("moqt://127.0.0.1:{port}");
        let client = tokio::spawn(async move {
            native_client_with_config(ClientConfig {
                certificate_verification: CertificateVerification::Disabled,
                authorization_token: Some("jwt".to_string().into()),
                follow_go_away: false,
                ..ClientConfig::default()
            })
            .connect(&url)
            .await?
            .await
        });

        // Act
        let handshake = within(accept).await.unwrap();

        // Assert
        assert_eq!(
            handshake.authorization_tokens(),
            [AuthorizationToken::use_value_utf8("jwt")]
        );
        client.abort();
    }

    #[tokio::test]
    async fn connect_sends_the_token_the_provider_returns() {
        // Arrange
        let (port, accept) = spawn_native_server_handshake("client-setup-token-provider");
        let url = format!("moqt://127.0.0.1:{port}");
        let client = tokio::spawn(async move {
            native_client_with_config(ClientConfig {
                authorization_token: Some(AuthorizationTokenSource::provider(|| async {
                    Ok("fresh-jwt".to_string())
                })),
                certificate_verification: CertificateVerification::Disabled,
                ..ClientConfig::default()
            })
            .connect(&url)
            .await?
            .await
        });

        // Act
        let handshake = within(accept).await.unwrap();

        // Assert
        assert_eq!(
            handshake.authorization_tokens(),
            [AuthorizationToken::use_value_utf8("fresh-jwt")]
        );
        client.abort();
    }

    #[tokio::test]
    async fn a_failing_token_provider_fails_the_connect() {
        // Arrange
        let (port, _accept) = spawn_native_server_handshake("client-setup-token-provider-error");
        let url = format!("moqt://127.0.0.1:{port}");
        let endpoint = native_client_with_config(ClientConfig {
            authorization_token: Some(AuthorizationTokenSource::provider(|| async {
                anyhow::bail!("token backend unreachable")
            })),
            certificate_verification: CertificateVerification::Disabled,
            ..ClientConfig::default()
        });

        // Act
        let result = within(async { endpoint.connect(&url).await?.await }).await;

        // Assert
        let Err(error) = result else {
            panic!("expected the connect to fail");
        };
        assert!(
            format!("{error:#}").contains("token backend unreachable"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn connect_without_token_sends_no_authorization_token() {
        // Arrange
        let (port, accept) = spawn_native_server_handshake("client-setup-without-token");
        let url = format!("moqt://127.0.0.1:{port}");
        let client = tokio::spawn(async move { native_client().connect(&url).await?.await });

        // Act
        let handshake = within(accept).await.unwrap();

        // Assert
        assert!(handshake.authorization_tokens().is_empty());
        client.abort();
    }

    #[tokio::test]
    async fn client_request_ids_are_even_from_zero_and_server_ids_odd_from_one() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("request-id-parity", version).await;
            let client_context = client.publisher().session;
            let server_context = server.publisher().session;

            // Act
            let client_ids = [
                client_context.connection().control.take_request_id().await,
                client_context.connection().control.take_request_id().await,
            ]
            .map(WireRequestId::get);
            let server_ids = [
                server_context.connection().control.take_request_id().await,
                server_context.connection().control.take_request_id().await,
            ]
            .map(WireRequestId::get);

            // Assert
            assert_eq!(client_ids, [0, 2]);
            assert_eq!(server_ids, [1, 3]);
        }
    }

    async fn connect_to_a_rejecting_server(name: &str) -> anyhow::Error {
        let (port, accept) = spawn_native_server_handshake(name);
        let url = format!("moqt://127.0.0.1:{port}");
        let client = tokio::spawn(async move { native_client().connect(&url).await?.await });
        let handshake = within(accept).await.unwrap();
        handshake
            .reject(TerminationErrorCode::Unauthorized, "bad token")
            .await;
        let Err(error) = within(client).await.unwrap() else {
            panic!("expected the handshake to be rejected");
        };
        error
    }

    #[tokio::test]
    async fn a_rejected_client_setup_reports_the_peer_close_code_and_reason() {
        // Act
        let error = connect_to_a_rejecting_server("session-creator-rejected-setup").await;

        // Assert
        assert!(
            format!("{error:#}").contains("code 2: bad token"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn the_connect_span_closes_with_ok_while_the_session_lives() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();

        // Act
        let (_client, _server) =
            spawn_connected_native_sessions("session-creator-connect-span").await;

        // Assert
        let spans = telemetry.closed_spans("moqt.session.connect");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].field("outcome"), Some("ok"));
    }

    #[tokio::test]
    async fn the_connect_span_records_when_the_transport_opened_and_client_setup_was_sent() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();

        // Act
        let (_client, _server) =
            spawn_connected_native_sessions("session-creator-connect-events").await;

        // Assert
        let connected = telemetry.events("transport connected");
        assert_eq!(connected.len(), 1);
        assert_eq!(connected[0].span(), Some("moqt.session.connect"));
        assert_eq!(connected[0].field("transport"), Some("QUIC"));
        let client_setup = telemetry.events("CLIENT_SETUP sent");
        assert_eq!(client_setup[0].span(), Some("moqt.session.connect"));
    }

    #[tokio::test]
    async fn each_side_logs_the_setup_it_sends_and_receives() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let version = MOQ_TRANSPORT_VERSION.to_string();

        // Act
        let (_client, _server) =
            spawn_connected_native_sessions("session-creator-setup-logs").await;

        // Assert
        for (message, field) in [
            ("CLIENT_SETUP sent", "supported_versions"),
            ("CLIENT_SETUP received", "supported_versions"),
            ("SERVER_SETUP sent", "selected_version"),
            ("SERVER_SETUP received", "selected_version"),
        ] {
            let logged = telemetry.events(message);
            assert_eq!(logged.len(), 1, "{message}");
            assert!(
                logged[0]
                    .field(field)
                    .is_some_and(|value| value.contains(&version)),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn a_rejected_client_setup_ends_the_connect_span_as_rejected() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();

        // Act
        connect_to_a_rejecting_server("session-creator-rejected-connect-span").await;

        // Assert
        let spans = telemetry.closed_spans("moqt.session.connect");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].field("outcome"), Some("rejected"));
    }

    #[tokio::test]
    async fn a_rejected_client_setup_is_logged_in_the_connect_span() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();

        // Act
        connect_to_a_rejecting_server("connect-failure-log-setup").await;

        // Assert
        let logged = telemetry.events("session connect failed");
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0].span(), Some("moqt.session.connect"));
        assert!(
            logged[0]
                .field("error")
                .is_some_and(|error| error.contains("bad token")),
            "{:?}",
            logged[0].field("error")
        );
    }

    #[tokio::test]
    async fn a_peer_stalling_its_web_transport_handshake_does_not_hold_back_the_next_connection() {
        // Arrange: the server spawns every `Accepting`, as the relay does
        let server =
            Endpoint::<NATIVE>::create_server(&self_signed_server_config("accept-stalled-peer"))
                .unwrap();
        let port = server.local_port().unwrap();
        let (session_sender, mut session_receiver) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(accepting) = server.accept().await {
                let session_sender = session_sender.clone();
                tokio::spawn(async move {
                    let Ok(handshake) = accepting.await else {
                        return;
                    };
                    let session = handshake.accept(&tracing::Span::current()).await;
                    let _ = session_sender.send(session);
                });
            }
        });
        let _stalled = within(silent_quic_peer(port, web_transport_quinn::ALPN)).await;

        // Act
        let session = within(async {
            native_client()
                .connect(&format!("moqt://127.0.0.1:{port}"))
                .await?
                .await
        })
        .await;

        // Assert
        session.unwrap();
        within(session_receiver.recv()).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_peer_that_sends_no_client_setup_is_closed_after_the_deadline() {
        // Arrange: the server waits for the control stream
        let server =
            Endpoint::<NATIVE>::create_server(&self_signed_server_config("accept-silent-peer"))
                .unwrap();
        let port = server.local_port().unwrap();
        let accepting = tokio::spawn(async move { server.accept().await.unwrap().await.err() });
        let silent = within(silent_quic_peer(
            port,
            application_protocols(TEST_VERSIONS).unwrap().quic_alpns[0],
        ))
        .await;

        // Act
        let error =
            tokio::time::timeout(super::CLIENT_SETUP_TIMEOUT + HANDSHAKE_TIMEOUT, accepting)
                .await
                .expect("the server still waits for CLIENT_SETUP")
                .unwrap();
        let closed = silent.closed().await;

        // Assert: the peer sees CONTROL_MESSAGE_TIMEOUT (0x11)
        let error = error.expect("a peer without CLIENT_SETUP was accepted");
        assert!(
            format!("{error:#}").contains("no CLIENT_SETUP"),
            "{error:#}"
        );
        let quinn::ConnectionError::ApplicationClosed(close) = closed else {
            panic!("expected an application close, got {closed:?}");
        };
        assert_eq!(close.error_code, quinn::VarInt::from_u32(0x11));
    }

    #[tokio::test]
    async fn a_server_that_sends_no_server_setup_fails_the_connect_after_the_deadline() {
        for version in DRAFTS {
            // Arrange: the server reads CLIENT_SETUP and never answers it
            let (port, accept) =
                spawn_native_server_handshake_offering("connect-silent-server", &[version]);
            let url = format!("moqt://127.0.0.1:{port}");
            let client = tokio::spawn(async move {
                client_with_config(insecure_client_config(), version)
                    .connect(&url)
                    .await?
                    .await
            });
            let _handshake = within(accept).await.unwrap();

            // Act
            let result =
                tokio::time::timeout(super::SERVER_SETUP_TIMEOUT + HANDSHAKE_TIMEOUT, client)
                    .await
                    .expect("the client still waits for SERVER_SETUP")
                    .unwrap();

            // Assert
            let Err(error) = result else {
                panic!("a server without SERVER_SETUP was connected");
            };
            assert!(
                format!("{error:#}").contains("no SERVER_SETUP"),
                "{error:#}"
            );
        }
    }
}
