use std::{sync::Arc, time::Duration};

use anyhow::Context;
use quinn::rustls::{self, pki_types::ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        http::{HeaderValue, header::SEC_WEBSOCKET_PROTOCOL},
    },
};

use super::{CONNECT_ATTEMPT_HEADER, tungstenite_transport::split, web_socket_config};
use crate::modules::transport::{
    application_protocol::ApplicationProtocols,
    connect_target::ConnectTarget,
    connect_timing::{ConnectPhase, ConnectTiming},
    qmux::{qmux_connection::QmuxConnection, stream_id::Role, subprotocol},
    transport_addresses::TransportAddresses,
};

/// TCP, TLS, the HTTP upgrade and the QMux transport parameters together:
/// the time quinn's default idle timeout gives a QUIC dial, so the `wss://`
/// fallback of a `moqt://` or `https://` URL is not given up before the dial
/// it backs up.
const DIAL_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn connect(
    target: &ConnectTarget,
    crypto: Arc<rustls::ClientConfig>,
    protocols: &ApplicationProtocols,
    timing: &mut ConnectTiming,
) -> anyhow::Result<QmuxConnection> {
    tokio::time::timeout(DIAL_TIMEOUT, handshake(target, crypto, protocols, timing))
        .await
        .context("WebSocket handshake timed out")?
}

async fn handshake(
    target: &ConnectTarget,
    crypto: Arc<rustls::ClientConfig>,
    protocols: &ApplicationProtocols,
    timing: &mut ConnectTiming,
) -> anyhow::Result<QmuxConnection> {
    let remote_address = target.resolve_timed(timing).await?;
    timing.enter(ConnectPhase::TcpConnect);
    let tcp = TcpStream::connect(remote_address)
        .await
        .with_context(|| format!("TCP connect to {remote_address} failed"))?;
    tcp.set_nodelay(true)?;
    let addresses = TransportAddresses {
        remote: Some(tcp.peer_addr()?),
        local_ip: Some(tcp.local_addr()?.ip()),
    };
    let server_name = ServerName::try_from(target.server_name())?;
    timing.enter(ConnectPhase::TlsHandshake);
    let tls = TlsConnector::from(crypto)
        .connect(server_name, tcp)
        .await
        .context("TLS handshake failed")?;

    let offered = protocols.web_socket_subprotocols();
    let mut request = target.url.as_str().into_client_request()?;
    request.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_str(&offered.join(", "))?,
    );
    request.headers_mut().insert(
        CONNECT_ATTEMPT_HEADER,
        HeaderValue::from_str(&timing.assign_attempt_id().to_string())?,
    );
    timing.enter(ConnectPhase::WebSocketUpgrade);
    let (stream, response) = client_async_with_config(request, tls, Some(web_socket_config()))
        .await
        .context("WebSocket handshake failed")?;
    // draft-lcurley-qmux-websocket-00 §5: no selection, or one this side did
    // not offer, fails the handshake.
    let selected = response
        .headers()
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .filter(|selected| offered.iter().any(|offer| offer == selected))
        .map(str::to_string)
        .context("the server selected no offered WebSocket subprotocol")?;
    let alpn = subprotocol::alpn_of(&selected)
        .flatten()
        .map(str::to_string);
    tracing::debug!(%selected, "WebSocket upgraded");

    let (sink, source) = split(stream);
    timing.enter(ConnectPhase::QmuxSetup);
    QmuxConnection::establish(sink, source, Role::Client, alpn, addresses).await
}
