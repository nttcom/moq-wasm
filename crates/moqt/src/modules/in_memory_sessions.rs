use tracing::Span;

use crate::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS;
use crate::{
    Session,
    modules::{
        moqt::{
            domains::{
                connection::{Connection, Lineage},
                session_context::SessionContext,
                session_events,
            },
            version::{
                self, ClientSetupInput, ControlChannel, ControlReceiver, Version,
                application_protocols,
            },
        },
        transport::{
            connect_target::ConnectTarget,
            qmux::{
                in_memory::{self, InMemorySource},
                message_transport::MessageSource,
                qmux_connection::QmuxConnection,
                stream_id::Role,
            },
            transport_addresses::TransportAddresses,
            transport_connection::BoxedConnection,
        },
    },
    server::Handshake,
};

/// A draft-18 (client, server) session pair joined by an in-memory QMux
/// link, for tests. Unlike sessions over QUIC, it works on tokio's paused
/// clock: the clock's auto-advance jumps to quinn's idle timeout while a
/// packet is in flight, whereas in-memory channels deliver before the
/// runtime idles. Panics if the handshake fails.
pub async fn in_memory_draft18_sessions() -> (Session, Session) {
    in_memory_draft18_sessions_wrapping(|transport| transport).await
}

pub(crate) async fn in_memory_draft18_sessions_wrapping(
    wrap: impl FnOnce(BoxedConnection) -> BoxedConnection,
) -> (Session, Session) {
    in_memory_sessions_wrapping(Version::Draft18, wrap, |transport| transport).await
}

pub(crate) async fn in_memory_sessions_wrapping(
    version: Version,
    wrap_client: impl FnOnce(BoxedConnection) -> BoxedConnection,
    wrap_server: impl FnOnce(BoxedConnection) -> BoxedConnection,
) -> (Session, Session) {
    let (client_transport, server_transport) = in_memory_transports(version, |source| source).await;
    let client_transport = wrap_client(client_transport);
    let server_transport = wrap_server(server_transport);
    let ((control, control_receiver), server) =
        connect_in_memory(&client_transport, server_transport, version).await;
    let (event_sender, event_receiver) = session_events::channel();
    let connection = Connection::new(
        client_transport,
        control,
        false,
        Lineage::first(false),
        event_sender.clone(),
    );
    let client = Session::new(
        control_receiver,
        SessionContext::new(connection, event_sender, false),
        event_receiver,
        None,
        None,
        Span::current(),
    );
    (client, server)
}

/// Panics if the handshake fails.
pub(crate) async fn connect_in_memory(
    client: &BoxedConnection,
    server: BoxedConnection,
    version: Version,
) -> ((ControlChannel, ControlReceiver), Session) {
    let target = ConnectTarget::parse("moqt://localhost").unwrap();
    let versions = [version];
    let input = ClientSetupInput {
        authorization_token: None,
        implementation: "test",
        target: &target,
    };
    let (connected, server) = tokio::join!(
        version::connect(client, &versions, &input),
        accept_in_memory(server, version)
    );
    (connected.unwrap(), server)
}

pub(crate) async fn in_memory_transports<S: MessageSource>(
    version: Version,
    wrap_client_source: impl FnOnce(InMemorySource) -> S,
) -> (BoxedConnection, BoxedConnection) {
    let alpn = application_protocols(&[version]).unwrap().quic_alpns[0];
    let ((client_sink, client_source), (server_sink, server_source)) = in_memory::link();
    let (client, server) = tokio::join!(
        QmuxConnection::establish(
            client_sink,
            wrap_client_source(client_source),
            Role::Client,
            Some(alpn.into()),
            TransportAddresses::default(),
        ),
        QmuxConnection::establish(
            server_sink,
            server_source,
            Role::Server,
            Some(alpn.into()),
            TransportAddresses::default(),
        ),
    );
    (Box::new(client.unwrap()), Box::new(server.unwrap()))
}

async fn accept_in_memory(transport_connection: BoxedConnection, version: Version) -> Session {
    let setup = version::accept(&transport_connection, &[version])
        .await
        .unwrap();
    Handshake {
        transport_connection,
        setup,
        max_open_peer_requests: DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
    }
    .accept(&Span::current())
    .await
    .unwrap()
}
