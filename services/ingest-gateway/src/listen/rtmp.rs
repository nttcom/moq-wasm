mod connection;
mod handshake;
mod session;

pub use connection::run_rtmp_listener;

/// Options publishing to `relay`, or only demuxing without one.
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
