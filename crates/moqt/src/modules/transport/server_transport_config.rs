use std::{sync::Arc, time::Duration};

use anyhow::Context;
use quinn::{
    TransportConfig, VarInt,
    rustls::{self, server::ResolvesServerCert},
};

use crate::modules::transport::{
    MAX_CONCURRENT_UNI_STREAMS, crypto_provider::default_crypto_provider,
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
