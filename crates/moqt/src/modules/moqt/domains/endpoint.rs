use std::{path::PathBuf, sync::Arc};

use crate::{
    Session, TransportProtocol,
    executor::{MaybeSend, MaybeSync},
    modules::{
        executor::BoxFuture,
        moqt::{
            domains::session_creator::SessionCreator,
            version::{
                DEFAULT_VERSIONS, IMPLEMENTATION, Version, application_protocols,
                server_application_protocols,
            },
        },
        transport::{
            DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, accept_error::AcceptError,
            transport_connection_creator::TransportConnectionCreator,
        },
    },
    server::Handshake,
};

/// Resolves after the transport handshake and the SETUP exchange.
pub type Connecting = BoxFuture<anyhow::Result<Session>>;

/// Resolves after the transport handshake and the client's SETUP; the reply
/// waits for `Handshake::accept`.
pub type Accepting = BoxFuture<anyhow::Result<Handshake>>;

/// The AUTHORIZATION TOKEN a client sends in CLIENT_SETUP (draft-14 §9.2.1.1).
#[derive(Clone)]
pub struct AuthorizationTokenSource {
    source: TokenSource,
    last: Arc<std::sync::Mutex<Option<String>>>,
}

#[derive(Clone)]
enum TokenSource {
    Current(Arc<std::sync::Mutex<String>>),
    Provider(Arc<TokenProvider>),
}

#[cfg(not(target_arch = "wasm32"))]
type TokenProvider = dyn Fn() -> BoxFuture<anyhow::Result<String>> + Send + Sync;
#[cfg(target_arch = "wasm32")]
type TokenProvider = dyn Fn() -> BoxFuture<anyhow::Result<String>>;

impl AuthorizationTokenSource {
    fn new(source: TokenSource) -> Self {
        Self {
            source,
            last: Arc::default(),
        }
    }

    /// `provider` is called before every CLIENT_SETUP, including on connections
    /// opened to follow GOAWAY. An `Err` fails that connection. `provider` runs
    /// once the transport is open, and a moqt server closes a connection whose
    /// CLIENT_SETUP has not arrived 10 s after that. `Session::refresh_token`
    /// replaces the token in force on the session's current connection, while
    /// later connections still send what `provider` returns.
    pub fn provider<F, Fut>(provider: F) -> Self
    where
        F: Fn() -> Fut + MaybeSend + MaybeSync + 'static,
        Fut: Future<Output = anyhow::Result<String>> + MaybeSend + 'static,
    {
        let provider: Arc<TokenProvider> =
            Arc::new(move || -> BoxFuture<anyhow::Result<String>> { Box::pin(provider()) });
        Self::new(TokenSource::Provider(provider))
    }

    /// Sends what `current` holds on every CLIENT_SETUP, as a token given with
    /// `From<String>` does; `Session::refresh_token` stores each new token in
    /// `current`, so the caller can read the latest one there.
    pub fn shared(current: Arc<std::sync::Mutex<String>>) -> Self {
        Self::new(TokenSource::Current(current))
    }

    pub(crate) async fn token(&self) -> anyhow::Result<String> {
        let token = match &self.source {
            TokenSource::Current(current) => current.lock().unwrap().clone(),
            TokenSource::Provider(provider) => provider().await?,
        };
        *self.last.lock().unwrap() = Some(token.clone());
        Ok(token)
    }

    pub(crate) fn current(&self) -> Option<String> {
        match &self.source {
            TokenSource::Current(current) => Some(current.lock().unwrap().clone()),
            TokenSource::Provider(_) => self.last.lock().unwrap().clone(),
        }
    }

    /// Stores `token` for later connections; a provider is asked for theirs.
    pub(crate) fn replace(&self, token: String) {
        if let TokenSource::Current(current) = &self.source {
            *current.lock().unwrap() = token;
        }
    }

    /// The relay accepted `token` on the current connection. A refused one must
    /// not become `last`: `yields_new_token` would then take a provider that
    /// keeps returning it as having nothing new, which ends the session at expiry.
    pub(crate) fn accepted(&self, token: String) {
        if let TokenSource::Provider(_) = &self.source {
            *self.last.lock().unwrap() = Some(token);
        }
    }

    pub(crate) async fn yields_new_token(&self) -> bool {
        let next = match &self.source {
            TokenSource::Current(current) => Ok(current.lock().unwrap().clone()),
            TokenSource::Provider(provider) => provider().await,
        };
        let last = self.last.lock().unwrap().clone();
        next.is_ok_and(|token| Some(token) != last)
    }
}

impl From<String> for AuthorizationTokenSource {
    fn from(token: String) -> Self {
        Self::shared(Arc::new(std::sync::Mutex::new(token)))
    }
}

/// `Endpoint::create_client` fails on `BROWSER` for every variant but `NativeRoots`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CertificateVerification {
    #[default]
    NativeRoots,
    /// Trusts only the certificates of this PEM file.
    TrustedCertificates(PathBuf),
    Disabled,
}

impl CertificateVerification {
    pub fn native_roots_or_disabled(verify: bool) -> Self {
        if verify {
            Self::NativeRoots
        } else {
            Self::Disabled
        }
    }
}

pub struct ClientConfig {
    pub certificate_verification: CertificateVerification,
    pub authorization_token: Option<AuthorizationTokenSource>,
    /// The name and version of the application or SDK, such as `my-app/1.2.0`,
    /// sent to the server as MOQT_IMPLEMENTATION (draft-14 §9.3.2.6, draft-18
    /// §10.3.1.5).
    pub implementation: String,
    /// A session follows the server's GOAWAY by itself (draft-14 §3.5):
    /// it connects to the New Session URI, retrying while its connection
    /// lasts, sends its subscriptions there again and keeps the request ids
    /// and track aliases the application knows. Such a session also reconnects
    /// to its URL, the same way, when its connection ends without a termination
    /// code, when the server closes it after a GOAWAY with GOAWAY_TIMEOUT or
    /// NO_ERROR, or when the server closes it for an expired token and
    /// `authorization_token` has another token to send. With `false`, GOAWAY
    /// arrives as a `SessionEvent` and the session stays on its connection.
    pub follow_go_away: bool,
    /// The drafts offered to the server, most preferred first; the server
    /// picks one of them. `create_client` fails when it is empty.
    pub versions: Vec<Version>,
    /// The bidirectional streams the server may keep open toward this client
    /// at once; draft-18 uses one per request in flight. quinn allocates state
    /// for every allowed remote stream on each connection. This limit applies
    /// to QUIC and WebTransport; WebSocket/QMux allows the default.
    ///
    /// It does not bound the requests a draft-14 server keeps open. On every
    /// transport, above `DEFAULT_MAX_CONCURRENT_BIDI_STREAMS`, as for
    /// inter-relay connections, the duplicate checkers of a connection record
    /// 8 times as many objects (8,000,000).
    pub max_concurrent_bidi_streams: u32,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            certificate_verification: CertificateVerification::NativeRoots,
            authorization_token: None,
            implementation: IMPLEMENTATION.to_string(),
            follow_go_away: true,
            versions: DEFAULT_VERSIONS.to_vec(),
            max_concurrent_bidi_streams: DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        }
    }
}

#[derive(Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub cert_path: String,
    pub key_path: String,
    pub keep_alive_interval_sec: u64,
    /// The drafts accepted from clients, most preferred first: of those a
    /// client offers, the first one listed here is chosen. A WebTransport
    /// session without a subprotocol is draft-14, so with draft-14 listed
    /// first every WebTransport session is draft-14. `create_server` fails
    /// when it is empty.
    pub versions: Vec<Version>,
    /// The bidirectional streams a client may keep open toward this server at
    /// once; draft-18 uses one per request in flight. quinn allocates state
    /// for every allowed remote stream on each connection, so at most 128 are
    /// announced at the handshake and this limit once the client has opened
    /// 64. It applies to QUIC and WebTransport; WebSocket/QMux allows the
    /// default.
    ///
    /// On every transport it also bounds the requests a draft-14 client keeps
    /// open at once (at least 500). Above
    /// `DEFAULT_MAX_CONCURRENT_BIDI_STREAMS`, as for inter-relay connections,
    /// the duplicate checkers of a connection record 8 times as many objects
    /// (8,000,000).
    pub max_concurrent_bidi_streams: u32,
    /// The most unread data, in bytes, one connection may make this server
    /// hold: the connection-level receive window. A single stream holds at
    /// most 1 MiB of it. This limit applies to QUIC and WebTransport;
    /// WebSocket/QMux allows `DEFAULT_CONNECTION_RECEIVE_WINDOW`.
    pub connection_receive_window: u32,
}

pub struct Endpoint<T: TransportProtocol> {
    session_creator: Arc<SessionCreator<T>>,
}

impl<T: TransportProtocol> Endpoint<T> {
    pub fn create_client(config: &ClientConfig) -> anyhow::Result<Self> {
        let client = T::ConnectionCreator::client(
            &config.certificate_verification,
            application_protocols(&config.versions)?,
            config.max_concurrent_bidi_streams,
        )?;
        let session_creator = SessionCreator::new(
            client,
            config.authorization_token.clone(),
            config.implementation.clone(),
            config.follow_go_away,
            config.versions.clone(),
            config.max_concurrent_bidi_streams,
        );
        Ok(Self {
            session_creator: Arc::new(session_creator),
        })
    }

    pub fn create_server(server_config: &ServerConfig) -> anyhow::Result<Self> {
        let server = T::ConnectionCreator::server(
            server_config,
            server_application_protocols(&server_config.versions)?,
        )?;
        let session_creator = SessionCreator::new(
            server,
            None,
            IMPLEMENTATION.to_string(),
            false,
            server_config.versions.clone(),
            server_config.max_concurrent_bidi_streams,
        );
        Ok(Self {
            session_creator: Arc::new(session_creator),
        })
    }

    /// `url` selects the transport by scheme: `moqt://host[:port]` for raw
    /// QUIC (default port 4433), `https://host[:port][/path]` for
    /// WebTransport and `wss://host[:port][/path]` for QMux over WebSocket
    /// (both default port 443). `QUIC` endpoints accept only `moqt://`;
    /// `NATIVE` accepts all three.
    pub async fn connect(&self, url: &str) -> anyhow::Result<Connecting> {
        self.session_creator.create_new_connection(url).await
    }

    pub async fn accept(&self) -> Result<Accepting, AcceptError> {
        self.session_creator.accept_new_connection().await
    }

    /// Refuses every connection attempt at the transport level (QUIC
    /// CONNECTION_REFUSED, HTTP 503 for WebTransport and WebSocket) while
    /// `accept` is polled.
    /// A client learns at once that this endpoint is closing instead of waiting
    /// for its handshake to time out. Established sessions are unaffected.
    pub fn refuse_new_connections(&self) {
        self.session_creator
            .transport_creator
            .refuse_new_connections();
    }

    /// Resolves once the transport of every session of this endpoint has
    /// finished closing. Await it after dropping the sessions and before the
    /// process exits: the close is sent by a background task, so exiting
    /// first leaves the peer to detect the loss through its idle timeout.
    pub async fn wait_idle(&self) {
        self.session_creator.transport_creator.wait_idle().await;
    }

    /// The UDP port the endpoint is bound to; for `ServerConfig { port: 0, .. }`
    /// it is the port the OS picked. Fails on `BROWSER`, which has no socket.
    pub fn local_port(&self) -> anyhow::Result<u16> {
        self.session_creator.transport_creator.local_port()
    }

    #[cfg(test)]
    pub(crate) fn with_web_socket_head_start(mut self, head_start: std::time::Duration) -> Self {
        Arc::get_mut(&mut self.session_creator)
            .expect("no session has been created yet")
            .web_socket_head_start = Some(head_start);
        self
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::BytesMut;

    use crate::{
        CertificateVerification, ClientConfig, DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, Endpoint,
        NATIVE, QUIC, Session, Version,
        modules::test_support::{
            HANDSHAKE_TIMEOUT, connect_sessions_from, insecure_client_config, native_client,
            native_client_with_config, open_bidi_streams, receive_disconnected,
            self_signed_server_config, spawn_native_server, within,
        },
        modules::transport::transport_connection::{BoxedReceiveStream, BoxedSendStream},
        server::ServerConfig,
    };

    async fn session_version(
        server_versions: &[Version],
        client_versions: &[Version],
        url_of: fn(u16) -> String,
    ) -> Version {
        let server = Endpoint::<NATIVE>::create_server(&ServerConfig {
            versions: server_versions.to_vec(),
            ..self_signed_server_config("versions")
        })
        .unwrap();
        let port = server.local_port().unwrap();
        let accept: tokio::task::JoinHandle<Session> = tokio::spawn(async move {
            server
                .accept()
                .await
                .unwrap()
                .await
                .unwrap()
                .accept(&tracing::Span::current())
                .await
                .unwrap()
        });
        let client = Endpoint::<NATIVE>::create_client(&ClientConfig {
            versions: client_versions.to_vec(),
            ..insecure_client_config()
        })
        .unwrap();
        let (client, _server) = connect_sessions_from(&client, &url_of(port), accept)
            .await
            .unwrap();
        client.context().connection().control.version()
    }

    fn quic_url(port: u16) -> String {
        format!("moqt://127.0.0.1:{port}")
    }

    fn web_transport_url(port: u16) -> String {
        format!("https://127.0.0.1:{port}/moq")
    }

    async fn connected_quic_sessions_with_bidi_limit(
        name: &str,
        max_concurrent_bidi_streams: u32,
    ) -> (Session, Session) {
        let server = Endpoint::<QUIC>::create_server(&ServerConfig {
            versions: vec![Version::Draft18],
            max_concurrent_bidi_streams,
            ..self_signed_server_config(name)
        })
        .unwrap();
        let port = server.local_port().unwrap();
        let accept = tokio::spawn(async move {
            within(server.accept())
                .await
                .unwrap()
                .await
                .unwrap()
                .accept(&tracing::Span::current())
                .await
                .unwrap()
        });
        let client = Endpoint::<QUIC>::create_client(&ClientConfig {
            versions: vec![Version::Draft18],
            max_concurrent_bidi_streams,
            ..insecure_client_config()
        })
        .unwrap();
        connect_sessions_from(&client, &format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap()
    }

    /// A server announces its limit only once it has accepted streams, and it
    /// learns of a stream from what the client writes on it.
    async fn open_and_write_bidi_streams(
        client: &Session,
        count: u32,
    ) -> Vec<(BoxedSendStream, BoxedReceiveStream)> {
        let connection = client.context().connection();
        let mut streams = Vec::new();
        for _ in 0..count {
            let (mut send, receive) = connection.transport.open_bi().await.unwrap();
            // The first byte of a SUBSCRIBE, so the server waits for the rest.
            send.send(&BytesMut::from(&[0x03][..])).await.unwrap();
            streams.push((send, receive));
        }
        streams
    }

    #[tokio::test]
    async fn the_configured_bidirectional_stream_limit_bounds_both_sides() {
        // Arrange
        let default = 1000;
        assert_eq!(DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, default);
        let high = default + 1;
        let (client, server) =
            connected_quic_sessions_with_bidi_limit("bidi-stream-limit-high", high).await;

        // Act
        let client_streams = within(open_and_write_bidi_streams(&client, high)).await;
        let server_streams = within(open_bidi_streams(&server, high as usize)).await;

        // Assert: both endpoints allow their configured limit
        assert_eq!(client_streams.len(), high as usize);
        assert_eq!(server_streams.len(), high as usize);
        drop((client_streams, server_streams));

        let (client, server) =
            connected_quic_sessions_with_bidi_limit("bidi-stream-limit-default", default).await;
        let client_streams = within(open_and_write_bidi_streams(&client, default)).await;
        let server_streams = within(open_bidi_streams(&server, default as usize)).await;
        let extra_client = tokio::time::timeout(
            Duration::from_millis(200),
            client.context().connection().transport.open_bi(),
        )
        .await;
        let extra_server = tokio::time::timeout(
            Duration::from_millis(200),
            server.context().connection().transport.open_bi(),
        )
        .await;

        // Assert: both endpoints stop at the default limit
        assert_eq!(client_streams.len(), default as usize);
        assert_eq!(server_streams.len(), default as usize);
        assert!(
            extra_client.is_err(),
            "the client opened one stream too many"
        );
        assert!(
            extra_server.is_err(),
            "the server opened one stream too many"
        );
    }

    #[tokio::test]
    async fn a_server_accepting_both_drafts_speaks_the_one_each_client_offers() {
        // Arrange
        let both = [Version::Draft14, Version::Draft18];

        // Act
        let draft14 = session_version(&both, &[Version::Draft14], quic_url).await;
        let draft18 = session_version(&both, &[Version::Draft18], quic_url).await;

        // Assert
        assert_eq!(draft14, Version::Draft14);
        assert_eq!(draft18, Version::Draft18);
    }

    #[tokio::test]
    async fn the_server_preference_decides_when_the_client_offers_both() {
        // Act
        let version = session_version(
            &[Version::Draft18, Version::Draft14],
            &[Version::Draft14, Version::Draft18],
            quic_url,
        )
        .await;

        // Assert
        assert_eq!(version, Version::Draft18);
    }

    #[tokio::test]
    async fn the_server_preference_decides_over_web_transport_when_the_client_offers_both() {
        // Arrange
        let both = [Version::Draft14, Version::Draft18];

        // Act
        let draft14_first = session_version(&both, &both, web_transport_url).await;
        let draft18_first = session_version(
            &[Version::Draft18, Version::Draft14],
            &both,
            web_transport_url,
        )
        .await;

        // Assert
        assert_eq!(draft14_first, Version::Draft14);
        assert_eq!(draft18_first, Version::Draft18);
    }

    #[tokio::test]
    async fn a_draft18_only_server_refuses_a_web_transport_session_without_a_subprotocol() {
        // Arrange: a WebTransport client offering draft-14 asks for no subprotocol
        let server = Endpoint::<NATIVE>::create_server(&ServerConfig {
            versions: vec![Version::Draft18],
            ..self_signed_server_config("draft18-only-web-transport")
        })
        .unwrap();
        let port = server.local_port().unwrap();
        let accept = tokio::spawn(async move { server.accept().await.unwrap().await.map(|_| ()) });
        let client = Endpoint::<NATIVE>::create_client(&ClientConfig {
            versions: vec![Version::Draft14],
            ..insecure_client_config()
        })
        .unwrap();

        // Act
        let url = format!("https://127.0.0.1:{port}/moq");
        let connecting = tokio::spawn(async move {
            let _session = client.connect(&url).await?.await;
            anyhow::Ok(())
        });
        let accepted = within(accept).await.unwrap();
        connecting.abort();

        // Assert
        assert!(accepted.is_err());
    }

    #[test]
    fn a_client_offering_no_version_is_not_created() {
        // Act
        let client = Endpoint::<NATIVE>::create_client(&ClientConfig {
            versions: Vec::new(),
            ..insecure_client_config()
        });

        // Assert
        assert!(client.is_err());
    }

    async fn connect_trusting(
        server_config: ServerConfig,
        trusted_cert_path: String,
    ) -> anyhow::Result<()> {
        let server = Endpoint::<NATIVE>::create_server(&server_config).unwrap();
        let port = server.local_port().unwrap();
        let accept = tokio::spawn(async move {
            server
                .accept()
                .await?
                .await?
                .accept(&tracing::Span::current())
                .await
        });
        let client = native_client_with_config(ClientConfig {
            certificate_verification: CertificateVerification::TrustedCertificates(
                trusted_cert_path.into(),
            ),
            follow_go_away: false,
            ..ClientConfig::default()
        });
        let result = within(async {
            client
                .connect(&format!("moqt://127.0.0.1:{port}"))
                .await?
                .await
        })
        .await;
        accept.abort();
        result.map(drop)
    }

    async fn run_client_that_drops_its_session_and_exits_after_wait_idle(url: String) {
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let endpoint = native_client();
                let connecting = endpoint.connect(&url).await.unwrap();
                let session = within(connecting).await.unwrap();
                drop(session);
                endpoint.wait_idle().await;
            })
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_client_connects_to_a_server_whose_certificate_it_trusts() {
        // Arrange
        let server_config = self_signed_server_config("trusted");
        let trusted_cert_path = server_config.cert_path.clone();

        // Act
        let result = connect_trusting(server_config, trusted_cert_path).await;

        // Assert
        result.unwrap();
    }

    #[tokio::test]
    async fn a_client_refuses_a_server_whose_certificate_it_does_not_trust() {
        // Arrange
        let server_config = self_signed_server_config("untrusted");
        let trusted_cert_path = self_signed_server_config("untrusted-other").cert_path;

        // Act
        let result = connect_trusting(server_config, trusted_cert_path).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("invalid peer certificate"), "{error}");
    }

    #[tokio::test]
    async fn a_refusing_server_turns_new_clients_away_at_once() {
        // Arrange
        let server_config = self_signed_server_config("refuse");
        let server = Endpoint::<NATIVE>::create_server(&server_config).unwrap();
        let port = server.local_port().unwrap();
        server.refuse_new_connections();
        let accept = tokio::spawn(async move {
            let _ = server.accept().await;
        });

        // Act
        let connect = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            native_client()
                .connect(&format!("moqt://127.0.0.1:{port}"))
                .await?
                .await
        })
        .await;

        // Assert
        let result = connect.expect("the refusal must arrive before the handshake timeout");
        assert!(result.is_err());
        accept.abort();
    }

    #[tokio::test]
    async fn server_observes_quic_client_exit_after_wait_idle() {
        // Arrange
        let (port, accept) = spawn_native_server("wait-idle-quic");

        // Act
        run_client_that_drops_its_session_and_exits_after_wait_idle(format!(
            "moqt://127.0.0.1:{port}"
        ))
        .await;

        // Assert
        let server = accept.await.unwrap();
        receive_disconnected(&server).await.unwrap();
    }

    #[tokio::test]
    async fn server_observes_web_socket_client_exit_after_wait_idle() {
        // Arrange
        let (port, accept) = spawn_native_server("wait-idle-ws");

        // Act
        run_client_that_drops_its_session_and_exits_after_wait_idle(format!(
            "wss://127.0.0.1:{port}/moq"
        ))
        .await;

        // Assert
        let server = accept.await.unwrap();
        receive_disconnected(&server).await.unwrap();
    }

    #[tokio::test]
    async fn server_observes_web_transport_client_exit_after_wait_idle() {
        // Arrange
        let (port, accept) = spawn_native_server("wait-idle-wt");

        // Act
        run_client_that_drops_its_session_and_exits_after_wait_idle(format!(
            "https://127.0.0.1:{port}/moq"
        ))
        .await;

        // Assert
        let server = accept.await.unwrap();
        receive_disconnected(&server).await.unwrap();
    }
}
