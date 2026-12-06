use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use moqt::{executor, publish::WriteOutcome};

const FINISHED_RETENTION: Duration = Duration::from_secs(5);

/// Subgroup streams this publisher has opened, kept for a few seconds after
/// they are finished so a viewer of the ledger sees groups end as well as
/// start. Whether QUIC has delivered a finished stream is not observable here.
#[derive(Clone, Default)]
pub(crate) struct StreamLedger {
    records: Arc<Mutex<Vec<StreamRecord>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRecord {
    pub track_name: String,
    pub group_id: u64,
    /// `moqt::executor::now()` when the group stream opened.
    pub opened_at: Duration,
    pub bytes: u64,
    /// `moqt::executor::now()` as each object was sent, in object order.
    pub object_sent_at: Vec<Duration>,
    pub finished_at: Option<Duration>,
}

impl StreamRecord {
    pub fn is_open(&self) -> bool {
        self.finished_at.is_none()
    }
}

impl StreamLedger {
    pub(crate) fn open(&self, track_name: &str, group_id: u64) {
        self.open_at(track_name, group_id, executor::now());
    }

    fn open_at(&self, track_name: &str, group_id: u64, now: Duration) {
        let mut records = self.records.lock().unwrap();
        forget_finished(&mut records, now);
        for record in records.iter_mut() {
            if record.track_name == track_name && record.is_open() {
                record.finished_at = Some(now);
            }
        }
        records.push(StreamRecord {
            track_name: track_name.to_string(),
            group_id,
            opened_at: now,
            bytes: 0,
            object_sent_at: Vec::new(),
            finished_at: None,
        });
    }

    pub(crate) fn add_object(&self, track_name: &str, bytes: usize) {
        let now = executor::now();
        let mut records = self.records.lock().unwrap();
        if let Some(record) = records
            .iter_mut()
            .rev()
            .find(|record| record.track_name == track_name && record.is_open())
        {
            record.bytes += bytes as u64;
            record.object_sent_at.push(now);
        }
    }

    pub(crate) fn finish(&self, track_name: &str) {
        let now = executor::now();
        let mut records = self.records.lock().unwrap();
        for record in records.iter_mut() {
            if record.track_name == track_name && record.is_open() {
                record.finished_at = Some(now);
            }
        }
    }

    /// Records an object `OriginalPublisher::write` wrote: the stream of a
    /// group it starts opens, and a stream the peer stopped is finished.
    /// `true` only for `WriteOutcome::Sent`.
    pub(crate) fn record_object(
        &self,
        track_name: &str,
        outcome: &WriteOutcome,
        bytes: usize,
    ) -> bool {
        let (WriteOutcome::Sent(placement) | WriteOutcome::Stopped(placement)) = outcome else {
            return false;
        };
        if placement.starts_group {
            self.open(track_name, placement.location.group_id);
        }
        let sent = matches!(outcome, WriteOutcome::Sent(_));
        if sent {
            self.add_object(track_name, bytes);
        } else {
            self.finish(track_name);
        }
        sent
    }

    /// Records a group `OriginalPublisher::write_group` wrote, whose stream
    /// opens and finishes at once. `true` only for `WriteOutcome::Sent`.
    pub(crate) fn record_group(
        &self,
        track_name: &str,
        outcome: &WriteOutcome,
        bytes: usize,
    ) -> bool {
        let sent = self.record_object(track_name, outcome, bytes);
        if sent {
            self.finish(track_name);
        }
        sent
    }

    pub(crate) fn snapshot(&self) -> Vec<StreamRecord> {
        let now = executor::now();
        let mut records = self.records.lock().unwrap();
        forget_finished(&mut records, now);
        records.clone()
    }
}

fn forget_finished(records: &mut Vec<StreamRecord>, now: Duration) {
    records.retain(|record| {
        record
            .finished_at
            .is_none_or(|finished_at| now.saturating_sub(finished_at) < FINISHED_RETENTION)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_the_next_group_finishes_the_previous_one_of_the_same_track() {
        // Arrange
        let ledger = StreamLedger::default();
        ledger.open("video", 1);
        ledger.add_object("video", 100);
        ledger.open("audio", 1);

        // Act
        ledger.open("video", 2);
        ledger.add_object("video", 5);

        // Assert
        let records = ledger.snapshot();
        let video: Vec<_> = records.iter().filter(|r| r.track_name == "video").collect();
        assert_eq!(video.len(), 2);
        assert!(!video[0].is_open());
        assert_eq!((video[0].bytes, video[0].object_sent_at.len()), (100, 1));
        assert!(video[1].is_open());
        assert_eq!((video[1].bytes, video[1].object_sent_at.len()), (5, 1));
        assert!(
            records
                .iter()
                .any(|r| r.track_name == "audio" && r.is_open())
        );
    }

    #[test]
    fn finish_closes_the_open_group_and_later_objects_are_not_counted() {
        // Arrange
        let ledger = StreamLedger::default();
        ledger.open("video", 1);

        // Act
        ledger.finish("video");
        ledger.add_object("video", 100);

        // Assert
        let records = ledger.snapshot();
        assert_eq!(records.len(), 1);
        assert!(!records[0].is_open());
        assert_eq!(records[0].bytes, 0);
    }

    #[test]
    fn finish_leaves_the_groups_of_other_tracks_open() {
        // Arrange
        let ledger = StreamLedger::default();
        ledger.open("video", 1);
        ledger.open("audio", 1);

        // Act
        ledger.finish("video");

        // Assert
        let open: Vec<_> = ledger
            .snapshot()
            .into_iter()
            .map(|record| (record.is_open(), record.track_name))
            .collect();
        assert_eq!(
            open,
            [(false, "video".to_string()), (true, "audio".to_string())]
        );
    }

    #[test]
    fn a_stream_is_forgotten_once_it_has_been_finished_for_the_whole_retention() {
        // Arrange: the group 1 stream finishes when group 2 opens
        let ledger = StreamLedger::default();
        let start = Duration::from_secs(100);
        ledger.open_at("video", 1, start);
        ledger.open_at("video", 2, start);

        // Act
        ledger.open_at(
            "audio",
            1,
            start + FINISHED_RETENTION - Duration::from_millis(1),
        );
        let kept = ledger.records.lock().unwrap().len();
        ledger.open_at("audio", 2, start + FINISHED_RETENTION);

        // Assert
        let groups: Vec<_> = ledger
            .records
            .lock()
            .unwrap()
            .iter()
            .map(|record| (record.track_name.clone(), record.group_id))
            .collect();
        assert_eq!(kept, 3);
        assert_eq!(
            groups,
            [
                ("video".to_string(), 2),
                ("audio".to_string(), 1),
                ("audio".to_string(), 2)
            ]
        );
    }

    #[test]
    fn opening_a_group_forgets_streams_finished_past_the_retention() {
        // Arrange
        let ledger = StreamLedger::default();
        ledger.open("video", 1);
        ledger.finish("video");

        // Act
        ledger.open_at("video", 2, executor::now() + FINISHED_RETENTION);

        // Assert: pruned without a snapshot
        let records = ledger.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].group_id, 2);
    }
}
