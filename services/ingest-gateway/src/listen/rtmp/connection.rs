use std::{collections::VecDeque, time::Duration};

use anyhow::{Context, Result};
use rml_rtmp::sessions::{ServerSession, ServerSessionConfig, ServerSessionResult};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

use super::{
    handshake::perform_handshake,
    session::{RtmpState, handle_event},
};
use crate::listen::ingest_publisher::IngestOptions;

const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run_rtmp_listener(
    addr: String,
    tls: Option<TlsAcceptor>,
    options: IngestOptions,
) -> Result<()> {
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind RTMP listener on {addr}"))?;
    match tls {
        Some(_) => tracing::info!(listen_address = %addr, "RTMPS listener started"),
        None => tracing::info!(listen_address = %addr, "RTMP listener started"),
    }

    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "RTMP accept failed");
                continue;
            }
        };
        let label = peer.to_string();
        let tls = tls.clone();
        let options = options.clone();
        tokio::spawn(async move {
            let result = match tls {
                Some(acceptor) => handle_tls_connection(&acceptor, socket, &label, &options).await,
                None => handle_connection(socket, &label, &options).await,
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
    let Some(socket) = timeout(IDLE_TIMEOUT, handshake)
        .await
        .context("TLS handshake timed out")??
    else {
        return Ok(());
    };
    handle_connection(socket, label, options).await
}

async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: S,
    label: &str,
    options: &IngestOptions,
) -> Result<()> {
    tracing::debug!(remote_address = %label, "RTMP handshake started");
    let mut buf = [0u8; 4096];
    let Some(leftover) = timeout(IDLE_TIMEOUT, perform_handshake(&mut socket, label))
        .await
        .context("RTMP handshake timed out")??
    else {
        tracing::debug!(remote_address = %label, "RTMP client closed without sending anything");
        return Ok(());
    };

    let (mut session, initial_results) =
        ServerSession::new(ServerSessionConfig::new()).context("create RTMP session")?;
    let mut state = RtmpState::new(options, label.to_string());

    handle_results(&mut session, &mut socket, initial_results, &mut state).await?;
    if !leftover.is_empty() {
        let results = session.handle_input(&leftover)?;
        handle_results(&mut session, &mut socket, results, &mut state).await?;
    }

    tracing::info!(remote_address = %label, "RTMP session ready");
    loop {
        let read = timeout(IDLE_TIMEOUT, socket.read(&mut buf))
            .await
            .context("RTMP client sent nothing within the idle timeout")??;
        if read == 0 {
            tracing::info!(remote_address = %label, "RTMP client closed");
            break;
        }

        let results = session.handle_input(&buf[..read])?;
        handle_results(&mut session, &mut socket, results, &mut state).await?;
    }

    Ok(())
}

async fn handle_results<S: AsyncWrite + Unpin>(
    session: &mut ServerSession,
    socket: &mut S,
    results: Vec<ServerSessionResult>,
    state: &mut RtmpState,
) -> Result<()> {
    let mut queue: VecDeque<ServerSessionResult> = results.into();

    while let Some(result) = queue.pop_front() {
        match result {
            ServerSessionResult::OutboundResponse(packet) => socket
                .write_all(&packet.bytes)
                .await
                .context("send RTMP packet")?,
            ServerSessionResult::RaisedEvent(event) => {
                handle_event(session, &mut queue, event, state).await?;
            }
            ServerSessionResult::UnhandleableMessageReceived(payload) => {
                tracing::warn!(remote_address = %state.label, rtmp_message_type_id = payload.type_id, payload_bytes = payload.data.len(), "unhandled RTMP message");
            }
        }
    }
    socket.flush().await.context("send RTMP packet")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use moqt::server::CertificateFiles;
    use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
    use tokio::time::Instant;
    use tokio_rustls::{
        TlsConnector,
        rustls::{
            ClientConfig, RootCertStore,
            pki_types::{CertificateDer, ServerName, pem::PemObject},
        },
    };

    use super::*;
    use crate::{
        listen::rtmp::{test_options, tls_acceptor},
        test_support::self_signed_cert,
    };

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
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(&cert_path).unwrap())
            .unwrap();
        let config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (acceptor, TlsConnector::from(Arc::new(config)))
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
        let result = handle_connection(server, "test", &options()).await;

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
        let result = handle_connection(server, "test", &options()).await;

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
            handle_connection(server, "test", &options()),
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
            let result = handle_connection(server, "test", &options()).await;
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
}
