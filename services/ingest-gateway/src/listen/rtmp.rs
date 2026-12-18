mod connection;
mod handshake;
mod session;
mod tls;

pub use connection::run_rtmp_listener;
pub use tls::tls_acceptor;

#[cfg(test)]
fn test_options(
    relay: Option<crate::relay_target::RelayTarget>,
) -> super::ingest_publisher::IngestOptions {
    super::ingest_publisher::IngestOptions {
        relay,
        transcode: false,
        stats: None,
    }
}
