pub(crate) mod accept_error;
pub(crate) mod application_protocol;
#[cfg(target_arch = "wasm32")]
pub(crate) mod browser;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod client_crypto;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod client_endpoint;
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
pub(crate) mod transport_addresses;
pub(crate) mod transport_connection;
pub(crate) mod transport_connection_creator;
pub(crate) mod transport_receive_stream;
pub(crate) mod transport_send_stream;
pub(crate) mod transport_stats;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod websocket;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod webtransport;

use crate::modules::moqt::data_plane::object_ledger;

/// draft-18 keeps a bidirectional stream open for every request in flight, so
/// the peer may open this many before one ends. quinn allocates state for each
/// allowed remote stream on every connection, so client-facing endpoints keep
/// this small.
pub const DEFAULT_MAX_CONCURRENT_BIDI_STREAMS: u32 = 1000;

/// The most unread data one connection may hold: the connection-level receive
/// window of a server's QUIC connections and of every QMux connection.
pub(crate) const CONNECTION_RECEIVE_WINDOW: u32 = 16 * 1024 * 1024;

/// An endpoint that allows more than the default bidirectional streams takes
/// or makes inter-relay connections, which carry many tracks.
fn is_inter_relay(max_concurrent_bidi_streams: u32) -> bool {
    max_concurrent_bidi_streams > DEFAULT_MAX_CONCURRENT_BIDI_STREAMS
}

/// The objects the duplicate checkers of one connection's tracks record
/// between them.
pub(crate) fn max_ledger_objects(max_concurrent_bidi_streams: u32) -> usize {
    if is_inter_relay(max_concurrent_bidi_streams) {
        8 * object_ledger::MAX_ENTRIES
    } else {
        object_ledger::MAX_ENTRIES
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn server_receive_window(max_concurrent_bidi_streams: u32) -> u32 {
    if is_inter_relay(max_concurrent_bidi_streams) {
        8 * CONNECTION_RECEIVE_WINDOW
    } else {
        CONNECTION_RECEIVE_WINDOW
    }
}

/// Each open subgroup or fetch response holds one.
pub(crate) const MAX_CONCURRENT_UNI_STREAMS: u32 = 1000;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    const MIB: u32 = 1024 * 1024;

    #[test]
    fn only_an_endpoint_that_allows_more_requests_than_the_default_gets_the_inter_relay_limits() {
        // Arrange
        let client_facing = DEFAULT_MAX_CONCURRENT_BIDI_STREAMS;
        let inter_relay = client_facing + 1;

        // Act / Assert
        assert_eq!(max_ledger_objects(client_facing), 1_000_000);
        assert_eq!(max_ledger_objects(inter_relay), 8_000_000);
        assert_eq!(server_receive_window(client_facing), 16 * MIB);
        assert_eq!(server_receive_window(inter_relay), 128 * MIB);
    }
}
