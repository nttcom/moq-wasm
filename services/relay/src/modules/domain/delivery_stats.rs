use std::sync::{
    Mutex, PoisonError,
    atomic::{AtomicU64, Ordering},
};

use tokio::time::Instant;

/// The PUBLISH_DONE Stream Count of a publisher that cannot tell how many
/// streams it opened (draft-14 §9.12, draft-18 §10.11).
pub(crate) const UNKNOWN_STREAM_COUNT: u64 = (1 << 62) - 1;

#[derive(Default)]
pub(crate) struct DeliveryStats {
    streams_opened: AtomicU64,
    /// Stream opens that have not returned, including those dropped midway,
    /// which may have opened a stream without counting it.
    opens_unfinished: AtomicU64,
    streams_reset: AtomicU64,
    bytes_sent: AtomicU64,
    datagrams_dropped: AtomicU64,
    last_sent_received_at: Mutex<Option<Instant>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeliveryCounters {
    pub(crate) streams_reset: u64,
    pub(crate) bytes_sent: u64,
    /// Datagrams dropped as larger than the downstream session allows.
    pub(crate) datagrams_dropped: u64,
    pub(crate) last_sent_received_at: Option<Instant>,
}

impl DeliveryStats {
    pub(crate) fn record_stream_opened(&self) {
        self.streams_opened.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn record_stream_reset(&self) {
        self.streams_reset.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_datagram_dropped(&self) {
        self.datagrams_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_object_sent(&self, payload_bytes: usize, received_at: Instant) {
        self.bytes_sent
            .fetch_add(payload_bytes as u64, Ordering::Relaxed);
        let mut last = self
            .last_sent_received_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *last = Some(last.map_or(received_at, |previous| previous.max(received_at)));
    }

    pub(crate) fn streams_opened(&self) -> u64 {
        self.streams_opened.load(Ordering::Acquire)
    }

    /// Guards one stream open; dropping the guard before `completed` makes
    /// the Stream Count unknown.
    pub(crate) fn begin_open(&self) -> StreamOpen<'_> {
        self.opens_unfinished.fetch_add(1, Ordering::AcqRel);
        StreamOpen { stats: self }
    }

    /// The Stream Count of the subscription's PUBLISH_DONE: the streams
    /// opened, or `UNKNOWN_STREAM_COUNT` while an open is in flight or once
    /// one was abandoned midway.
    pub(crate) fn stream_count(&self) -> u64 {
        if self.opens_unfinished.load(Ordering::Acquire) > 0 {
            UNKNOWN_STREAM_COUNT
        } else {
            self.streams_opened()
        }
    }

    pub(crate) fn counters(&self) -> DeliveryCounters {
        DeliveryCounters {
            streams_reset: self.streams_reset.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            datagrams_dropped: self.datagrams_dropped.load(Ordering::Relaxed),
            last_sent_received_at: *self
                .last_sent_received_at
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        }
    }
}

pub(crate) struct StreamOpen<'a> {
    stats: &'a DeliveryStats,
}

impl StreamOpen<'_> {
    /// The open returned, with a stream or without one.
    pub(crate) fn completed(self) {
        self.stats.opens_unfinished.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{DeliveryCounters, DeliveryStats, UNKNOWN_STREAM_COUNT};

    #[test]
    fn counters_accumulate_every_record() {
        // Arrange
        let stats = DeliveryStats::default();
        let received_at = Instant::now();

        // Act
        stats.record_stream_opened();
        stats.record_stream_opened();
        stats.record_stream_reset();
        stats.record_object_sent(10, received_at);
        stats.record_object_sent(5, received_at);
        stats.record_datagram_dropped();

        // Assert
        assert_eq!(stats.streams_opened(), 2);
        assert_eq!(
            stats.counters(),
            DeliveryCounters {
                streams_reset: 1,
                bytes_sent: 15,
                datagrams_dropped: 1,
                last_sent_received_at: Some(received_at),
            }
        );
    }

    #[test]
    fn an_older_object_sent_late_does_not_move_the_delivery_position_back() {
        // Arrange
        let stats = DeliveryStats::default();
        let newer = Instant::now();
        let older = newer - Duration::from_millis(500);

        // Act
        stats.record_object_sent(1, newer);
        stats.record_object_sent(1, older);

        // Assert
        assert_eq!(stats.counters().last_sent_received_at, Some(newer));
    }

    #[test]
    fn the_stream_count_is_the_streams_opened_while_every_open_completed() {
        // Arrange
        let stats = DeliveryStats::default();
        let open = stats.begin_open();
        stats.record_stream_opened();

        // Act
        open.completed();

        // Assert
        assert_eq!(stats.stream_count(), 1);
    }

    #[test]
    fn an_open_in_flight_makes_the_stream_count_unknown() {
        // Arrange
        let stats = DeliveryStats::default();

        // Act
        let _open = stats.begin_open();

        // Assert
        assert_eq!(stats.stream_count(), UNKNOWN_STREAM_COUNT);
    }

    #[test]
    fn an_open_dropped_midway_makes_the_stream_count_unknown() {
        // Arrange
        let stats = DeliveryStats::default();
        stats.record_stream_opened();

        // Act
        let _ = stats.begin_open();

        // Assert
        assert_eq!(stats.stream_count(), UNKNOWN_STREAM_COUNT);
    }
}
