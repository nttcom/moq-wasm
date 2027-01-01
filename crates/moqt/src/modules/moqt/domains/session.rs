use std::{sync::Arc, time::Duration};

use anyhow::{Context, bail};
use tokio::sync::watch;
use tracing::Span;

use crate::Publisher;
use crate::Subscriber;
use crate::modules::executor;
use crate::modules::moqt::control_plane::constants::TerminationErrorCode;
use crate::modules::moqt::control_plane::control_messages::messages::go_away::GoAway;
use crate::modules::moqt::control_plane::enums::SessionEvent;
use crate::modules::moqt::domains::endpoint::AuthorizationTokenSource;
use crate::modules::moqt::domains::session_context::SessionContext;
use crate::modules::moqt::domains::session_creator::ClientEndpoint;
use crate::modules::moqt::domains::session_events::SessionEventReceiver;
use crate::modules::moqt::domains::token_claims::TokenClaimsReader;
use crate::modules::moqt::names::TrackNamespace;
use crate::modules::moqt::runtime::tasks::connection_tasks::ConnectionTasks;
use crate::modules::moqt::version::{ControlReceiver, Notification, Version};
use crate::modules::transport::{
    application_protocol::NegotiatedProtocol,
    transport_addresses::TransportAddresses,
    transport_connection::TransportClose,
    transport_stats::{TransferredBytes, TransportStats},
};

mod held_namespace_ends;
mod migration_task;

const CLOSE_ACKNOWLEDGEMENT_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) use migration_task::Follow;
use migration_task::MigrationTask;

/// The low-level event stream and connection driver for a MoQT endpoint.
///
/// With `follow_go_away`, this handle can span several MoQT sessions. Each
/// connection owns its wire request IDs and track aliases. Requests carried
/// to a new connection keep their logical IDs.
///
/// Use [`crate::client::Session`] to let the client dispatch events. A caller
/// that drives this session directly must read its events itself.
pub struct Session {
    inner: Arc<SessionContext>,
    session_span: Span,
    event_receiver: tokio::sync::Mutex<SessionEventReceiver>,
    _driver: Driver,
    closed: Option<watch::Receiver<Option<TransportClose>>>,
    endpoint: Option<Arc<dyn ClientEndpoint>>,
    peer_implementation: Option<String>,
}

enum Driver {
    Fixed { _tasks: ConnectionTasks },
    Following { _task: MigrationTask },
}

impl Session {
    // On wasm32 the browser transport is !Send, but the context is shared with
    // the native build, where the tasks run on a multi-threaded executor.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn new(
        control_receiver: ControlReceiver,
        inner: SessionContext,
        event_receiver: SessionEventReceiver,
        follow: Option<Follow>,
        endpoint: Option<Arc<dyn ClientEndpoint>>,
        parent_span: Span,
    ) -> Self {
        let inner = Arc::new(inner);
        let session_span = Some(tracing::debug_span!(parent: &parent_span, "moqt.session"))
            .filter(|span| !span.is_disabled())
            .unwrap_or(parent_span);
        let tasks =
            ConnectionTasks::run(&inner, &inner.connection(), control_receiver, &session_span);
        let (driver, closed) = match follow {
            Some(follow) => {
                let (closed_sender, closed) = watch::channel(None);
                let task = MigrationTask::run(
                    inner.clone(),
                    tasks,
                    follow,
                    closed_sender,
                    session_span.clone(),
                );
                (Driver::Following { _task: task }, Some(closed))
            }
            None => (Driver::Fixed { _tasks: tasks }, None),
        };
        Self {
            inner,
            session_span,
            event_receiver: tokio::sync::Mutex::new(event_receiver),
            _driver: driver,
            closed,
            endpoint,
            peer_implementation: None,
        }
    }

    pub(crate) fn with_peer_implementation(mut self, peer_implementation: Option<String>) -> Self {
        self.peer_implementation = peer_implementation;
        self
    }

    pub(crate) fn context(&self) -> &Arc<SessionContext> {
        &self.inner
    }

    /// The draft negotiated on the current connection.
    pub fn version(&self) -> Version {
        self.inner.connection().control.version()
    }

    /// The MOQT_IMPLEMENTATION of the client an accepted session serves;
    /// `None` if it sent none, and on a client session. The client chooses
    /// the string: bound and clean it before logging or storing it.
    pub fn peer_implementation(&self) -> Option<&str> {
        self.peer_implementation.as_deref()
    }

    pub fn publisher(&self) -> Publisher {
        Publisher {
            session: self.inner.clone(),
        }
    }

    /// Whether this side sent PUBLISH_NAMESPACE for `namespace` (its
    /// elements joined by `/`, matched whole) and has neither withdrawn it,
    /// dropped its `PendingPublishNamespace` unanswered, nor had it refused
    /// or cancelled. A relay echoes such a namespace to this side's own
    /// SUBSCRIBE_NAMESPACE (draft-14 §6.1).
    pub fn publishes_namespace(&self, namespace: &TrackNamespace) -> bool {
        self.inner.publishes_namespace(namespace)
    }

    pub fn subscriber(&self) -> Subscriber {
        Subscriber {
            session: self.inner.clone(),
        }
    }

    /// Terminates the session (draft-14 §3.4): the peer receives `code` and
    /// `reason` on the transport close, and this side observes
    /// `SessionEvent::Disconnected` once the transport has closed, preceded by
    /// `SessionEvent::ProtocolViolation` when `code` is `ProtocolViolation`. A
    /// violation found after that is not reported.
    pub fn close_with_error(&self, code: TerminationErrorCode, reason: &str) {
        self.inner.close_with_error(code, reason);
    }

    /// Terminates the session with NO_ERROR; other handles to it may still be
    /// alive. First waits, at most `CLOSE_ACKNOWLEDGEMENT_TIMEOUT`, until the
    /// peer acknowledged every subgroup and FETCH stream this side ended with
    /// a FIN, since the close discards data the peer has not acknowledged
    /// (RFC 9000 §10.2). Over WebSocket, it waits until those streams are
    /// written to the socket, which delivers them ahead of the close. A
    /// stream not yet ended is not waited for and ends with the connection.
    /// On a client, resolves once the close has been sent and every other
    /// session opened on the same `Endpoint` has closed, so the process can
    /// exit right after.
    pub async fn close(&self) {
        let acknowledged = self.inner.unacknowledged_streams_acknowledged();
        if executor::timeout(CLOSE_ACKNOWLEDGEMENT_TIMEOUT, acknowledged)
            .await
            .is_err()
        {
            tracing::debug!("closing before the peer acknowledged every stream");
        }
        self.inner
            .close_with_error(TerminationErrorCode::NoError, "");
        if let Some(endpoint) = &self.endpoint {
            endpoint.clone().wait_idle().await;
        }
    }

    pub async fn receive_event(&self) -> anyhow::Result<SessionEvent> {
        match self.event_receiver.lock().await.recv().await {
            Some(v) => Ok(v),
            None => bail!("Sender dropped."),
        }
    }

    /// Resolves once the session's last connection has closed, whichever
    /// side closed it; a connection a GOAWAY or a reconnect replaced does not
    /// count.
    /// Consumes no session events, so it can be awaited beside
    /// `receive_event()`. Pending for as long as the runtime the connection was
    /// made on does not run.
    pub async fn closed(&self) -> TransportClose {
        let Some(closed) = &self.closed else {
            return self.inner.connection().transport.closed().await;
        };
        let mut closed = closed.clone();
        let close = closed.wait_for(Option::is_some).await;
        close
            .ok()
            .and_then(|close| close.clone())
            .unwrap_or_else(|| TransportClose {
                code: None,
                reason: "the session ended".to_string(),
            })
    }

    pub(crate) fn connection_generation(&self) -> u64 {
        self.inner.connection().generation
    }

    pub(crate) async fn moved_past(&self, generation: u64) -> bool {
        self.inner.moved_past(generation).await
    }

    /// The current connection's path; a migration starts it over.
    pub fn transport_stats(&self) -> TransportStats {
        self.inner.connection().transport.stats()
    }

    pub fn transferred_bytes(&self) -> TransferredBytes {
        self.inner.transferred_bytes()
    }

    pub fn transport_addresses(&self) -> TransportAddresses {
        self.inner.connection().transport.addresses()
    }

    /// The URL scheme `Endpoint::connect` takes for this session's transport:
    /// `moqt` for raw QUIC, `https` for WebTransport, `wss` for WebSocket. A
    /// server names a GOAWAY's New Session URI in it (draft-14 §9.4).
    pub fn url_scheme(&self) -> &'static str {
        match self.inner.connection().transport.negotiated_protocol() {
            NegotiatedProtocol::Quic { .. } => "moqt",
            NegotiatedProtocol::WebTransport { .. } => "https",
            NegotiatedProtocol::WebSocket { .. } => "wss",
        }
    }

    /// Sends `token` to the relay as this session's new token
    /// (docs/architecture/relay/architecture.md "Token refresh"): a
    /// TRACK_STATUS for namespace `[appId]` carrying it as an AUTHORIZATION
    /// TOKEN. `read_claims` reads the token's `appId` and expiry without
    /// verifying it. Fails, sending nothing, when `read_claims` returns `None`
    /// or the session was connected without a token.
    ///
    /// For a session whose token from `AuthorizationTokenSource` is shared,
    /// later connections present `token` too, even when the relay refuses it,
    /// which leaves the connection's token in force until it expires. A session
    /// whose token comes from `AuthorizationTokenSource::provider` still asks
    /// the provider before every CLIENT_SETUP, so `token` replaces only what
    /// the current connection presents.
    pub async fn refresh_token(
        &self,
        token: String,
        read_claims: TokenClaimsReader,
    ) -> anyhow::Result<()> {
        let claims = read_claims.read(&token)?;
        self.refresh_token_for(token, claims.app_id).await
    }

    pub(crate) async fn refresh_token_for(
        &self,
        token: String,
        app_id: String,
    ) -> anyhow::Result<()> {
        let source = self.authorization_token()?;
        source.replace(token.clone());
        self.subscriber()
            .refresh_authorization_token(app_id, &token)
            .await?;
        source.accepted(token);
        Ok(())
    }

    pub(crate) fn current_token(&self) -> anyhow::Result<String> {
        self.authorization_token()?
            .current()
            .context("the session has no token")
    }

    fn authorization_token(&self) -> anyhow::Result<&AuthorizationTokenSource> {
        self.endpoint
            .as_deref()
            .and_then(|endpoint| endpoint.authorization_token())
            .context("the session was connected without a token")
    }

    /// draft-14 §9.4. A client sends an empty URI; only a server names a new
    /// session. Fire-and-forget: the draft defines no response.
    pub async fn go_away(&self, new_session_uri: String) -> anyhow::Result<()> {
        self.inner
            .connection()
            .control
            .notify(Notification::GoAway(GoAway::new(new_session_uri)))
            .await?;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.session_span.in_scope(|| {
            tracing::debug!("session dropped");
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::object::StreamPriority;
    use crate::{
        CertificateVerification, ClientConfig, Session, SessionEvent, TerminationErrorCode,
        Version,
        modules::test_support::{
            DISCONNECT_TIMEOUT, DRAFTS, client_with_config, connect_sessions,
            connect_sessions_from, connected_sessions, connected_sessions_over,
            first_subgroup_stream, insecure_client_config, native_client_with_config, next_event,
            open_subgroup, published_track_between, published_track_over, receive_disconnected,
            send_payload, spawn_native_server, spawn_server, subscribed_track_reader, within,
        },
    };

    #[tokio::test]
    async fn a_subgroup_closed_right_before_the_session_reaches_a_websocket_peer() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions_over("close-delivers", version, "wss").await;
            let track = published_track_between(client, server).await;
            let factory = track.client.publisher().create_stream(&track.published);
            let mut reader = subscribed_track_reader(&track.server, &track.accepted).await;

            // Act
            let mut subgroup = open_subgroup(&factory, 0).await;
            send_payload(&mut subgroup, b"object 0").await;
            send_payload(&mut subgroup, b"object 1").await;
            send_payload(&mut subgroup, b"object 2").await;
            subgroup.sender.close().await.unwrap();
            track.client.close().await;

            // Assert
            let mut payloads = Vec::new();
            while payloads.len() < 3 {
                let object = within(reader.next_object()).await.unwrap().unwrap();
                payloads.push(object.payload);
            }
            assert_eq!(
                payloads,
                ["object 0", "object 1", "object 2"],
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn acknowledged_and_close_both_end_when_they_wait_for_the_same_stream() {
        static CHUNK: [u8; 32 * 1024] = [7; 32 * 1024];
        // Over WebSocket, 33 chunks pass the peer's stream window, so the FIN
        // waits for the peer to read. QUIC and WebTransport wait for its ACK.
        for (scheme, chunks) in [("wss", 33), ("moqt", 1), ("https", 1)] {
            // Arrange
            let (client, server) =
                connected_sessions_over("close-two-waiters", Version::Draft18, scheme).await;
            let track = published_track_between(client, server).await;
            let factory = track.client.publisher().create_stream(&track.published);
            let mut subgroup = open_subgroup(&factory, 0).await;
            let mut stream = first_subgroup_stream(&track.server, &track.accepted).await;
            for _ in 0..chunks {
                send_payload(&mut subgroup, &CHUNK).await;
            }
            subgroup.sender.close().await.unwrap();
            let sender = subgroup.sender;
            let acknowledged = tokio::spawn(async move { sender.acknowledged().await });
            tokio::task::yield_now().await;

            // Act
            let client = track.client;
            let closing = tokio::spawn(async move { client.close().await });
            tokio::task::yield_now().await;
            let reading =
                tokio::spawn(async move { while let Ok(Some(_)) = stream.receive().await {} });

            // Assert
            within(acknowledged)
                .await
                .unwrap_or_else(|error| panic!("{scheme}: {error}"));
            within(closing).await.unwrap();
            within(reading).await.unwrap();
        }
    }

    #[tokio::test]
    async fn server_observes_a_client_that_exits_right_after_close() {
        // Arrange
        let (port, accept) = spawn_native_server("session-close");

        // Act: the client's single-threaded runtime runs nothing after `close`
        // returns; the endpoint is dropped and a publisher is still alive
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let endpoint = native_client_with_config(ClientConfig {
                    certificate_verification: CertificateVerification::Disabled,
                    ..ClientConfig::default()
                });
                let connecting = endpoint
                    .connect(&format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
                let session = within(connecting).await.unwrap();
                drop(endpoint);
                let _publisher = session.publisher();
                session.close().await;
            })
        })
        .await
        .unwrap();

        // Assert
        let server = accept.await.unwrap();
        receive_disconnected(&server).await.unwrap();
    }

    #[tokio::test]
    async fn transport_stats_reports_the_established_quic_path() {
        // Arrange
        let (port, accept) = spawn_native_server("transport-stats");
        let (client, _server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap();

        // Act
        let stats = client.transport_stats();

        // Assert
        assert!(stats.cwnd > 0);
        assert!(!stats.rtt.is_zero());
        assert_eq!(stats.lost_packets, 0);
        assert!(stats.current_mtu > 0);
        assert!(stats.sent_bytes > 0);
        assert!(stats.received_bytes > 0);
    }

    #[tokio::test]
    async fn transport_addresses_name_the_peer_of_the_quic_path() {
        // Arrange
        let (port, accept) = spawn_native_server("transport-addresses");
        let (client, _server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap();

        // Act
        let addresses = client.transport_addresses();

        // Assert
        let remote = addresses.remote.expect("a QUIC session knows its peer");
        assert_eq!(remote.port(), port);
        assert!(remote.ip().is_loopback());
    }

    #[tokio::test]
    async fn url_scheme_is_the_one_the_client_connected_with() {
        // Arrange
        let (quic_port, quic_accept) = spawn_native_server("url-scheme-quic");
        let (wt_port, wt_accept) = spawn_native_server("url-scheme-wt");
        let (ws_port, ws_accept) = spawn_native_server("url-scheme-ws");

        // Act
        let (quic_client, quic_server) =
            connect_sessions(&format!("moqt://127.0.0.1:{quic_port}"), quic_accept)
                .await
                .unwrap();
        let (wt_client, wt_server) =
            connect_sessions(&format!("https://127.0.0.1:{wt_port}/moq"), wt_accept)
                .await
                .unwrap();
        let (ws_client, ws_server) =
            connect_sessions(&format!("wss://127.0.0.1:{ws_port}/moq"), ws_accept)
                .await
                .unwrap();

        // Assert
        assert_eq!(quic_client.url_scheme(), "moqt");
        assert_eq!(quic_server.url_scheme(), "moqt");
        assert_eq!(wt_client.url_scheme(), "https");
        assert_eq!(wt_server.url_scheme(), "https");
        assert_eq!(ws_client.url_scheme(), "wss");
        assert_eq!(ws_server.url_scheme(), "wss");
    }

    #[tokio::test]
    async fn dropping_the_client_session_disconnects_the_server_session() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("session-drop", version).await;

            // Act
            drop(client);

            // Assert
            receive_disconnected(&server).await.unwrap();
        }
    }

    #[tokio::test]
    async fn dropping_a_session_closes_it_while_one_of_its_streams_is_held() {
        for version in DRAFTS {
            // Arrange: a data stream outlives the session and keeps the connection referenced
            let track = published_track_over("session-drop-held-stream", version).await;
            let factory = track.client.publisher().create_stream(&track.published);
            let _stream = factory.next(StreamPriority::NEUTRAL).await.unwrap();

            // Act
            drop((factory, track.published, track.client));
            let close = tokio::time::timeout(DISCONNECT_TIMEOUT, track.server.closed())
                .await
                .unwrap();

            // Assert
            assert_eq!(close.code, Some(0x0), "{version:?}: {close:?}");
        }
    }

    #[tokio::test]
    async fn closed_reports_the_peers_termination_code_and_leaves_the_events_unread() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("session-closed", version).await;

            // Act
            server.close_with_error(TerminationErrorCode::GoawayTimeout, "bye");
            let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
                .await
                .unwrap();

            // Assert: both drafts number GOAWAY_TIMEOUT 0x10
            assert_eq!(close.code, Some(0x10));
            assert_eq!(close.reason, "bye");
            receive_disconnected(&client).await.unwrap();
        }
    }

    #[tokio::test]
    async fn server_go_away_names_the_new_session_uri_to_the_client() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("session-go-away-uri", version).await;

            // Act
            server
                .go_away("moqt://relay-b.example:4433".to_string())
                .await
                .unwrap();

            // Assert
            let SessionEvent::GoAway(go_away) = next_event(&client).await else {
                panic!("expected GOAWAY from the server");
            };
            assert_eq!(go_away.new_session_uri(), "moqt://relay-b.example:4433");
        }
    }

    #[tokio::test]
    async fn second_go_away_is_a_protocol_violation() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("session-go-away-twice", version).await;
            server.go_away(String::new()).await.unwrap();
            assert!(matches!(next_event(&client).await, SessionEvent::GoAway(_)));

            // Act
            server.go_away(String::new()).await.unwrap();

            // Assert: the client closes the session
            let close = tokio::time::timeout(DISCONNECT_TIMEOUT, server.closed())
                .await
                .unwrap();
            assert_eq!(close.code, Some(0x3));
            assert_eq!(close.reason, "received a second GOAWAY");
        }
    }

    #[tokio::test]
    async fn go_away_with_a_uri_sent_to_a_server_is_a_protocol_violation() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("session-go-away-to-server", version).await;

            // Act
            client
                .go_away("moqt://relay-b.example:4433".to_string())
                .await
                .unwrap();

            // Assert: the server closes the session
            let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
                .await
                .unwrap();
            assert_eq!(close.code, Some(0x3));
            assert_eq!(
                close.reason,
                "GOAWAY sent to a server carries a New Session URI"
            );
            drop(server);
        }
    }

    #[tokio::test]
    async fn closing_with_a_non_violation_code_reports_disconnected_locally() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) = connected_sessions("session-local-close", version).await;

            // Act
            server.close_with_error(TerminationErrorCode::GoawayTimeout, "drain timed out");

            // Assert
            let event = tokio::time::timeout(DISCONNECT_TIMEOUT, server.receive_event())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(event, SessionEvent::Disconnected()), "{event:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closing_for_a_protocol_violation_reports_it_locally() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) = connected_sessions("session-local-violation", version).await;

            // Act
            server.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");

            // Assert
            let event = tokio::time::timeout(DISCONNECT_TIMEOUT, server.receive_event())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(event, SessionEvent::ProtocolViolation()),
                "{event:?}"
            );
            receive_disconnected(&server).await.unwrap();
        }
    }

    async fn sessions_over(
        name: &str,
        scheme: &str,
        path: &str,
        version: Version,
    ) -> (Session, Session) {
        let (port, accept) = spawn_server(name, version);
        let endpoint = client_with_config(insecure_client_config(), version);
        let url = format!("{scheme}://127.0.0.1:{port}{path}");
        connect_sessions_from(&endpoint, &url, accept)
            .await
            .unwrap()
    }

    /// Closes for a violation from one task while another drops the session on
    /// the event, which must not replace the code with NO_ERROR.
    async fn assert_drop_on_violation_keeps_the_code(scheme: &str, path: &str) {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                sessions_over("session-violation-drop", scheme, path, version).await;
            let connection = server.inner.connection();
            let application = tokio::spawn(async move {
                let event = server.receive_event().await;
                drop(server);
                event
            });

            // Act
            tokio::spawn(async move {
                connection.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");
            });

            // Assert
            let event = within(application).await.unwrap().unwrap();
            assert!(
                matches!(event, SessionEvent::ProtocolViolation()),
                "{event:?}"
            );
            let close = within(client.closed()).await;
            assert_eq!(close.code, Some(0x3), "{version:?}: {}", close.reason);
        }
    }

    #[tokio::test]
    async fn a_violation_is_not_reported_before_the_close() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) = connected_sessions("session-violation-order", version).await;
            let connection = server.inner.connection();

            // Act
            connection.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");
            let unread_at_close = connection.event_sender.unread();

            // Assert: nothing to read, and drop the session over, until the
            // disconnect watcher has run
            assert_eq!(unread_at_close, 0, "{version:?}");
            let event = within(server.receive_event()).await.unwrap();
            assert!(
                matches!(event, SessionEvent::ProtocolViolation()),
                "{version:?}: {event:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_the_session_on_a_violation_keeps_its_code_over_webtransport() {
        assert_drop_on_violation_keeps_the_code("https", "/moq").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_the_session_on_a_violation_keeps_its_code_over_websocket() {
        assert_drop_on_violation_keeps_the_code("wss", "").await;
    }

    async fn webtransport_sessions(name: &str, version: Version) -> (Session, Session) {
        sessions_over(name, "https", "/moq", version).await
    }

    // One runtime thread, so that the peer handles the close in the same order
    // every run.
    #[tokio::test]
    async fn a_webtransport_close_from_outside_the_runtime_keeps_its_code() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = webtransport_sessions("session-outside-close", version).await;

            // Act: the session is kept, so that nothing but the close reaches the
            // peer
            let _server = std::thread::spawn(move || {
                server.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");
                server
            })
            .join()
            .unwrap();

            // Assert
            let close = within(client.closed()).await;
            assert_eq!(close.code, Some(0x3), "{version:?}: {}", close.reason);
        }
    }

    #[tokio::test]
    async fn a_webtransport_session_dropped_outside_the_runtime_keeps_its_code() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = webtransport_sessions("session-outside-drop", version).await;

            // Act
            std::thread::spawn(move || drop(server)).join().unwrap();

            // Assert
            let close = within(client.closed()).await;
            assert_eq!(close.code, Some(0x0), "{version:?}: {}", close.reason);
        }
    }

    // One runtime thread, so that the caller's runtime is dropped before
    // anything it spawned can run.
    #[tokio::test]
    async fn a_webtransport_close_from_a_runtime_that_ends_at_once_keeps_its_code() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = webtransport_sessions("session-brief-runtime", version).await;

            // Act
            let _server = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    server.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");
                });
                drop(runtime);
                server
            })
            .join()
            .unwrap();

            // Assert
            let close = within(client.closed()).await;
            assert_eq!(close.code, Some(0x3), "{version:?}: {}", close.reason);
        }
    }

    #[test]
    fn a_webtransport_close_after_its_runtime_is_gone_returns() {
        // Arrange
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_client, server) = runtime.block_on(webtransport_sessions(
            "session-runtime-gone",
            Version::Draft18,
        ));
        drop(runtime);

        // Act / Assert: no panic
        server.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");
        drop(server);
    }

    #[tokio::test]
    async fn go_away_reaches_the_peer_with_its_uri() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("session-go-away", version).await;

            // Act
            client.go_away(String::new()).await.unwrap();

            // Assert
            let SessionEvent::GoAway(go_away) = next_event(&server).await else {
                panic!("expected GOAWAY from the client");
            };
            assert_eq!(go_away.new_session_uri(), "");
        }
    }
}
