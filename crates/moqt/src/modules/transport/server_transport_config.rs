use std::{sync::Arc, time::Duration};

use anyhow::Context;
use quinn::{
    TransportConfig, VarInt,
    rustls::{self, server::ResolvesServerCert},
};

use crate::modules::transport::{
    MAX_CONCURRENT_UNI_STREAMS, crypto_provider::default_crypto_provider, server_receive_window,
};

pub(crate) fn server_transport_config(
    keep_alive_sec: u64,
    max_concurrent_bidi_streams: u32,
) -> TransportConfig {
    let mut transport_config = TransportConfig::default();
    transport_config.keep_alive_interval(Some(Duration::from_secs(keep_alive_sec)));
    // quinn allocates state for every remote stream ID up to this limit on each connection.
    transport_config.max_concurrent_uni_streams(MAX_CONCURRENT_UNI_STREAMS.into());
    transport_config.max_concurrent_bidi_streams(max_concurrent_bidi_streams.into());
    transport_config.packet_threshold(5);
    transport_config.stream_receive_window(VarInt::from_u32(1024 * 1024));
    transport_config.receive_window(VarInt::from_u32(server_receive_window(
        max_concurrent_bidi_streams,
    )));
    transport_config
}

pub(crate) fn quic_server_config(
    certificate: Arc<dyn ResolvesServerCert>,
    keep_alive_sec: u64,
    alpn_protocols: Vec<Vec<u8>>,
    max_concurrent_bidi_streams: u32,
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
    server_config.transport_config(Arc::new(server_transport_config(
        keep_alive_sec,
        max_concurrent_bidi_streams,
    )));
    Ok(server_config)
}

#[cfg(test)]
mod tests {
    use std::{
        net::Ipv4Addr,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use super::quic_server_config;
    use crate::modules::{
        moqt::domains::endpoint::CertificateVerification,
        test_support::self_signed_server_config,
        transport::{
            DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            client_crypto::{client_crypto, quic_client_config},
            reloading_certificate::ReloadingCertificate,
        },
    };

    #[tokio::test]
    async fn unread_streams_stop_at_the_connection_receive_window() {
        // Arrange: a client that opens 32 uni streams of 1 MiB to a server that reads none
        let config = self_signed_server_config("server-receive-window");
        let certificate =
            ReloadingCertificate::load(Path::new(&config.cert_path), Path::new(&config.key_path))
                .unwrap();
        let alpn = vec![b"test".to_vec()];
        let server = quinn::Endpoint::server(
            quic_server_config(
                certificate,
                config.keep_alive_interval_sec,
                alpn.clone(),
                DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            )
            .unwrap(),
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .unwrap();
        let client = quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let client_config = quic_client_config(
            client_crypto(&CertificateVerification::Disabled).unwrap(),
            alpn,
            DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        )
        .unwrap();
        let connecting = client
            .connect_with(client_config, server.local_addr().unwrap(), "localhost")
            .unwrap();
        let (connection, accepted) =
            tokio::join!(connecting, async { server.accept().await.unwrap().await });
        let (connection, _accepted) = (connection.unwrap(), accepted.unwrap());
        let written = Arc::new(AtomicUsize::new(0));

        // Act: write until the client reports the connection window full, or all is taken
        let writers: Vec<_> = (0..32)
            .map(|_| {
                let connection = connection.clone();
                let written = written.clone();
                tokio::spawn(async move {
                    let mut stream = connection.open_uni().await.unwrap();
                    let chunk = vec![0; 1 << 20];
                    let mut sent = 0;
                    while sent < chunk.len() {
                        let count = stream.write(&chunk[sent..]).await.unwrap();
                        sent += count;
                        written.fetch_add(count, Ordering::Relaxed);
                    }
                    stream
                })
            })
            .collect();
        tokio::time::timeout(Duration::from_secs(30), async {
            while connection.stats().frame_tx.data_blocked == 0
                && !writers.iter().all(|writer| writer.is_finished())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // Assert
        assert_eq!(written.load(Ordering::Relaxed), 16 << 20);
    }
}
