use std::{collections::VecDeque, time::Duration};

use anyhow::{Context, Result};
use rml_rtmp::sessions::{ServerSession, ServerSessionConfig, ServerSessionResult};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::{
    handshake::perform_handshake,
    session::{RtmpState, handle_event},
};
use crate::listen::ingest_publisher::IngestOptions;

const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run_rtmp_listener(addr: String, options: IngestOptions) -> Result<()> {
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind RTMP listener on {addr}"))?;
    tracing::info!(listen_address = %addr, "RTMP listener started");

    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "RTMP accept failed");
                continue;
            }
        };
        let label = peer.to_string();
        let options = options.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_connection(socket, &label, &options).await {
                tracing::warn!(remote_address = %label, error = ?err, "RTMP connection failed");
            }
        });
    }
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
    use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
    use tokio::time::Instant;

    use super::*;
    use crate::listen::rtmp::test_options;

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

    async fn complete_client_handshake(client: &mut TcpStream) {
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

    async fn read_until_closed(client: &mut TcpStream) {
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
}
