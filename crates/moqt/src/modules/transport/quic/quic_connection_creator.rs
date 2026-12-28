use crate::modules::moqt::domains::endpoint::CertificateVerification;
use crate::modules::transport::transport_connection::BoxedConnection;
use anyhow::Context;
use async_trait::async_trait;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::modules::transport::{
    accept_error::AcceptError,
    application_protocol::ApplicationProtocols,
    client_crypto::{client_crypto, quic_client_config},
    client_endpoint::ClientEndpoint,
    connect_target::{ClientTransport, ConnectTarget},
    connect_timing::{ConnectPhase, ConnectTiming},
    dual_stack_bind::bind_dual_stack,
    quic::quic_connection::QUICConnection,
    reloading_certificate::ReloadingCertificate,
    server_transport_config::quic_server_config,
    transport_connection_creator::{TransportAccepting, TransportConnectionCreator},
};

enum QuicEndpoint {
    Server(quinn::Endpoint),
    Client(Box<ClientEndpoint>),
}

impl QuicEndpoint {
    async fn wait_idle(&self) {
        match self {
            Self::Server(endpoint) => endpoint.wait_idle().await,
            Self::Client(endpoint) => endpoint.wait_idle().await,
        }
    }

    fn local_port(&self) -> anyhow::Result<u16> {
        match self {
            Self::Server(endpoint) => Ok(endpoint.local_addr()?.port()),
            Self::Client(endpoint) => endpoint.local_port(),
        }
    }
}

pub struct QUICConnectionCreator {
    endpoint: QuicEndpoint,
    client_config: Option<quinn::ClientConfig>,
    refusing: AtomicBool,
}

#[async_trait]
impl TransportConnectionCreator for QUICConnectionCreator {
    fn client(
        verification: &CertificateVerification,
        protocols: ApplicationProtocols,
        max_concurrent_bidi_streams: u32,
    ) -> anyhow::Result<Self> {
        let crypto = client_crypto(verification)?;
        let endpoint = ClientEndpoint::new()?;
        let client_config = quic_client_config(
            crypto,
            protocols.quic_alpn_list(),
            max_concurrent_bidi_streams,
        )?;
        tracing::debug!(local_addr = ?endpoint.local_addr()?, "QUIC client endpoint ready");
        Ok(QUICConnectionCreator {
            endpoint: QuicEndpoint::Client(Box::new(endpoint)),
            client_config: Some(client_config),
            refusing: AtomicBool::new(false),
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
        let server_config = quic_server_config(
            ReloadingCertificate::load(Path::new(cert_path), Path::new(key_path))?,
            keep_alive_sec,
            protocols.quic_alpn_list(),
            max_concurrent_bidi_streams,
        )?;
        let endpoint = bind_dual_stack(port_num, |address| {
            let endpoint = quinn::Endpoint::server(server_config.clone(), address)?;
            tracing::info!(listen_address = %address, "QUIC server ready");
            Ok(endpoint)
        })?;
        Ok(QUICConnectionCreator {
            endpoint: QuicEndpoint::Server(endpoint),
            client_config: None,
            refusing: AtomicBool::new(false),
        })
    }

    async fn create_new_transport(
        &self,
        target: &ConnectTarget,
        timing: &mut ConnectTiming,
    ) -> anyhow::Result<BoxedConnection> {
        if target.transport != ClientTransport::Quic {
            anyhow::bail!("QUIC endpoint requires a moqt:// url, got {}", target.url);
        }
        let QuicEndpoint::Client(endpoint) = &self.endpoint else {
            anyhow::bail!("Cannot create_new_transport on a server endpoint");
        };
        let config = self
            .client_config
            .clone()
            .context("Cannot create_new_transport on a server endpoint")?;
        let connection = target.connect_quic(endpoint, config, timing).await?;

        Ok(Box::new(QUICConnection::new(connection)))
    }

    async fn accept_new_transport(&self) -> Result<TransportAccepting, AcceptError> {
        let QuicEndpoint::Server(endpoint) = &self.endpoint else {
            return Err(AcceptError::EndpointClosing);
        };
        loop {
            let incoming = endpoint
                .accept()
                .await
                .ok_or(AcceptError::EndpointClosing)?;
            if self.refusing.load(Ordering::SeqCst) {
                incoming.refuse();
                continue;
            }
            let mut timing = ConnectTiming::accept();
            timing.set_attempt_id(incoming.orig_dst_cid().to_string());
            timing.set_remote_address(incoming.remote_address());
            timing.set_transport("QUIC");
            return Ok(Box::pin(async move {
                timing.enter(ConnectPhase::QuicHandshake);
                let accepted = incoming.await.map_err(anyhow::Error::from);
                timing.finish(&accepted);
                Ok(Box::new(QUICConnection::new(accepted?)) as BoxedConnection)
            }));
        }
    }

    fn refuse_new_connections(&self) {
        self.refusing.store(true, Ordering::SeqCst);
    }

    async fn wait_idle(&self) {
        self.endpoint.wait_idle().await;
    }

    fn local_port(&self) -> anyhow::Result<u16> {
        self.endpoint.local_port()
    }
}

#[cfg(test)]
mod tests {
    use super::{QUICConnectionCreator, QuicEndpoint};
    use crate::CertificateVerification;
    use crate::modules::{
        moqt::version::{DEFAULT_VERSIONS, application_protocols},
        test_support::{
            HANDSHAKE_TIMEOUT, assert_both_sides_open_streams, server_transport_creator,
        },
        transport::{
            accept_error::AcceptError, connect_target::ConnectTarget,
            connect_timing::ConnectTiming,
            transport_connection_creator::TransportConnectionCreator,
        },
    };

    #[tokio::test]
    async fn accept_on_a_closed_endpoint_reports_endpoint_closing() {
        // Arrange
        let server: QUICConnectionCreator = server_transport_creator("quic-closed");
        let QuicEndpoint::Server(endpoint) = &server.endpoint else {
            panic!("a server transport creator holds a server endpoint");
        };
        endpoint.close(0u32.into(), b"");

        // Act
        let result = tokio::time::timeout(HANDSHAKE_TIMEOUT, server.accept_new_transport()).await;

        // Assert
        assert!(matches!(result, Ok(Err(AcceptError::EndpointClosing))));
    }

    #[tokio::test]
    async fn either_side_keeps_more_than_a_hundred_streams_of_each_kind_open() {
        // Arrange
        let server: QUICConnectionCreator = server_transport_creator("quic-bidi-streams");
        let client = QUICConnectionCreator::client(
            &CertificateVerification::Disabled,
            application_protocols(DEFAULT_VERSIONS).unwrap(),
            crate::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        )
        .unwrap();
        let target = ConnectTarget::parse(&format!(
            "moqt://127.0.0.1:{}",
            server.local_port().unwrap()
        ))
        .unwrap();
        let mut timing = ConnectTiming::connect();
        let (client_connection, server_connection) =
            tokio::join!(client.create_new_transport(&target, &mut timing), async {
                server.accept_new_transport().await.unwrap().await
            });
        let (client_connection, server_connection) =
            (client_connection.unwrap(), server_connection.unwrap());

        // Act / Assert
        assert_both_sides_open_streams(&client_connection, &server_connection).await;
    }
}
