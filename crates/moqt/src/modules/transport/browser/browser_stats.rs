use std::cell::Cell;
use std::time::Duration;

use crate::modules::transport::transport_stats::TransportStats;

/// Counts browser-accepted payload bytes and caches `WebTransport.getStats()`'s
/// `smoothedRtt`.
#[derive(Debug, Default)]
pub(crate) struct BrowserStats {
    sent_bytes: Cell<u64>,
    received_bytes: Cell<u64>,
    rtt: Cell<Duration>,
    rtt_in_flight: Cell<bool>,
}

impl BrowserStats {
    pub(crate) fn add_sent(&self, bytes: usize) {
        self.sent_bytes.set(self.sent_bytes.get() + bytes as u64);
    }

    pub(crate) fn add_received(&self, bytes: usize) {
        self.received_bytes
            .set(self.received_bytes.get() + bytes as u64);
    }

    /// Returns `false` when a refresh is already in flight.
    pub(crate) fn begin_rtt_refresh(&self) -> bool {
        !self.rtt_in_flight.replace(true)
    }

    pub(crate) fn end_rtt_refresh(&self) {
        self.rtt_in_flight.set(false);
    }

    pub(crate) fn set_rtt(&self, rtt: Duration) {
        self.rtt.set(rtt);
    }

    pub(crate) fn snapshot(&self) -> TransportStats {
        TransportStats {
            rtt: self.rtt.get(),
            sent_bytes: self.sent_bytes.get(),
            received_bytes: self.received_bytes.get(),
            ..TransportStats::default()
        }
    }
}
