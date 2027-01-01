use std::{sync::Arc, time::Duration};

use anyhow::Context;
use quinn::{
    TransportConfig, VarInt,
    rustls::{self, server::ResolvesServerCert},
};

use crate::modules::{
    moqt::domains::endpoint::ServerConfig,
    transport::{
        MAX_CONCURRENT_UNI_STREAMS, crypto_provider::default_crypto_provider,
        stream_allowance::handshake_streams,
    },
};

pub(crate) fn server_transport_config(config: &ServerConfig) -> TransportConfig {
    let mut transport_config = TransportConfig::default();
    transport_config.keep_alive_interval(Some(Duration::from_secs(config.keep_alive_interval_sec)));
    // `StreamAllowance` raises these to the configured limits.
    transport_config
        .max_concurrent_uni_streams(handshake_streams(MAX_CONCURRENT_UNI_STREAMS).into());
    transport_config
        .max_concurrent_bidi_streams(handshake_streams(config.max_concurrent_bidi_streams).into());
    transport_config.packet_threshold(5);
    transport_config.stream_receive_window(VarInt::from_u32(1024 * 1024));
    transport_config.receive_window(VarInt::from_u32(config.connection_receive_window));
    transport_config
}

pub(crate) fn quic_server_config(
    certificate: Arc<dyn ResolvesServerCert>,
    alpn_protocols: Vec<Vec<u8>>,
    config: &ServerConfig,
) -> anyhow::Result<quinn::ServerConfig> {
    let mut server_crypto = rustls::ServerConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .context("failed to configure the TLS server protocol versions")?
        .with_no_client_auth()
        .with_cert_resolver(certificate);
    server_crypto.alpn_protocols = alpn_protocols;
    server_crypto.key_log = Arc::new(rustls::KeyLogFile::new());

    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto)?,
    ));
    server_config.transport_config(Arc::new(server_transport_config(config)));
    Ok(server_config)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::BytesMut;

    use crate::modules::{
        moqt::{
            domains::endpoint::ServerConfig,
            version::{DEFAULT_VERSIONS, application_protocols},
        },
        test_support::{connect_transports_to, self_signed_server_config},
        transport::{
            DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            native::native_connection_creator::NativeConnectionCreator,
            quic::quic_connection_creator::QUICConnectionCreator,
            transport_connection_creator::TransportConnectionCreator,
        },
    };

    /// Connects to a server that reads nothing, writes on new uni streams until
    /// the client reports the connection window full, and returns the bytes taken.
    async fn bytes_taken_unread<S: TransportConnectionCreator>(
        config: &ServerConfig,
        scheme: &str,
        path: &str,
    ) -> usize {
        let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();
        let (client, _server) =
            connect_transports_to::<S>(config, scheme, path, protocols.clone(), protocols).await;
        let mut taken = 0;
        let write = async {
            let chunk = BytesMut::zeroed(16 * 1024);
            let mut streams = Vec::new();
            loop {
                let mut stream = client.open_uni().await.unwrap();
                for _ in 0..32 {
                    stream.send(&chunk).await.unwrap();
                    taken += chunk.len();
                }
                streams.push(stream);
            }
        };
        let blocked = async {
            while client.stats().sent_data_blocked == 0 {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                () = write => {}
                () = blocked => {}
            }
        })
        .await
        .expect("the connection window fills");
        taken
    }

    #[tokio::test]
    async fn the_configured_window_bounds_unread_data_whatever_the_stream_count() {
        for (max_concurrent_bidi_streams, connection_receive_window) in [
            (DEFAULT_MAX_CONCURRENT_BIDI_STREAMS + 1, 2 << 20),
            (DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, 20 << 20),
        ] {
            // Arrange
            let config = ServerConfig {
                max_concurrent_bidi_streams,
                connection_receive_window,
                ..self_signed_server_config("server-receive-window")
            };

            // Act
            let taken = [
                bytes_taken_unread::<QUICConnectionCreator>(&config, "moqt", "").await,
                bytes_taken_unread::<NativeConnectionCreator>(&config, "moqt", "").await,
                bytes_taken_unread::<NativeConnectionCreator>(&config, "https", "/moq").await,
            ];

            // Assert: WebTransport also spends a few bytes on stream headers and HTTP/3
            for bytes in taken {
                assert!(
                    bytes.abs_diff(connection_receive_window as usize) <= 64 * 1024,
                    "{max_concurrent_bidi_streams} streams, window \
                     {connection_receive_window}: QUIC, native QUIC and WebTransport took {taken:?}"
                );
            }
        }
    }
}
