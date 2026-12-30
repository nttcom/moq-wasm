pub(crate) mod accept_error;
pub(crate) mod application_protocol;
#[cfg(target_arch = "wasm32")]
pub(crate) mod browser;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod client_crypto;
pub(crate) mod connect_target;
pub(crate) mod connect_timing;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod crypto_provider;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod dual_stack_bind;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod native;
pub(crate) mod qmux;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod quic;
pub(crate) mod read_error;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod reloading_certificate;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod server_transport_config;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod stream_allowance;
pub(crate) mod transport_addresses;
pub(crate) mod transport_connection;
pub(crate) mod transport_connection_creator;
pub(crate) mod transport_receive_stream;
pub(crate) mod transport_send_stream;
pub(crate) mod transport_stats;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod udp_endpoint;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod unwritten_chunks;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod websocket;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod webtransport;

use crate::modules::moqt::data_plane::object_ledger;

/// draft-18 keeps a bidirectional stream open for every request in flight, so
/// the peer may open this many before one ends. quinn allocates state for each
/// allowed remote stream, so a server announces this limit only to a peer that
/// uses its streams, and client-facing endpoints still keep it small.
pub const DEFAULT_MAX_CONCURRENT_BIDI_STREAMS: u32 = 1000;

/// The default `ServerConfig::connection_receive_window` in bytes, and the
/// window of every QMux connection.
pub const DEFAULT_CONNECTION_RECEIVE_WINDOW: u32 = 16 * 1024 * 1024;

/// The objects the duplicate checkers of one connection's tracks record
/// between them.
pub(crate) fn max_ledger_objects(max_concurrent_bidi_streams: u32) -> usize {
    // An endpoint that allows more than the default bidirectional streams
    // takes or makes inter-relay connections, which carry many tracks.
    if max_concurrent_bidi_streams > DEFAULT_MAX_CONCURRENT_BIDI_STREAMS {
        8 * object_ledger::MAX_ENTRIES
    } else {
        object_ledger::MAX_ENTRIES
    }
}

/// Each open subgroup or fetch response holds one.
pub(crate) const MAX_CONCURRENT_UNI_STREAMS: u32 = 1000;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn only_more_streams_than_the_default_raise_the_duplicate_check_limit() {
        // Arrange
        let client_facing = DEFAULT_MAX_CONCURRENT_BIDI_STREAMS;
        let inter_relay = client_facing + 1;

        // Act / Assert
        assert_eq!(max_ledger_objects(client_facing), 1_000_000);
        assert_eq!(max_ledger_objects(inter_relay), 8_000_000);
    }
}
