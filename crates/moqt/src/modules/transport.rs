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

/// draft-18 keeps a bidirectional stream open for every request in flight, so
/// the peer may open this many before one ends. quinn allocates state for each
/// allowed remote stream on every connection, so client-facing endpoints keep
/// this small.
pub const DEFAULT_MAX_CONCURRENT_BIDI_STREAMS: u32 = 1000;

/// Each open subgroup or fetch response holds one.
pub(crate) const MAX_CONCURRENT_UNI_STREAMS: u32 = 1000;
