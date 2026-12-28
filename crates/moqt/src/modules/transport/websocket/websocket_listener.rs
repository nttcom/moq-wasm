use std::{
    net::{Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use quinn::rustls::{self, server::ResolvesServerCert};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        handshake::server::{ErrorResponse, Request, Response},
        http::{HeaderValue, StatusCode, header::SEC_WEBSOCKET_PROTOCOL},
    },
};

use super::{
    CONNECT_ATTEMPT_HEADER, HANDSHAKE_TIMEOUT, HTTP11_ALPN, tungstenite_transport::split,
    web_socket_config,
};
use crate::modules::{
    executor::{self, AbortOnDrop},
    transport::{
        accept_error::AcceptError,
        application_protocol::ApplicationProtocols,
        connect_timing::{ConnectPhase, ConnectTiming},
        crypto_provider::default_crypto_provider,
        qmux::{qmux_connection::QmuxConnection, stream_id::Role, subprotocol},
        transport_addresses::TransportAddresses,
    },
};

const ACCEPT_BACKLOG: usize = 64;

pub(crate) struct WebSocketListener {
    accepted: tokio::sync::Mutex<mpsc::Receiver<QmuxConnection>>,
    _accept_task: AbortOnDrop,
}

impl WebSocketListener {
    pub(crate) fn bind(
        port: u16,
        certificate: Arc<dyn ResolvesServerCert>,
        protocols: ApplicationProtocols,
        refusing: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        let mut server_crypto =
            rustls::ServerConfig::builder_with_provider(default_crypto_provider())
                .with_safe_default_protocol_versions()
                .context("failed to configure the TLS server protocol versions")?
                .with_no_client_auth()
                .with_cert_resolver(certificate);
        server_crypto.alpn_protocols = vec![HTTP11_ALPN.to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(server_crypto));

        let listener = std::net::TcpListener::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)))
            .with_context(|| format!("failed to bind TCP port {port} for WebSocket"))?;
        listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(listener)?;
        tracing::info!(listen_address = %listener.local_addr()?, "WebSocket server ready");

        let (accepted_sender, accepted_receiver) = mpsc::channel(ACCEPT_BACKLOG);
        let accept_task = executor::spawn(
            "WebSocket Acceptor",
            accept_loop(listener, acceptor, protocols, refusing, accepted_sender),
        )
        .abort_on_drop();
        Ok(Self {
            accepted: tokio::sync::Mutex::new(accepted_receiver),
            _accept_task: accept_task,
        })
    }

    pub(crate) async fn accept(&self) -> Result<QmuxConnection, AcceptError> {
        self.accepted
            .lock()
            .await
            .recv()
            .await
            .ok_or(AcceptError::EndpointClosing)
    }
}

async fn accept_loop(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    protocols: ApplicationProtocols,
    refusing: Arc<AtomicBool>,
    accepted_sender: mpsc::Sender<QmuxConnection>,
) {
    loop {
        let (tcp, remote) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "WebSocket TCP accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let refusing = refusing.clone();
        let accepted_sender = accepted_sender.clone();
        let protocols = protocols.clone();
        executor::spawn("WebSocket Handshake", async move {
            let mut timing = ConnectTiming::accept();
            timing.set_transport("WebSocket");
            timing.set_remote_address(remote);
            let handshake = handshake(tcp, acceptor, protocols, refusing, &mut timing);
            let result = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
                .await
                .context("WebSocket handshake timed out")
                .and_then(|result| result);
            timing.finish(&result);
            if let Ok(connection) = result {
                let _ = accepted_sender.send(connection).await;
            }
        });
    }
}

async fn handshake(
    tcp: TcpStream,
    acceptor: TlsAcceptor,
    protocols: ApplicationProtocols,
    refusing: Arc<AtomicBool>,
    timing: &mut ConnectTiming,
) -> anyhow::Result<QmuxConnection> {
    timing.enter(ConnectPhase::TlsHandshake);
    tcp.set_nodelay(true)?;
    let addresses = TransportAddresses {
        remote: Some(tcp.peer_addr()?),
        local_ip: Some(tcp.local_addr()?.ip()),
    };
    let tls = acceptor.accept(tcp).await.context("TLS handshake failed")?;

    timing.enter(ConnectPhase::WebSocketUpgrade);
    let mut selected = None;
    // The signature is tungstenite's `Callback`.
    #[allow(clippy::result_large_err)]
    let callback = |request: &Request, mut response: Response| -> Result<Response, ErrorResponse> {
        if let Some(id) = connect_attempt_id(request) {
            timing.set_attempt_id(id);
        }
        if refusing.load(Ordering::SeqCst) {
            return Err(error_response(StatusCode::SERVICE_UNAVAILABLE, "draining"));
        }
        let offered = request
            .headers()
            .get(SEC_WEBSOCKET_PROTOCOL)
            .and_then(|value| value.to_str().ok())
            .map(subprotocol::offered)
            .unwrap_or_default();
        let Some(chosen) = protocols.select_web_socket(&offered) else {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "no supported QMux subprotocol offered",
            ));
        };
        response.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&chosen).expect("a subprotocol is an HTTP token"),
        );
        selected = Some(chosen);
        Ok(response)
    };
    let stream = accept_hdr_async_with_config(tls, callback, Some(web_socket_config()))
        .await
        .context("WebSocket upgrade failed")?;
    let chosen = selected.expect("the upgrade callback selected a subprotocol");
    let alpn = subprotocol::alpn_of(&chosen).flatten().map(str::to_string);
    tracing::debug!(subprotocol = %chosen, remote = ?addresses.remote, "WebSocket upgraded");

    let (sink, source) = split(stream);
    timing.enter(ConnectPhase::QmuxSetup);
    QmuxConnection::establish(sink, source, Role::Server, alpn, addresses).await
}

/// Only log client-supplied IDs in the format of `random_id` (20 bytes in hex).
fn connect_attempt_id(request: &Request) -> Option<String> {
    let id = request
        .headers()
        .get(CONNECT_ATTEMPT_HEADER)?
        .to_str()
        .ok()?;
    (id.len() == 40 && id.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| id.to_string())
}

fn error_response(status: StatusCode, reason: &str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(reason.to_string()));
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use tokio_tungstenite::tungstenite::handshake::server::Request;

    use super::{CONNECT_ATTEMPT_HEADER, connect_attempt_id};

    fn request_with_id(id: &str) -> Request {
        Request::builder()
            .header(CONNECT_ATTEMPT_HEADER, id)
            .body(())
            .unwrap()
    }

    #[test]
    fn only_an_id_of_40_hex_digits_is_taken_from_the_request() {
        // Arrange
        let valid = "0123456789abcdef0123456789ABCDEF01234567";
        let not_hex = "z".repeat(40);
        let too_short = "ab";

        // Act
        let taken =
            [valid, not_hex.as_str(), too_short].map(|id| connect_attempt_id(&request_with_id(id)));

        // Assert
        assert_eq!(taken, [Some(valid.to_string()), None, None]);
    }
}
