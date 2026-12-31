use tracing::Span;

use crate::modules::{
    executor,
    transport::{max_ledger_objects, transport_connection::BoxedConnection},
};

#[cfg(test)]
use crate::modules::moqt::control_plane::control_messages::messages::client_setup::ClientSetup;

use crate::{
    AuthorizationToken, Session, TerminationErrorCode, TraceContext,
    modules::moqt::{
        domains::{
            connection::{Connection, Lineage},
            session_context::SessionContext,
            session_creator::close_setup,
            session_events,
        },
        version::{CONTROL_MESSAGE_RESPONSE_TIMEOUT, ServerHandshake},
    },
};

pub struct Handshake {
    pub(crate) transport_connection: BoxedConnection,
    pub(crate) setup: ServerHandshake,
    /// The requests this client may keep open on draft-14; only an accepting
    /// endpoint bounds them.
    pub(crate) max_open_peer_requests: u32,
}

impl Handshake {
    pub fn authorization_tokens(&self) -> &[AuthorizationToken] {
        self.setup.authorization_tokens()
    }

    pub fn trace_context(&self) -> Option<&TraceContext> {
        self.setup.trace_context()
    }

    #[cfg(test)]
    pub(crate) fn client_setup(&self) -> &ClientSetup {
        let ServerHandshake::Draft14(handshake) = &self.setup else {
            panic!("the CLIENT_SETUP of a draft-14 handshake");
        };
        &handshake.client_setup
    }

    /// Sends SERVER_SETUP in the current span and starts the session's tasks
    /// under `session_span`, so the current span can close once SERVER_SETUP
    /// is sent. Fails when the client does not let it be sent in time.
    pub async fn accept(self, session_span: &Span) -> anyhow::Result<Session> {
        let version = self.setup.version();
        let peer_implementation = self.setup.peer_implementation().map(str::to_owned);
        let accepting = self.setup.accept(
            &self.transport_connection,
            u64::from(self.max_open_peer_requests),
        );
        let accepted = executor::timeout(CONTROL_MESSAGE_RESPONSE_TIMEOUT, accepting).await;
        let Ok(accepted) = accepted else {
            close_setup(
                &self.transport_connection,
                version,
                TerminationErrorCode::ControlMessageTimeout,
                "SERVER_SETUP timed out",
            )
            .await;
            anyhow::bail!(
                "the client did not let SERVER_SETUP be sent within {CONTROL_MESSAGE_RESPONSE_TIMEOUT:?}"
            );
        };
        let (control, control_receiver) = accepted?;
        let (event_sender, event_receiver) = session_events::channel();
        let context = SessionContext::new(
            Connection::new(
                self.transport_connection,
                control,
                true,
                Lineage::first(false),
                event_sender.clone(),
            ),
            event_sender,
            false,
        )
        .with_max_ledger_objects(max_ledger_objects(self.max_open_peer_requests));
        tracing::debug!("session established");
        let session = Session::new(
            control_receiver,
            context,
            event_receiver,
            None,
            None,
            session_span.clone(),
        );
        Ok(session.with_peer_implementation(peer_implementation))
    }

    pub async fn reject(self, code: TerminationErrorCode, reason: &str) {
        self.transport_connection
            .close(self.setup.version().termination_code(code), reason);
        // Wait for the WebTransport CLOSE_SESSION capsule (carrying the code and
        // reason) to be delivered before this connection is dropped; otherwise
        // the QUIC connection is torn down first and the browser only sees a
        // generic "Connection lost." (web-transport-quinn's close() flushes the
        // capsule in a background task).
        self.transport_connection.closed().await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::watch;

    use super::Handshake;
    use crate::{
        ClientConfig, DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, TerminationErrorCode,
        modules::{
            in_memory_sessions::in_memory_transports,
            moqt::{
                control_plane::constants::MOQ_TRANSPORT_VERSION,
                version::{self, ClientSetupInput},
            },
            test_support::{
                DRAFTS, client_with_config, insecure_client_config, native_client,
                spawn_native_server_handshake, spawn_native_server_handshake_offering,
                stalled_writes::stalling_writes, within,
            },
            transport::connect_target::ConnectTarget,
        },
    };

    #[tokio::test(start_paused = true)]
    async fn a_client_that_lets_no_server_setup_be_sent_is_closed_after_the_deadline() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = in_memory_transports(version, |source| source).await;
            let stalled = watch::Sender::new(true);
            let server = stalling_writes(server, &stalled);
            let setup = async {
                let setup = version::accept(&server, &[version]).await;
                setup.unwrap()
            };
            let target = ConnectTarget::parse("moqt://localhost").unwrap();
            let versions = [version];
            let input = ClientSetupInput::anonymous(&target);
            let connecting = version::connect(&client, &versions, &input);
            tokio::pin!(connecting);
            let setup = tokio::select! {
                setup = setup => setup,
                _ = &mut connecting => panic!("connected without SERVER_SETUP"),
            };
            let handshake = Handshake {
                transport_connection: server,
                setup,
                max_open_peer_requests: DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            };

            // Act
            let span = tracing::Span::none();
            let (accepted, connected) = tokio::time::timeout(Duration::from_secs(60), async {
                tokio::join!(handshake.accept(&span), connecting)
            })
            .await
            .expect("the server still waits to send SERVER_SETUP");

            // Assert: the client sees CONTROL_MESSAGE_TIMEOUT (0x11)
            let error = accepted.err().expect("accepted without SERVER_SETUP");
            assert!(error.to_string().contains("SERVER_SETUP"), "{error:#}");
            assert!(connected.is_err());
            assert_eq!(client.closed().await.code, Some(0x11));
        }
    }

    #[tokio::test]
    async fn client_setup_is_exposed_before_server_setup() {
        // Arrange
        let (port, accept) = spawn_native_server_handshake("handshake-client-setup");
        let url = format!("moqt://127.0.0.1:{port}");
        let client = tokio::spawn(async move { native_client().connect(&url).await?.await });

        // Act
        let handshake = within(accept).await.unwrap();

        // Assert
        assert!(
            handshake
                .client_setup()
                .supported_versions
                .contains(&MOQ_TRANSPORT_VERSION)
        );
        client.abort();
    }

    #[tokio::test]
    async fn an_accepted_session_tells_the_client_s_implementation_and_draft() {
        for version in DRAFTS {
            // Arrange
            let (port, accept) =
                spawn_native_server_handshake_offering("handshake-implementation", &[version]);
            let url = format!("moqt://127.0.0.1:{port}");
            let config = ClientConfig {
                implementation: "my-app/1.2.0".to_string(),
                ..insecure_client_config()
            };
            let endpoint = client_with_config(config, version);
            let client = tokio::spawn(async move { endpoint.connect(&url).await?.await });

            // Act
            let handshake = within(accept).await.unwrap();
            let server = handshake.accept(&tracing::Span::current()).await.unwrap();
            let client = within(client).await.unwrap().unwrap();

            // Assert: only the accepting side holds the peer's implementation
            assert_eq!(server.version(), version);
            assert_eq!(
                server.peer_implementation(),
                Some("my-app/1.2.0"),
                "{version}"
            );
            assert_eq!(client.peer_implementation(), None);
        }
    }

    #[tokio::test]
    async fn accept_establishes_session() {
        // Arrange
        let (port, accept) = spawn_native_server_handshake("handshake-accept");
        let url = format!("moqt://127.0.0.1:{port}");
        let client = tokio::spawn(async move { native_client().connect(&url).await?.await });
        let handshake = within(accept).await.unwrap();

        // Act
        let server = handshake.accept(&tracing::Span::current()).await;
        let client = within(client).await.unwrap();

        // Assert
        assert!(server.is_ok());
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn reject_closes_connection_before_server_setup() {
        // Arrange
        let (port, accept) = spawn_native_server_handshake("handshake-reject");
        let url = format!("moqt://127.0.0.1:{port}");
        let client = tokio::spawn(async move { native_client().connect(&url).await?.await });
        let handshake = within(accept).await.unwrap();

        // Act
        handshake
            .reject(TerminationErrorCode::Unauthorized, "test")
            .await;
        let client = within(client).await.unwrap();

        // Assert
        assert!(client.is_err());
    }
}
