use moqt::{
    DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, Endpoint, QUIC, Session,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
};

use crate::modules::test_support::{relay_harness::fixtures::disk_cache::TempDir, within};

/// A draft-18 server standing in for a relay that the relay under test dials.
pub(crate) struct DialedRelay {
    server: Endpoint<QUIC>,
    _cert_dir: TempDir,
}

impl DialedRelay {
    pub(crate) fn listen() -> Self {
        let cert_dir = TempDir::new("dialed-relay");
        let CertificateFiles {
            cert_path,
            key_path,
        } = write_self_signed_cert(cert_dir.path(), &["localhost", "127.0.0.1"]).unwrap();
        let server = Endpoint::<QUIC>::create_server(&ServerConfig {
            port: 0,
            cert_path,
            key_path,
            keep_alive_interval_sec: 5,
            versions: vec![moqt::Version::Draft18],
            max_concurrent_bidi_streams: DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            max_filter_ranges: 0,
        })
        .unwrap();
        Self {
            server,
            _cert_dir: cert_dir,
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.server.local_port().unwrap()
    }

    pub(crate) async fn accept(&self) -> Session {
        within(async {
            let handshake = self.server.accept().await.unwrap().await.unwrap();
            handshake.accept(&tracing::Span::current()).await.unwrap()
        })
        .await
    }
}
