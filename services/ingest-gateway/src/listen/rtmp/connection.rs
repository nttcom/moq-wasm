use std::{collections::VecDeque, sync::Arc};

use anyhow::{Context, Result, bail};
use rml_rtmp::sessions::ServerSessionResult;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::{Instant, timeout, timeout_at},
};
use tokio_rustls::TlsAcceptor;

use super::{
    chunk_guard::GuardedSession,
    handshake::perform_handshake,
    session::{IDLE_TIMEOUT, PUBLISH_TIMEOUT, RtmpState, handle_event},
};
use crate::listen::ingest_publisher::IngestOptions;

pub async fn run_rtmp_listener(
    addr: String,
    tls: Option<TlsAcceptor>,
    options: IngestOptions,
    connections: Arc<Semaphore>,
) -> Result<()> {
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind RTMP listener on {addr}"))?;
    match tls {
        Some(_) => tracing::info!(listen_address = %addr, "RTMPS listener started"),
        None => tracing::info!(listen_address = %addr, "RTMP listener started"),
    }
    serve(listener, tls, options, connections).await
}

async fn serve(
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    options: IngestOptions,
    connections: Arc<Semaphore>,
) -> Result<()> {
    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "RTMP accept failed");
                continue;
            }
        };
        let label = peer.to_string();
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            tracing::warn!(remote_address = %label, "RTMP connection refused: too many connections");
            continue;
        };
        let tls = tls.clone();
        let options = options.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let result = match tls {
                Some(acceptor) => handle_tls_connection(&acceptor, socket, &label, &options).await,
                None => handle_connection(socket, &label, &options, false).await,
            };
            if let Err(err) = result {
                tracing::warn!(remote_address = %label, error = ?err, "RTMP connection failed");
            }
        });
    }
}

async fn handle_tls_connection(
    acceptor: &TlsAcceptor,
    socket: TcpStream,
    label: &str,
    options: &IngestOptions,
) -> Result<()> {
    let publish_by = Instant::now() + PUBLISH_TIMEOUT;
    let handshake = async {
        // A TCP health check closes without sending a byte.
        if socket.peek(&mut [0u8; 1]).await? == 0 {
            tracing::debug!(remote_address = %label, "RTMPS client closed without sending anything");
            return Ok(None);
        }
        let stream = acceptor
            .accept(socket)
            .await
            .context("TLS handshake failed")?;
        anyhow::Ok(Some(stream))
    };
    let Some(socket) = timeout_at(publish_by, handshake)
        .await
        .context("TLS handshake timed out")??
    else {
        return Ok(());
    };
    handle_session(socket, label, options, true, publish_by).await
}

async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin>(
    socket: S,
    label: &str,
    options: &IngestOptions,
    tls: bool,
) -> Result<()> {
    let publish_by = Instant::now() + PUBLISH_TIMEOUT;
    handle_session(socket, label, options, tls, publish_by).await
}

/// `publish_by` counts from the accept, so it covers the TLS handshake too.
async fn handle_session<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: S,
    label: &str,
    options: &IngestOptions,
    tls: bool,
    publish_by: Instant,
) -> Result<()> {
    tracing::debug!(remote_address = %label, "RTMP handshake started");
    let mut buf = [0u8; 4096];
    let Some(leftover) = timeout_at(publish_by, perform_handshake(&mut socket, label))
        .await
        .context("RTMP handshake timed out")??
    else {
        tracing::debug!(remote_address = %label, "RTMP client closed without sending anything");
        return Ok(());
    };

    let (mut session, initial_results) = GuardedSession::new()?;
    let mut state = RtmpState::new(options, label.to_string(), tls);
    state.publish_by = publish_by;

    handle_results(&mut session, &mut socket, initial_results, &mut state).await?;
    if !leftover.is_empty() {
        let results = session.handle_input(&leftover, !state.streams.is_empty())?;
        handle_results(&mut session, &mut socket, results, &mut state).await?;
    }

    tracing::info!(remote_address = %label, "RTMP session ready");
    while !state.closing {
        if state.streams.is_empty() && Instant::now() >= state.publish_by {
            bail!("RTMP client published nothing within the publish timeout");
        }
        let read = timeout_at(state.io_deadline(), socket.read(&mut buf))
            .await
            .with_context(|| {
                if state.streams.is_empty() {
                    "RTMP client published nothing within the publish timeout"
                } else {
                    "RTMP client sent nothing within the idle timeout"
                }
            })??;
        if read == 0 {
            tracing::info!(remote_address = %label, "RTMP client closed");
            break;
        }

        let results = session.handle_input(&buf[..read], !state.streams.is_empty())?;
        handle_results(&mut session, &mut socket, results, &mut state).await?;
    }
    if state.closing {
        tracing::debug!(remote_address = %label, "RTMP connection closed after a refused or stopped publish");
        let _ = timeout(IDLE_TIMEOUT, socket.shutdown()).await;
    }

    Ok(())
}

async fn handle_results<S: AsyncWrite + Unpin>(
    session: &mut GuardedSession,
    socket: &mut S,
    results: Vec<ServerSessionResult>,
    state: &mut RtmpState,
) -> Result<()> {
    let mut queue: VecDeque<ServerSessionResult> = results.into();

    while let Some(result) = queue.pop_front() {
        match result {
            ServerSessionResult::OutboundResponse(packet) => {
                timeout_at(state.io_deadline(), socket.write_all(&packet.bytes))
                    .await
                    .context("RTMP client did not read in time")?
                    .context("send RTMP packet")?
            }
            ServerSessionResult::RaisedEvent(event) if !state.closing => {
                handle_event(session, &mut queue, event, state).await?;
            }
            ServerSessionResult::RaisedEvent(_) => {}
            ServerSessionResult::UnhandleableMessageReceived(payload) => {
                tracing::warn!(remote_address = %state.label, rtmp_message_type_id = payload.type_id, payload_bytes = payload.data.len(), "unhandled RTMP message");
            }
        }
    }
    timeout_at(state.io_deadline(), socket.flush())
        .await
        .context("RTMP client did not read in time")?
        .context("send RTMP packet")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc, time::Duration};

    use auth_token::{decode_unverified_claims, verify_signature};
    use bytes::Bytes;
    use moqt::{TerminationErrorCode, TrackNamespace, server::CertificateFiles};
    use rml_rtmp::{
        chunk_io::ChunkSerializer,
        handshake::{Handshake, HandshakeProcessResult, PeerType},
        messages::{MessagePayload, RtmpMessage},
        rml_amf0::Amf0Value,
        sessions::{
            ClientSession, ClientSessionConfig, ClientSessionEvent, ClientSessionResult,
            PublishRequestType,
        },
        time::RtmpTimestamp,
    };
    use tokio::time::Instant;
    use tokio_rustls::{
        TlsConnector,
        rustls::{
            ClientConfig, RootCertStore,
            crypto::aws_lc_rs,
            pki_types::{CertificateDer, ServerName, pem::PemObject},
        },
    };

    use moqt::RequestErrorCode;

    use super::*;
    use crate::{
        listen::{rtmp::tls_acceptor, test_options},
        test_support::{
            CapturedLogs, KEY_ID, KEY_NAMESPACE, KEY_SECRET, Refuse, RefusingRelay, TEST_TIMEOUT,
            TestRelay, keyed_registry, self_signed_cert, token_values,
        },
    };

    /// AAC-LC 44.1 kHz stereo; makes the gateway declare an audio track.
    const AAC_SEQUENCE_HEADER: &[u8] = &[0xaf, 0x00, 0x12, 0x10];
    const AAC_FRAME: &[u8] = &[0xaf, 0x01, 0x21, 0x00, 0x03, 0x40, 0x68, 0x1c];

    fn options() -> IngestOptions {
        test_options(None)
    }

    async fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    fn tls_endpoints(name: &str) -> (TlsAcceptor, TlsConnector) {
        let CertificateFiles {
            cert_path,
            key_path,
        } = self_signed_cert(name);
        let acceptor = tls_acceptor(Path::new(&cert_path), Path::new(&key_path)).unwrap();
        (acceptor, connector_trusting(&cert_path))
    }

    fn connector_trusting(cert_path: &str) -> TlsConnector {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(cert_path).unwrap())
            .unwrap();
        let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        TlsConnector::from(Arc::new(config))
    }

    async fn rtmps_connection(
        acceptor: &TlsAcceptor,
        connector: &TlsConnector,
    ) -> std::io::Result<(
        tokio_rustls::client::TlsStream<TcpStream>,
        tokio_rustls::server::TlsStream<TcpStream>,
    )> {
        let (client, server) = connected_pair().await;
        let name = ServerName::try_from("localhost").unwrap();
        let (client, server) =
            tokio::join!(connector.connect(name, client), acceptor.accept(server));
        Ok((client?, server?))
    }

    async fn complete_client_handshake<S: AsyncRead + AsyncWrite + Unpin>(client: &mut S) {
        let mut handshake = Handshake::new(PeerType::Client);
        let p0_and_p1 = handshake.generate_outbound_p0_and_p1().unwrap();
        client.write_all(&p0_and_p1).await.unwrap();
        let mut buf = [0u8; 4096];
        loop {
            let read = client.read(&mut buf).await.unwrap();
            match handshake.process_bytes(&buf[..read]).unwrap() {
                HandshakeProcessResult::InProgress { response_bytes } => {
                    client.write_all(&response_bytes).await.unwrap();
                }
                HandshakeProcessResult::Completed { response_bytes, .. } => {
                    client.write_all(&response_bytes).await.unwrap();
                    return;
                }
            }
        }
    }

    /// Sends `request` and what the server's answers lead to; `true` once the
    /// server raises an event `accepted` matches, `false` once it closes the
    /// connection.
    async fn send_until<S: AsyncRead + AsyncWrite + Unpin>(
        client: &mut S,
        session: &mut ClientSession,
        request: ClientSessionResult,
        accepted: fn(&ClientSessionEvent) -> bool,
    ) -> bool {
        let mut results = VecDeque::from([request]);
        let mut buf = [0u8; 4096];
        loop {
            let mut done = false;
            while let Some(result) = results.pop_front() {
                match result {
                    ClientSessionResult::OutboundResponse(packet) => {
                        client.write_all(&packet.bytes).await.unwrap();
                    }
                    ClientSessionResult::RaisedEvent(event) => done |= accepted(&event),
                    _ => {}
                }
            }
            if done {
                return true;
            }
            match client.read(&mut buf).await {
                Ok(read) if read > 0 => results.extend(session.handle_input(&buf[..read]).unwrap()),
                _ => return false,
            }
        }
    }

    async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
        client: &mut S,
        app_name: &str,
    ) -> ClientSession {
        complete_client_handshake(client).await;
        let (mut session, _) = ClientSession::new(ClientSessionConfig::new()).unwrap();
        let request = session.request_connection(app_name.to_string()).unwrap();
        let connected = send_until(client, &mut session, request, |event| {
            matches!(event, ClientSessionEvent::ConnectionRequestAccepted)
        })
        .await;
        assert!(connected, "the server closed the connection");
        session
    }

    /// `Some` once the publish is accepted, `None` if the server closes the connection.
    async fn publish<S: AsyncRead + AsyncWrite + Unpin>(
        client: &mut S,
        app_name: &str,
        stream_key: &str,
    ) -> Option<ClientSession> {
        let mut session = connect(client, app_name).await;
        let request = session
            .request_publishing(stream_key.to_string(), PublishRequestType::Live)
            .unwrap();
        send_until(client, &mut session, request, |event| {
            matches!(event, ClientSessionEvent::PublishRequestAccepted)
        })
        .await
        .then_some(session)
    }

    /// One `publish` command per stream key on stream 1, to send in one write.
    fn publish_commands(stream_keys: &[&str]) -> Vec<u8> {
        let mut serializer = ChunkSerializer::new();
        let mut bytes = Vec::new();
        for (transaction_id, stream_key) in (3..).zip(stream_keys) {
            let command = RtmpMessage::Amf0Command {
                command_name: "publish".to_string(),
                transaction_id: f64::from(transaction_id),
                command_object: Amf0Value::Null,
                additional_arguments: vec![
                    Amf0Value::Utf8String(stream_key.to_string()),
                    Amf0Value::Utf8String("live".to_string()),
                ],
            };
            let payload = command
                .into_message_payload(RtmpTimestamp::new(0), 1)
                .unwrap();
            bytes.extend(serializer.serialize(&payload, false, false).unwrap().bytes);
        }
        bytes
    }

    fn audio_packet(session: &mut ClientSession, data: &'static [u8]) -> Bytes {
        match session
            .publish_audio_data(Bytes::from_static(data), RtmpTimestamp::new(0), false)
            .unwrap()
        {
            ClientSessionResult::OutboundResponse(packet) => packet.bytes.into(),
            _ => unreachable!("publishing audio sends a packet"),
        }
    }

    async fn read_until_closed<S: AsyncRead + Unpin>(client: &mut S) {
        let mut buf = [0u8; 4096];
        while matches!(client.read(&mut buf).await, Ok(read) if read > 0) {}
    }

    #[tokio::test]
    async fn a_client_that_closes_without_sending_anything_is_not_a_failure() {
        // Arrange
        let (client, server) = connected_pair().await;
        drop(client);

        // Act
        let result = handle_connection(server, "test", &options(), false).await;

        // Assert
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_client_that_closes_during_the_handshake_is_a_failure() {
        // Arrange
        let (mut client, server) = connected_pair().await;
        client.write_all(&[3]).await.unwrap();
        drop(client);

        // Act
        let result = handle_connection(server, "test", &options(), false).await;

        // Assert
        assert!(result.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_silent_before_the_handshake_is_dropped() {
        // Arrange
        let (mut client, server) = connected_pair().await;
        let started = Instant::now();

        // Act
        let result = timeout(
            IDLE_TIMEOUT * 2,
            handle_connection(server, "test", &options(), false),
        )
        .await
        .expect("the silent client is still connected");

        // Assert
        assert!(result.is_err());
        assert!(started.elapsed() >= IDLE_TIMEOUT);
        read_until_closed(&mut client).await;
    }

    #[tokio::test]
    async fn a_client_silent_after_the_handshake_is_dropped() {
        // Arrange
        let (mut client, server) = connected_pair().await;
        let session = tokio::spawn(async move {
            let started = Instant::now();
            let result = handle_connection(server, "test", &options(), false).await;
            (result, started.elapsed())
        });
        complete_client_handshake(&mut client).await;
        // The server sends its first session packet only after the handshake timeout is gone,
        // so reading it proves the handshake has completed before the clock pauses.
        let mut first_packet_byte = [0u8; 1];
        client.read_exact(&mut first_packet_byte).await.unwrap();
        tokio::time::pause();

        // Act
        let (result, elapsed) = timeout(IDLE_TIMEOUT * 2, session)
            .await
            .expect("the silent client is still connected")
            .unwrap();

        // Assert
        assert!(result.is_err());
        assert!(elapsed >= IDLE_TIMEOUT);
        read_until_closed(&mut client).await;
    }

    #[tokio::test]
    async fn an_rtmps_client_completes_the_rtmp_handshake() {
        // Arrange
        let (acceptor, connector) = tls_endpoints("rtmps-handshake");
        let (client, server) = connected_pair().await;
        let session = tokio::spawn(async move {
            handle_tls_connection(&acceptor, server, "test", &options()).await
        });
        let mut client = connector
            .connect(ServerName::try_from("localhost").unwrap(), client)
            .await
            .unwrap();

        // Act
        complete_client_handshake(&mut client).await;
        let mut first_packet_byte = [0u8; 1];
        client.read_exact(&mut first_packet_byte).await.unwrap();
        client.shutdown().await.unwrap();

        // Assert
        let result = timeout(IDLE_TIMEOUT, session).await.unwrap().unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn a_replaced_certificate_reaches_new_rtmps_clients_and_keeps_open_ones_running() {
        // Arrange
        let served = self_signed_cert("rtmps-cert-served");
        let next = self_signed_cert("rtmps-cert-next");
        let acceptor =
            tls_acceptor(Path::new(&served.cert_path), Path::new(&served.key_path)).unwrap();
        let trusts_old = connector_trusting(&served.cert_path);
        let trusts_next = connector_trusting(&next.cert_path);
        let (mut client, mut server) = rtmps_connection(&acceptor, &trusts_old).await.unwrap();
        assert!(rtmps_connection(&acceptor, &trusts_next).await.is_err());

        // Act: the files are compared once a minute
        std::fs::copy(&next.cert_path, &served.cert_path).unwrap();
        std::fs::copy(&next.key_path, &served.key_path).unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::resume();
        timeout(TEST_TIMEOUT, async {
            while rtmps_connection(&acceptor, &trusts_next).await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        // Assert
        assert!(rtmps_connection(&acceptor, &trusts_old).await.is_err());
        client.write_all(b"still open").await.unwrap();
        client.flush().await.unwrap();
        let mut received = [0u8; 10];
        timeout(TEST_TIMEOUT, server.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received, b"still open");
    }

    #[tokio::test]
    async fn an_rtmps_client_that_closes_without_sending_anything_is_not_a_failure() {
        // Arrange
        let (acceptor, _) = tls_endpoints("rtmps-health-check");
        let (client, server) = connected_pair().await;
        drop(client);

        // Act
        let result = handle_tls_connection(&acceptor, server, "test", &options()).await;

        // Assert
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn a_plaintext_rtmp_client_is_refused_on_the_rtmps_listener() {
        // Arrange
        let (acceptor, _) = tls_endpoints("rtmps-plaintext");
        let (mut client, server) = connected_pair().await;
        let p0_and_p1 = Handshake::new(PeerType::Client)
            .generate_outbound_p0_and_p1()
            .unwrap();
        client.write_all(&p0_and_p1).await.unwrap();

        // Act
        let result = handle_tls_connection(&acceptor, server, "test", &options()).await;

        // Assert
        assert!(result.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_rtmps_client_that_never_starts_tls_is_dropped() {
        // Arrange
        let (acceptor, _) = tls_endpoints("rtmps-silent");
        let (mut client, server) = connected_pair().await;
        let started = Instant::now();

        // Act
        let result = timeout(
            IDLE_TIMEOUT * 2,
            handle_tls_connection(&acceptor, server, "test", &options()),
        )
        .await
        .expect("the silent client is still connected");

        // Assert
        assert!(result.is_err());
        assert!(started.elapsed() >= IDLE_TIMEOUT);
        read_until_closed(&mut client).await;
    }

    #[tokio::test]
    async fn an_rtmps_stream_key_publishes_to_its_namespace_with_a_token_of_its_app() {
        // Arrange
        let mut relay = TestRelay::spawn("rtmps-stream-key");
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let options = IngestOptions {
            stream_keys,
            ..test_options(Some(relay.target()))
        };
        let (acceptor, connector) = tls_endpoints("rtmps-stream-key");
        let (client, server) = connected_pair().await;
        let _session = tokio::spawn(async move {
            handle_tls_connection(&acceptor, server, "test", &options).await
        });
        let mut client = connector
            .connect(ServerName::try_from("localhost").unwrap(), client)
            .await
            .unwrap();

        // Act
        let mut session = publish(&mut client, "live", &format!("{KEY_ID}.{KEY_SECRET}"))
            .await
            .expect("the publish is accepted");
        let packet = audio_packet(&mut session, AAC_SEQUENCE_HEADER);
        client.write_all(&packet).await.unwrap();
        let tokens = timeout(TEST_TIMEOUT, &mut relay.authorization_tokens)
            .await
            .unwrap()
            .unwrap();
        let namespace = timeout(TEST_TIMEOUT, relay.namespaces.recv())
            .await
            .unwrap()
            .unwrap();

        // Assert
        let [token] = token_values(&tokens)[..] else {
            panic!("CLIENT_SETUP carries one token");
        };
        let token = std::str::from_utf8(token).unwrap();
        verify_signature(token, "app-secret").unwrap();
        let claims = decode_unverified_claims(token).unwrap();
        assert_eq!(claims.app_id, "app-1");
        assert_eq!(claims.publish.as_deref(), Some(KEY_NAMESPACE));
        assert_eq!(
            namespace,
            TrackNamespace::from_fields(["app-1", "cameras", "front"])
        );
    }

    #[tokio::test]
    async fn an_rtmps_stream_key_with_a_wrong_secret_is_refused_and_the_connection_closed() {
        // Arrange
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let options = IngestOptions {
            stream_keys,
            ..options()
        };
        let (acceptor, connector) = tls_endpoints("rtmps-wrong-secret");
        let (client, server) = connected_pair().await;
        let session = tokio::spawn(async move {
            handle_tls_connection(&acceptor, server, "test", &options).await
        });
        let mut client = connector
            .connect(ServerName::try_from("localhost").unwrap(), client)
            .await
            .unwrap();

        // Act
        let accepted = publish(&mut client, "live", &format!("{KEY_ID}.wrong-secret")).await;

        // Assert
        assert!(accepted.is_none());
        let result = timeout(TEST_TIMEOUT, session).await.unwrap().unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn a_namespace_the_relay_refuses_is_denied_and_the_connection_closed() {
        // Arrange
        let relay = RefusingRelay::spawn(
            "rtmp-namespace-refused",
            Refuse::PublishNamespace(RequestErrorCode::Unauthorized),
        );
        let options = test_options(Some(relay.target()));
        let (mut client, server) = connected_pair().await;
        let session =
            tokio::spawn(async move { handle_connection(server, "test", &options, false).await });

        // Act
        let accepted = publish(&mut client, "live", "test").await;

        // Assert
        assert!(accepted.is_none());
        let result = timeout(TEST_TIMEOUT, session).await.unwrap().unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn a_stream_key_is_refused_over_plaintext_rtmp() {
        // Arrange: a key that RTMPS accepts
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let options = IngestOptions {
            stream_keys,
            ..options()
        };
        let (mut client, server) = connected_pair().await;
        let session =
            tokio::spawn(async move { handle_connection(server, "test", &options, false).await });

        // Act
        let accepted = publish(&mut client, "live", &format!("{KEY_ID}.{KEY_SECRET}")).await;

        // Assert
        assert!(accepted.is_none());
        let result = timeout(TEST_TIMEOUT, session).await.unwrap().unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn a_malformed_stream_key_is_refused_without_logging_it() {
        // Arrange
        let (logs, _capture) = CapturedLogs::start();
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let options = IngestOptions {
            stream_keys,
            ..options()
        };
        let mistyped = [
            format!("{KEY_ID}-{KEY_SECRET}"),
            format!("{KEY_ID}{KEY_SECRET}"),
            format!("sk_{KEY_SECRET}.{KEY_SECRET}"),
        ];

        // Act
        let mut accepted = Vec::new();
        for stream_key in &mistyped {
            let (mut client, server) = connected_pair().await;
            let options = options.clone();
            let session =
                tokio::spawn(
                    async move { handle_connection(server, "test", &options, false).await },
                );
            accepted.push(publish(&mut client, "live", stream_key).await.is_some());
            timeout(TEST_TIMEOUT, session)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }

        // Assert
        assert_eq!(accepted, [false; 3]);
        let output = logs.text();
        assert!(output.contains("RTMP publish refused"), "{output}");
        assert!(!output.contains(KEY_SECRET), "{output}");
    }

    #[tokio::test]
    async fn publishes_sent_after_a_refused_one_in_the_same_read_are_ignored() {
        // Arrange: plaintext RTMP refuses the stream key; the anonymous publish behind it would reach the relay
        let mut relay = TestRelay::spawn("rtmp-pipelined-publish");
        let options = test_options(Some(relay.target()));
        let (mut client, server) = connected_pair().await;
        let session =
            tokio::spawn(async move { handle_connection(server, "test", &options, false).await });
        connect(&mut client, "anon/live").await;
        let refused_key = format!("{KEY_ID}.{KEY_SECRET}");

        // Act
        client
            .write_all(&publish_commands(&[&refused_key, "stream"]))
            .await
            .unwrap();
        read_until_closed(&mut client).await;

        // Assert
        let result = timeout(TEST_TIMEOUT, session).await.unwrap().unwrap();
        assert!(result.is_ok(), "{result:?}");
        let relay_session =
            timeout(Duration::from_millis(500), &mut relay.authorization_tokens).await;
        assert!(
            relay_session.is_err(),
            "the anonymous publish reached the relay"
        );
    }

    #[tokio::test]
    async fn the_connection_closes_once_the_relay_ends_the_session() {
        // Arrange
        let relay = TestRelay::spawn("rtmp-relay-ended");
        let options = test_options(Some(relay.target()));
        let (mut client, server) = connected_pair().await;
        let connection =
            tokio::spawn(async move { handle_connection(server, "test", &options, false).await });
        let mut session = publish(&mut client, "anon/live", "stream")
            .await
            .expect("the publish is accepted");
        let relay_session = timeout(TEST_TIMEOUT, relay.session).await.unwrap().unwrap();
        let (mut reader, mut writer) = tokio::io::split(client);
        let header = audio_packet(&mut session, AAC_SEQUENCE_HEADER);
        let frame = audio_packet(&mut session, AAC_FRAME);
        let _media = tokio::spawn(async move {
            let _ = writer.write_all(&header).await;
            while writer.write_all(&frame).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        // Act
        relay_session.close_with_error(TerminationErrorCode::Unauthorized, "token expired");

        // Assert
        let result = timeout(TEST_TIMEOUT, connection).await.unwrap().unwrap();
        assert!(result.is_ok(), "{result:?}");
        timeout(TEST_TIMEOUT, read_until_closed(&mut reader))
            .await
            .unwrap();
    }

    /// The chunks of one command message, at the initial chunk size of 128 bytes.
    fn command_chunks(data: Vec<u8>) -> Vec<u8> {
        let payload = MessagePayload {
            timestamp: RtmpTimestamp::new(0),
            type_id: 20,
            message_stream_id: 0,
            data: data.into(),
        };
        ChunkSerializer::new()
            .serialize(&payload, false, false)
            .unwrap()
            .bytes
    }

    /// Runs `handle_connection` while the client sends `bytes` after the handshake.
    async fn result_of_sending(bytes: Vec<u8>) -> Result<()> {
        let (mut client, server) = connected_pair().await;
        let _client = tokio::spawn(async move {
            complete_client_handshake(&mut client).await;
            let (mut reader, mut writer) = tokio::io::split(client);
            tokio::join!(
                async {
                    // The server closes the connection before taking everything.
                    let _ = writer.write_all(&bytes).await;
                },
                read_until_closed(&mut reader),
            );
        });
        timeout(
            TEST_TIMEOUT,
            handle_connection(server, "test", &options(), false),
        )
        .await
        .expect("the connection is still open")
    }

    #[tokio::test]
    async fn a_deeply_nested_command_from_an_unauthenticated_client_ends_the_connection() {
        // Arrange: the deepest strict array an RTMP message can hold, 5 bytes a level
        let nested = [0x0a, 0, 0, 0, 1].repeat(0xFF_FFFF / 5);

        // Act
        let result = result_of_sending(command_chunks(nested)).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("RTMP message"), "{error}");
    }

    #[tokio::test]
    async fn a_deeply_nested_command_within_the_length_limit_ends_the_connection() {
        // Arrange: 64 KiB of nested strict arrays, 13,107 levels
        let nested = [0x0a, 0, 0, 0, 1].repeat(64 * 1024 / 5);

        // Act
        let result = result_of_sending(command_chunks(nested)).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("AMF0 container markers"), "{error}");
    }

    #[tokio::test]
    async fn a_client_that_keeps_creating_streams_is_closed() {
        // Arrange: no `connect` first, which `createStream` does not need
        let command = RtmpMessage::Amf0Command {
            command_name: "createStream".to_string(),
            transaction_id: 2.0,
            command_object: Amf0Value::Null,
            additional_arguments: Vec::new(),
        };
        let data = command
            .into_message_payload(RtmpTimestamp::new(0), 0)
            .unwrap()
            .data;

        // Act: the client keeps the connection open after them
        let result = result_of_sending(command_chunks(data.to_vec()).repeat(1025)).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("createStream"), "{error}");
    }

    #[tokio::test]
    async fn an_encoder_can_restart_its_stream_on_one_connection() {
        // Arrange
        let (mut client, server) = connected_pair().await;
        let _connection =
            tokio::spawn(async move { handle_connection(server, "test", &options(), false).await });
        let mut session = connect(&mut client, "anon/live").await;

        // Act / Assert: every restart creates a stream
        for _ in 0..100 {
            let request = session
                .request_publishing("stream".to_string(), PublishRequestType::Live)
                .unwrap();
            let accepted = send_until(&mut client, &mut session, request, |event| {
                matches!(event, ClientSessionEvent::PublishRequestAccepted)
            });
            assert!(timeout(TEST_TIMEOUT, accepted).await.unwrap());
            for result in session.stop_publishing().unwrap() {
                if let ClientSessionResult::OutboundResponse(packet) = result {
                    client.write_all(&packet.bytes).await.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn a_message_started_inside_an_incomplete_one_ends_the_connection() {
        // Arrange: 128 of 1,000 bytes, then a whole 100-byte message on the same
        // chunk stream, which the deserializer appends to the first one forever
        let header = |length: u32| {
            let mut header = vec![0x03, 0, 0, 0];
            header.extend_from_slice(&length.to_be_bytes()[1..]);
            header.extend_from_slice(&[20, 0, 0, 0, 0]);
            header
        };
        let bytes = [header(1000), vec![0x05; 128], header(100), vec![0x05; 100]].concat();

        // Act: the client keeps the connection open and sends nothing more
        let result = result_of_sending(bytes).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("incomplete"), "{error}");
    }

    #[tokio::test]
    async fn a_connection_over_the_limit_is_closed_until_one_ends() {
        // Arrange
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(Semaphore::new(1));
        tokio::spawn(serve(listener, None, options(), connections.clone()));
        let mut first = TcpStream::connect(address).await.unwrap();
        complete_client_handshake(&mut first).await;

        // Act
        let mut second = TcpStream::connect(address).await.unwrap();
        timeout(TEST_TIMEOUT, read_until_closed(&mut second))
            .await
            .expect("the second connection is closed");
        first.shutdown().await.unwrap();
        read_until_closed(&mut first).await;
        let ended = timeout(TEST_TIMEOUT, connections.acquire()).await;
        drop(ended.expect("the first connection ends").unwrap());
        let mut third = TcpStream::connect(address).await.unwrap();

        // Assert
        timeout(TEST_TIMEOUT, complete_client_handshake(&mut third))
            .await
            .expect("the third connection is served");
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_trickles_bytes_without_publishing_is_closed() {
        // Arrange
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let _client = tokio::spawn(async move {
            complete_client_handshake(&mut client).await;
            // The first bytes of a chunk header, one at a time
            let mut byte = 0x03;
            while client.write_all(&[byte]).await.is_ok() {
                byte = 0;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let started = Instant::now();

        // Act
        let result = timeout(
            IDLE_TIMEOUT * 3,
            handle_connection(server, "test", &options(), false),
        )
        .await
        .expect("the trickling client is still connected");

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("published nothing"), "{error}");
        assert_eq!(started.elapsed().as_secs(), IDLE_TIMEOUT.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn a_publisher_stays_until_ten_seconds_after_it_unpublishes() {
        // Arrange
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let connection =
            tokio::spawn(async move { handle_connection(server, "test", &options(), false).await });
        let mut session = publish(&mut client, "anon/live", "stream")
            .await
            .expect("the publish is accepted");

        // Act
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let packet = audio_packet(&mut session, AAC_SEQUENCE_HEADER);
            client.write_all(&packet).await.unwrap();
        }
        let stayed = !connection.is_finished();
        for result in session.stop_publishing().unwrap() {
            if let ClientSessionResult::OutboundResponse(packet) = result {
                client.write_all(&packet.bytes).await.unwrap();
            }
        }
        let unpublished = Instant::now();
        let result = timeout(IDLE_TIMEOUT * 3, connection)
            .await
            .expect("the unpublished client is still connected")
            .unwrap();

        // Assert
        assert!(stayed, "the publisher was cut off");
        assert!(result.is_err());
        assert_eq!(unpublished.elapsed().as_secs(), IDLE_TIMEOUT.as_secs());
    }

    #[tokio::test]
    async fn a_fifth_stream_on_one_connection_is_denied_and_the_others_go_on() {
        // Arrange: one publish on the connection
        let mut relay = RefusingRelay::spawn("rtmp-stream-limit", Refuse::Nothing);
        let options = test_options(Some(relay.target()));
        let (mut client, server) = connected_pair().await;
        let connection =
            tokio::spawn(async move { handle_connection(server, "test", &options, false).await });
        publish(&mut client, "anon/live", "one")
            .await
            .expect("the publish is accepted");

        // Act: four more stream keys on the same message stream
        client
            .write_all(&publish_commands(&["two", "three", "four", "five"]))
            .await
            .unwrap();
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        let denied = b"NetStream.Publish.Denied";
        timeout(TEST_TIMEOUT, async {
            while !received
                .windows(denied.len())
                .any(|window| window == denied)
            {
                let read = client.read(&mut buf).await.unwrap();
                assert!(read > 0, "the server closed the connection");
                received.extend_from_slice(&buf[..read]);
            }
        })
        .await
        .expect("the fifth publish is denied");

        // Assert
        for _ in 0..4 {
            relay.client_setups.try_recv().expect("four relay sessions");
        }
        assert!(relay.client_setups.try_recv().is_err(), "a fifth session");
        assert!(!connection.is_finished());
    }
}
