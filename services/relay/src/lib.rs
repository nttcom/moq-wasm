mod config;
mod logging;
pub use config::{AuthConfig, CacheConfig, DiskCacheConfig, RelayConfig};
pub use logging::init_logging;
mod modules;
mod relay_server;

pub use modules::observability::process_gauges::ProcessGauges;
pub use relay_server::server::RelayServer;

/// Inter-relay connections may keep many draft-18 requests open at once.
pub(crate) const INTER_RELAY_MAX_CONCURRENT_BIDI_STREAMS: u32 = 10_000;
