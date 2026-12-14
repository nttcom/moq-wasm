use std::cell::Cell;

use crate::modules::transport::transport_stats::TransportStats;

/// Manual byte counter because Chrome lacks `WebTransport.getStats()`; counts
/// browser-accepted payload bytes only.
#[derive(Debug, Default)]
pub(crate) struct BrowserStats {
    sent_bytes: Cell<u64>,
    received_bytes: Cell<u64>,
}

impl BrowserStats {
    pub(crate) fn add_sent(&self, bytes: usize) {
        self.sent_bytes.set(self.sent_bytes.get() + bytes as u64);
    }

    pub(crate) fn add_received(&self, bytes: usize) {
        self.received_bytes
            .set(self.received_bytes.get() + bytes as u64);
    }

    pub(crate) fn snapshot(&self) -> TransportStats {
        TransportStats {
            sent_bytes: self.sent_bytes.get(),
            received_bytes: self.received_bytes.get(),
            ..TransportStats::default()
        }
    }
}
