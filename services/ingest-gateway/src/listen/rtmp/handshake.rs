use anyhow::{Result, anyhow};
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Returns the bytes received after the handshake, or `None` when the peer
/// closes without sending anything, as a TCP health check does.
pub async fn perform_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut S,
    label: &str,
) -> Result<Option<Vec<u8>>> {
    let mut handshake = Handshake::new(PeerType::Server);
    let mut buf = [0u8; 4096];
    let mut is_started = false;

    loop {
        let read = socket.read(&mut buf).await?;
        if read == 0 && !is_started {
            return Ok(None);
        }
        if read == 0 {
            return Err(anyhow!("connection closed during handshake"));
        }
        is_started = true;

        match handshake.process_bytes(&buf[..read])? {
            HandshakeProcessResult::InProgress { response_bytes } => {
                socket.write_all(&response_bytes).await?;
                socket.flush().await?;
            }
            HandshakeProcessResult::Completed {
                response_bytes,
                remaining_bytes,
            } => {
                socket.write_all(&response_bytes).await?;
                socket.flush().await?;
                tracing::debug!(peer = %label, "RTMP handshake completed");
                return Ok(Some(remaining_bytes));
            }
        }
    }
}
