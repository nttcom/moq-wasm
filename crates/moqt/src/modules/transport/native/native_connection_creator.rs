use crate::modules::moqt::domains::endpoint::CertificateVerification;
use crate::modules::transport::transport_connection::BoxedConnection;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures::TryFutureExt;
use quinn::rustls::{self};

use crate::modules::transport::{
    accept_error::AcceptError,
    application_protocol::ApplicationProtocols,
    client_crypto::{client_crypto, client_endpoint, quic_client_config},
    connect_target::{ClientTransport, ConnectTarget},
    connect_timing::{ConnectPhase, ConnectTiming},
    dual_stack_bind::{EPHEMERAL_PORT_ATTEMPTS, bind_dual_stack},
    quic::quic_connection::{QUICConnection, negotiated_alpn},
    reloading_certificate::ReloadingCertificate,
    server_transport_config::quic_server_config,
    transport_connection_creator::{TransportAccepting, TransportConnectionCreator},
    websocket::{
        HTTP11_ALPN, LiveConnections, websocket_client, websocket_listener::WebSocketListener,
    },
    webtransport::{
        wt_connection::WtConnection,
        wt_session::{accept_session, connect_session},
    },
};

enum NativeEndpoint {
    Server(Box<NativeServer>),
    Client(Box<NativeClient>),
}

impl NativeEndpoint {
    fn quinn_endpoint(&self) -> &quinn::Endpoint {
        match self {
            Self::Server(server) => &server.quic,
            Self::Client(client) => &client.endpoint,
        }
    }
}

struct NativeServer {
    quic: quinn::Endpoint,
    web_socket: WebSocketListener,
}

struct NativeClient {
    endpoint: quinn::Endpoint,
    quic_config: quinn::ClientConfig,
    web_transport_config: quinn::ClientConfig,
    web_socket_crypto: Arc<rustls::ClientConfig>,
}

pub struct NativeConnectionCreator {
    endpoint: NativeEndpoint,
    protocols: ApplicationProtocols,
    refusing: Arc<AtomicBool>,
    web_socket_sessions: Arc<LiveConnections>,
}

#[async_trait]
impl TransportConnectionCreator for NativeConnectionCreator {
    const WEB_SOCKET_HEAD_START: Option<Duration> = Some(Duration::from_millis(200));

    fn client(
        verification: &CertificateVerification,
        protocols: ApplicationProtocols,
        max_concurrent_bidi_streams: u32,
    ) -> anyhow::Result<Self> {
        let crypto = client_crypto(verification)?;
        let endpoint = client_endpoint()?;
        let quic_config = quic_client_config(
            crypto.clone(),
            protocols.quic_alpn_list(),
            max_concurrent_bidi_streams,
        )?;
        let web_transport_config = quic_client_config(
            crypto.clone(),
            vec![web_transport_quinn::ALPN.as_bytes().to_vec()],
            max_concurrent_bidi_streams,
        )?;
        let mut web_socket_crypto = crypto;
        web_socket_crypto.alpn_protocols = vec![HTTP11_ALPN.to_vec()];
        tracing::debug!(local_addr = ?endpoint.local_addr()?, "native client endpoint ready");
        Ok(NativeConnectionCreator {
            endpoint: NativeEndpoint::Client(Box::new(NativeClient {
                endpoint,
                quic_config,
                web_transport_config,
                web_socket_crypto: Arc::new(web_socket_crypto),
            })),
            protocols,
            refusing: Arc::new(AtomicBool::new(false)),
            web_socket_sessions: Arc::default(),
        })
    }

    fn server(
        cert_path: &str,
        key_path: &str,
        port_num: u16,
        keep_alive_sec: u64,
        protocols: ApplicationProtocols,
        max_concurrent_bidi_streams: u32,
    ) -> anyhow::Result<Self> {
        let alpn_protocols = [web_transport_quinn::ALPN.as_bytes().to_vec()]
            .into_iter()
            .chain(protocols.quic_alpn_list())
            .collect();
        let certificate = ReloadingCertificate::load(Path::new(cert_path), Path::new(key_path))?;
        let server_config = quic_server_config(
            certificate.clone(),
            keep_alive_sec,
            alpn_protocols,
            max_concurrent_bidi_streams,
        )?;

        let refusing = Arc::new(AtomicBool::new(false));
        // Port 0 lets UDP pick the number and TCP then takes the same one. The
        // number UDP picks is often held on TCP already, so a new one is drawn.
        let mut attempts = 1;
        let (quic, web_socket) = loop {
            let quic = bind_dual_stack(port_num, |address| {
                let endpoint = quinn::Endpoint::server(server_config.clone(), address)?;
                tracing::info!(listen_address = %address, "QUIC and WebTransport server ready");
                Ok(endpoint)
            })?;
            match WebSocketListener::bind(
                quic.local_addr()?.port(),
                certificate.clone(),
                protocols.clone(),
                refusing.clone(),
            ) {
                Ok(web_socket) => break (quic, web_socket),
                Err(error) if port_num == 0 && attempts < EPHEMERAL_PORT_ATTEMPTS => {
                    tracing::debug!(%error, "drawing another ephemeral port for WebSocket");
                    attempts += 1;
                }
                Err(error) => return Err(error),
            }
        };

        Ok(NativeConnectionCreator {
            endpoint: NativeEndpoint::Server(Box::new(NativeServer { quic, web_socket })),
            protocols,
            refusing,
            web_socket_sessions: Arc::default(),
        })
    }

    async fn create_new_transport(
        &self,
        target: &ConnectTarget,
        timing: &mut ConnectTiming,
    ) -> anyhow::Result<BoxedConnection> {
        let client = match &self.endpoint {
            NativeEndpoint::Client(client) => client,
            NativeEndpoint::Server(_) => {
                anyhow::bail!("Cannot create_new_transport on a server endpoint")
            }
        };
        match target.transport {
            ClientTransport::Quic => {
                let connection = target
                    .connect_quic(&client.endpoint, client.quic_config.clone(), timing)
                    .await?;
                Ok(Box::new(QUICConnection::new(connection)))
            }
            ClientTransport::WebTransport => {
                let connection = target
                    .connect_quic(
                        &client.endpoint,
                        client.web_transport_config.clone(),
                        timing,
                    )
                    .await?;
                timing.enter(ConnectPhase::WebTransportConnect);
                let session = connect_session(connection, target, &self.protocols).await?;
                Ok(Box::new(WtConnection::new(session)))
            }
            ClientTransport::WebSocket => {
                let connection = websocket_client::connect(
                    target,
                    client.web_socket_crypto.clone(),
                    &self.protocols,
                    timing,
                )
                .await?;
                self.web_socket_sessions.track(connection.transport_ended());
                Ok(Box::new(connection))
            }
        }
    }

    async fn accept_new_transport(&self) -> Result<TransportAccepting, AcceptError> {
        let server = match &self.endpoint {
            NativeEndpoint::Server(server) => server,
            NativeEndpoint::Client(_) => Err(anyhow::anyhow!(
                "Cannot accept_new_transport on a client endpoint"
            ))?,
        };
        loop {
            tokio::select! {
                incoming = server.quic.accept() => {
                    let incoming = incoming.ok_or(AcceptError::EndpointClosing)?;
                    if self.refusing.load(Ordering::SeqCst) {
                        incoming.refuse();
                        continue;
                    }
                    let mut timing = ConnectTiming::accept();
                    timing.set_attempt_id(incoming.orig_dst_cid().to_string());
                    timing.set_remote_address(incoming.remote_address());
                    return Ok(Box::pin(accept_quic(incoming, self.protocols.clone(), timing)));
                }
                accepted = server.web_socket.accept() => {
                    let connection = accepted?;
                    self.web_socket_sessions.track(connection.transport_ended());
                    let connection: BoxedConnection = Box::new(connection);
                    return Ok(Box::pin(std::future::ready(Ok(connection))));
                }
            }
        }
    }

    fn refuse_new_connections(&self) {
        self.refusing.store(true, Ordering::SeqCst);
    }

    async fn wait_idle(&self) {
        self.endpoint.quinn_endpoint().wait_idle().await;
        self.web_socket_sessions.wait_idle().await;
    }

    fn local_port(&self) -> anyhow::Result<u16> {
        Ok(self.endpoint.quinn_endpoint().local_addr()?.port())
    }
}

async fn accept_quic(
    incoming: quinn::Incoming,
    protocols: ApplicationProtocols,
    mut timing: ConnectTiming,
) -> anyhow::Result<BoxedConnection> {
    let accepted = handshake_quic(incoming, protocols, &mut timing).await;
    timing.finish(&accepted);
    accepted
}

async fn handshake_quic(
    incoming: quinn::Incoming,
    protocols: ApplicationProtocols,
    timing: &mut ConnectTiming,
) -> anyhow::Result<BoxedConnection> {
    timing.enter(ConnectPhase::QuicHandshake);
    let mut connecting = incoming.accept()?;
    // `None` after a HelloRetryRequest: quinn already reports the server name, but only the
    // client's second ClientHello settles the ALPN.
    let early_alpn = negotiated_alpn(connecting.handshake_data().await?);
    if early_alpn.as_deref() == Some(web_transport_quinn::ALPN) {
        let Ok((connection, handshake)) = connecting.into_0rtt() else {
            unreachable!("quinn lets a server send before every handshake completes");
        };
        return accept_web_transport(connection, handshake, &protocols, timing).await;
    }

    let connection = connecting.await?;
    let alpn = connection
        .handshake_data()
        .and_then(negotiated_alpn)
        .ok_or_else(|| anyhow::anyhow!("No ALPN protocol negotiated"))?;
    if alpn == web_transport_quinn::ALPN {
        accept_web_transport(connection, std::future::ready(()), &protocols, timing).await
    } else if protocols.quic_alpns.contains(&alpn.as_str()) {
        timing.set_transport("QUIC");
        Ok(Box::new(QUICConnection::new(connection)))
    } else {
        anyhow::bail!("Unsupported ALPN: {alpn:?}")
    }
}

/// Sends the HTTP/3 SETTINGS without waiting for `handshake`. A browser sends its CONNECT only
/// after it has read them, so waiting would cost it a round trip. Only SETTINGS may go out that
/// early: the CONNECT is answered once `handshake` has ended.
async fn accept_web_transport(
    connection: quinn::Connection,
    handshake: impl Future,
    protocols: &ApplicationProtocols,
    timing: &mut ConnectTiming,
) -> anyhow::Result<BoxedConnection> {
    timing.set_transport("WebTransport");
    let established = async {
        handshake.await;
        match connection.close_reason() {
            // An application close arrives only over a completed handshake (RFC 9000 10.2.3).
            None | Some(quinn::ConnectionError::ApplicationClosed(_)) => {
                timing.enter(ConnectPhase::WebTransportAccept);
                Ok(())
            }
            Some(error) => Err(anyhow::Error::from(error)),
        }
    };
    let request = web_transport_quinn::Request::accept(connection.clone()).err_into();
    // `biased` reports a failed handshake as itself, not as the SETTINGS exchange it broke.
    let ((), request) = tokio::try_join!(biased; established, request)?;
    timing.enter(ConnectPhase::WebTransportRespond);
    let session = accept_session(request, protocols).await?;
    Ok(Box::new(WtConnection::new(session)))
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, sync::Arc, time::Duration};

    use bytes::BytesMut;
    use quinn::rustls::{
        self,
        client::{KeyShareSelection, KeyShareSelector},
        crypto::SupportedKxGroup,
    };
    use tokio::{net::UdpSocket, sync::Notify};

    use super::NativeConnectionCreator;
    use crate::CertificateVerification;
    use crate::modules::{
        moqt::version::{DEFAULT_VERSIONS, application_protocols},
        test_support::{
            HANDSHAKE_TIMEOUT, WRITTEN, assert_both_sides_open_streams, capture_telemetry,
            connect_sessions, connect_transports, connect_transports_to, native_client, quic_peer,
            self_signed_server_config, server_transport_creator, silent_quic_peer,
            spawn_native_server, within,
        },
        transport::{
            accept_error::AcceptError,
            application_protocol::{ApplicationProtocols, NegotiatedProtocol},
            client_crypto::client_crypto,
            connect_target::ConnectTarget,
            connect_timing::ConnectTiming,
            qmux::in_memory::read_to_end,
            transport_connection::BoxedConnection,
            transport_connection_creator::TransportConnectionCreator,
        },
    };

    #[tokio::test]
    async fn raw_quic_connections_report_the_alpn_they_negotiated() {
        // Act
        let (client, server) = connect_transports(
            "native-alpn",
            "moqt",
            "",
            ApplicationProtocols {
                quic_alpns: vec!["moqt-b", "moqt-a"],
                web_transport: vec![],
            },
            ApplicationProtocols {
                quic_alpns: vec!["moqt-a"],
                web_transport: vec![],
            },
        )
        .await;

        // Assert
        let expected = NegotiatedProtocol::Quic {
            alpn: "moqt-a".to_string(),
        };
        assert_eq!(client.negotiated_protocol(), expected);
        assert_eq!(server.negotiated_protocol(), expected);
    }

    #[tokio::test]
    async fn web_transport_sessions_carry_the_subprotocol_the_server_prefers() {
        // Act
        let (client, server) = connect_transports(
            "native-wt-protocol",
            "https",
            "/moq",
            ApplicationProtocols {
                quic_alpns: vec![],
                web_transport: vec!["moqt-b", "moqt-a"],
            },
            ApplicationProtocols {
                quic_alpns: vec![],
                web_transport: vec!["moqt-a", "moqt-b"],
            },
        )
        .await;

        // Assert
        let expected = NegotiatedProtocol::WebTransport {
            protocol: Some("moqt-b".to_string()),
        };
        assert_eq!(client.negotiated_protocol(), expected);
        assert_eq!(server.negotiated_protocol(), expected);
    }

    #[tokio::test]
    async fn web_transport_sessions_keep_more_than_a_hundred_streams_of_each_kind_open() {
        // Arrange
        let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();
        let (client, server) = connect_transports(
            "native-wt-bidi-streams",
            "https",
            "/moq",
            protocols.clone(),
            protocols,
        )
        .await;

        // Act / Assert
        assert_both_sides_open_streams(&client, &server).await;
    }

    #[tokio::test]
    async fn web_transport_sessions_without_a_shared_subprotocol_carry_none() {
        // Act
        let (client, server) = connect_transports(
            "native-wt-no-protocol",
            "https",
            "/moq",
            ApplicationProtocols {
                quic_alpns: vec![],
                web_transport: vec!["moqt-a"],
            },
            ApplicationProtocols {
                quic_alpns: vec![],
                web_transport: vec!["moqt-b"],
            },
        )
        .await;

        // Assert
        let expected = NegotiatedProtocol::WebTransport { protocol: None };
        assert_eq!(client.negotiated_protocol(), expected);
        assert_eq!(server.negotiated_protocol(), expected);
    }

    /// Forwards one client to `server_port`, but holds back what the client sends once the
    /// server's TLS messages have passed: the server lacks the client's Finished until `release`.
    async fn path_holding_the_client_finished(server_port: u16, release: Arc<Notify>) -> u16 {
        const TLS_FLIGHT_MIN_LEN: usize = 1000;
        let client_side = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let server_side = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        server_side
            .connect((Ipv4Addr::LOCALHOST, server_port))
            .await
            .unwrap();
        let port = client_side.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut from_client = vec![0; 65536];
            let mut from_server = vec![0; 65536];
            let mut client = None;
            let mut holding = false;
            let mut held = Vec::new();
            loop {
                tokio::select! {
                    received = client_side.recv_from(&mut from_client) => {
                        let (len, address) = received.unwrap();
                        client = Some(address);
                        if holding {
                            held.push(from_client[..len].to_vec());
                        } else {
                            server_side.send(&from_client[..len]).await.unwrap();
                        }
                    }
                    received = server_side.recv(&mut from_server) => {
                        let len = received.unwrap();
                        holding |= len >= TLS_FLIGHT_MIN_LEN;
                        client_side.send_to(&from_server[..len], client.unwrap()).await.unwrap();
                    }
                    () = release.notified() => break,
                }
            }
            for datagram in held {
                server_side.send(&datagram).await.unwrap();
            }
            while let Ok((len, _)) = client_side.recv_from(&mut from_client).await {
                server_side.send(&from_client[..len]).await.unwrap();
            }
        });
        port
    }

    async fn assert_settings_arrive(connection: &quinn::Connection) {
        let mut control = within(connection.accept_uni()).await.unwrap();
        let mut stream_and_frame_type = [0xff; 2];
        within(control.read_exact(&mut stream_and_frame_type))
            .await
            .unwrap();
        // An HTTP/3 control stream (0x00) that starts with SETTINGS (0x04)
        assert_eq!(stream_and_frame_type, [0x00, 0x04]);
    }

    #[tokio::test]
    async fn web_transport_settings_arrive_before_the_server_has_the_client_finished() {
        // Arrange
        let server: NativeConnectionCreator = server_transport_creator("native-wt-early-settings");
        let release = Arc::new(Notify::new());
        let port = path_holding_the_client_finished(server.local_port().unwrap(), release).await;
        tokio::spawn(async move { server.accept_new_transport().await.unwrap().await });

        // Act
        let client = within(silent_quic_peer(port, web_transport_quinn::ALPN)).await;

        // Assert
        assert_settings_arrive(&client).await;
    }

    #[tokio::test]
    async fn a_client_leaving_after_its_handshake_is_logged_as_leaving_before_its_connect() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let server: NativeConnectionCreator = server_transport_creator("native-wt-leaves");
        let release = Arc::new(Notify::new());
        let port =
            path_holding_the_client_finished(server.local_port().unwrap(), release.clone()).await;

        // Act: the client's Finished and its close reach the server together
        let (accepted, ()) = within(async {
            tokio::join!(
                async { server.accept_new_transport().await.unwrap().await },
                async {
                    let client = silent_quic_peer(port, web_transport_quinn::ALPN).await;
                    client.close(7u32.into(), b"left");
                    release.notify_one();
                }
            )
        })
        .await;

        // Assert
        assert!(accepted.is_err());
        let accepts = telemetry.events("transport accept finished");
        assert_eq!(
            accepts[0].field("pending_phase"),
            Some("web_transport_accept")
        );
        assert!(accepts[0].field("quic_handshake_ms").is_some());
    }

    #[tokio::test]
    async fn a_web_transport_handshake_the_client_refuses_fails_the_accept() {
        // Arrange
        let server: NativeConnectionCreator = server_transport_creator("native-wt-refused");
        let untrusted = self_signed_server_config("native-wt-refused-other").cert_path;
        let crypto = client_crypto(&CertificateVerification::TrustedCertificates(
            untrusted.into(),
        ))
        .unwrap();
        let port = server.local_port().unwrap();

        // Act
        let (connected, accepted) = within(async {
            tokio::join!(quic_peer(crypto, port, web_transport_quinn::ALPN), async {
                server.accept_new_transport().await.unwrap().await
            })
        })
        .await;

        // Assert
        connected.unwrap_err();
        let error = accepted.err().unwrap();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(quinn::ConnectionError::ConnectionClosed(_))
            ),
            "{error:#}"
        );
    }

    /// Offers no key share at first, so the server answers with a HelloRetryRequest.
    #[derive(Debug)]
    struct NoKeyShare;

    impl KeyShareSelector for NoKeyShare {
        fn select_key_shares(
            &self,
            _hint: Option<usize>,
            _supported: &[&'static dyn SupportedKxGroup],
        ) -> KeyShareSelection {
            KeyShareSelection::new()
        }
    }

    fn retried_crypto() -> rustls::ClientConfig {
        let mut crypto = client_crypto(&CertificateVerification::Disabled).unwrap();
        crypto.kx_selector = &NoKeyShare;
        crypto
    }

    #[tokio::test]
    async fn a_web_transport_client_connects_after_a_hello_retry_request() {
        // Arrange
        let server: NativeConnectionCreator = server_transport_creator("native-wt-retry");
        let port = server.local_port().unwrap();
        tokio::spawn(async move { server.accept_new_transport().await.unwrap().await });

        // Act
        let client = within(quic_peer(retried_crypto(), port, web_transport_quinn::ALPN))
            .await
            .unwrap();

        // Assert
        assert_settings_arrive(&client).await;
    }

    #[tokio::test]
    async fn a_raw_quic_client_connects_after_a_hello_retry_request() {
        // Arrange
        let server: NativeConnectionCreator = server_transport_creator("native-quic-retry");
        let port = server.local_port().unwrap();
        let alpn = server.protocols.quic_alpns[0];

        // Act
        let (client, accepted) = within(async {
            tokio::join!(quic_peer(retried_crypto(), port, alpn), async {
                server.accept_new_transport().await.unwrap().await
            })
        })
        .await;

        // Assert
        client.unwrap();
        assert_eq!(
            accepted.unwrap().negotiated_protocol(),
            NegotiatedProtocol::Quic {
                alpn: alpn.to_string()
            }
        );
    }

    #[tokio::test]
    async fn native_client_connects_over_raw_quic_with_moqt_scheme() {
        // Arrange
        let (port, accept) = spawn_native_server("native-quic");

        // Act
        let result = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept).await;

        // Assert
        result.unwrap();
    }

    #[tokio::test]
    async fn native_client_connects_over_web_transport_with_https_scheme() {
        // Arrange
        let (port, accept) = spawn_native_server("native-wt");

        // Act
        let result = connect_sessions(&format!("https://127.0.0.1:{port}/moq"), accept).await;

        // Assert
        result.unwrap();
    }

    #[tokio::test]
    async fn native_client_connects_to_an_ipv6_loopback_server_over_quic_and_web_transport() {
        let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();
        for (scheme, path) in [("moqt", ""), ("https", "/moq")] {
            // Arrange
            let server_protocols = protocols.clone();

            // Act
            let (_client, _server) = connect_transports_to(
                "native-ipv6-loopback",
                "[::1]",
                scheme,
                path,
                server_protocols,
                protocols.clone(),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn web_socket_sessions_carry_the_alpn_the_subprotocol_names() {
        // Act
        let (client, server) = connect_transports(
            "native-ws-alpn",
            "wss",
            "/moq",
            ApplicationProtocols {
                quic_alpns: vec!["moq-00"],
                web_transport: vec![],
            },
            ApplicationProtocols {
                quic_alpns: vec!["moq-00"],
                web_transport: vec![],
            },
        )
        .await;

        // Assert
        let expected = NegotiatedProtocol::WebSocket {
            alpn: Some("moq-00".to_string()),
        };
        assert_eq!(client.negotiated_protocol(), expected);
        assert_eq!(server.negotiated_protocol(), expected);
        assert!(client.addresses().remote.is_some());
    }

    #[tokio::test]
    async fn native_client_connects_over_web_socket_with_wss_scheme() {
        // Arrange
        let (port, accept) = spawn_native_server("native-ws");

        // Act
        let result = connect_sessions(&format!("wss://127.0.0.1:{port}/moq"), accept).await;

        // Assert
        result.unwrap();
    }

    #[tokio::test]
    async fn native_client_connects_over_web_socket_to_a_host_name() {
        // Arrange
        let (port, accept) = spawn_native_server("native-ws-localhost");

        // Act
        let result = connect_sessions(&format!("wss://localhost:{port}/moq"), accept).await;

        // Assert
        result.unwrap();
    }

    /// `None` when the connect fails, as it does for a certificate the client does not trust.
    async fn connect_trusting(
        server: &NativeConnectionCreator,
        scheme: &str,
        trusted_cert_path: &str,
    ) -> Option<(BoxedConnection, BoxedConnection)> {
        let client = NativeConnectionCreator::client(
            &CertificateVerification::TrustedCertificates(trusted_cert_path.into()),
            application_protocols(DEFAULT_VERSIONS).unwrap(),
            crate::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        )
        .unwrap();
        let port = server.local_port().unwrap();
        let target = ConnectTarget::parse(&format!("{scheme}://127.0.0.1:{port}/moq")).unwrap();
        let mut timing = ConnectTiming::connect();
        let accept = async {
            loop {
                if let Ok(accepted) = server.accept_new_transport().await.unwrap().await {
                    return accepted;
                }
            }
        };
        tokio::pin!(accept);
        let connect = client.create_new_transport(&target, &mut timing);
        tokio::pin!(connect);
        tokio::select! {
            connected = &mut connect => {
                let connected = connected.ok()?;
                Some((connected, accept.await))
            }
            accepted = &mut accept => Some((connect.await.ok()?, accepted)),
        }
    }

    #[tokio::test]
    async fn a_replaced_certificate_reaches_new_connections_and_keeps_open_ones_running() {
        for scheme in ["moqt", "https", "wss"] {
            // Arrange
            let served = self_signed_server_config("native-cert-served");
            let old_cert_path = self_signed_server_config("native-cert-old").cert_path;
            std::fs::copy(&served.cert_path, &old_cert_path).unwrap();
            let next = self_signed_server_config("native-cert-next");
            let server = NativeConnectionCreator::server(
                &served.cert_path,
                &served.key_path,
                0,
                served.keep_alive_interval_sec,
                application_protocols(DEFAULT_VERSIONS).unwrap(),
                served.max_concurrent_bidi_streams,
            )
            .unwrap();
            let (client_side, server_side) =
                within(connect_trusting(&server, scheme, &old_cert_path))
                    .await
                    .unwrap_or_else(|| panic!("{scheme}: the first certificate is trusted"));
            assert!(
                within(connect_trusting(&server, scheme, &next.cert_path))
                    .await
                    .is_none(),
                "{scheme}: the next certificate is not served yet"
            );

            // Act
            std::fs::copy(&next.cert_path, &served.cert_path).unwrap();
            std::fs::copy(&next.key_path, &served.key_path).unwrap();
            within(async {
                while connect_trusting(&server, scheme, &next.cert_path)
                    .await
                    .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;

            // Assert
            assert!(
                within(connect_trusting(&server, scheme, &old_cert_path))
                    .await
                    .is_none(),
                "{scheme}: the old certificate is still served"
            );
            let mut sender = client_side.open_uni().await.unwrap();
            sender.send(&BytesMut::from(WRITTEN)).await.unwrap();
            let mut receiver = within(server_side.accept_uni()).await.unwrap();
            sender.close().unwrap();
            let received = within(read_to_end(&mut receiver)).await;
            assert_eq!(received.unwrap(), WRITTEN, "{scheme}");
            assert_both_sides_open_streams(&client_side, &server_side).await;
        }
    }

    #[tokio::test]
    async fn a_dropped_server_frees_its_web_socket_port() {
        // Arrange
        let config = self_signed_server_config("native-ws-rebind");
        let server = NativeConnectionCreator::server(
            &config.cert_path,
            &config.key_path,
            0,
            config.keep_alive_interval_sec,
            application_protocols(DEFAULT_VERSIONS).unwrap(),
            config.max_concurrent_bidi_streams,
        )
        .unwrap();
        let port = server.local_port().unwrap();

        // Act: the aborted accept task releases the listener on its next poll
        drop(server);
        tokio::task::yield_now().await;
        let rebound = NativeConnectionCreator::server(
            &config.cert_path,
            &config.key_path,
            port,
            config.keep_alive_interval_sec,
            application_protocols(DEFAULT_VERSIONS).unwrap(),
            config.max_concurrent_bidi_streams,
        );

        // Assert
        rebound.unwrap();
    }

    #[tokio::test]
    async fn a_refusing_server_answers_the_web_socket_upgrade_with_503() {
        // Arrange
        let server: NativeConnectionCreator = server_transport_creator("native-ws-refuse");
        let port = server.local_port().unwrap();
        server.refuse_new_connections();
        let client = NativeConnectionCreator::client(
            &CertificateVerification::Disabled,
            application_protocols(DEFAULT_VERSIONS).unwrap(),
            crate::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        )
        .unwrap();
        let target = ConnectTarget::parse(&format!("wss://127.0.0.1:{port}/moq")).unwrap();

        // Act
        let mut timing = ConnectTiming::connect();
        let error = within(client.create_new_transport(&target, &mut timing))
            .await
            .unwrap_err();

        // Assert
        assert!(format!("{error:#}").contains("503"), "{error:#}");
    }

    #[tokio::test]
    async fn native_client_connects_over_web_transport_to_a_host_name() {
        // Arrange
        let (port, accept) = spawn_native_server("native-wt-localhost");

        // Act
        let result = connect_sessions(&format!("https://localhost:{port}/moq"), accept).await;

        // Assert
        result.unwrap();
    }

    #[tokio::test]
    async fn native_client_rejects_unknown_scheme() {
        // Act
        let result = native_client().connect("http://127.0.0.1:1").await;

        // Assert
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn accept_on_a_closed_endpoint_reports_endpoint_closing() {
        // Arrange
        let server: NativeConnectionCreator = server_transport_creator("native-closed");
        server.endpoint.quinn_endpoint().close(0u32.into(), b"");

        // Act
        let result = tokio::time::timeout(HANDSHAKE_TIMEOUT, server.accept_new_transport()).await;

        // Assert
        assert!(matches!(result, Ok(Err(AcceptError::EndpointClosing))));
    }
}
