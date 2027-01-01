//! The objects a track carries and what one subscription received of them.

use bytes::{BufMut, Bytes, BytesMut};
use serde::Serialize;

/// Send time in ns since the generator started, then the track's sequence
/// number, both big-endian.
pub const HEADER_LEN: usize = 16;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct TrackSpec {
    pub name: &'static str,
    pub objects_per_sec: u32,
    pub objects_per_group: u32,
    /// Payload bytes of the first object of each group.
    pub first_object_bytes: usize,
    pub object_bytes: usize,
}

impl TrackSpec {
    pub fn starts_group(&self, seq: u64) -> bool {
        seq.is_multiple_of(u64::from(self.objects_per_group))
    }

    pub fn len(&self, seq: u64) -> usize {
        if self.starts_group(seq) {
            self.first_object_bytes
        } else {
            self.object_bytes
        }
    }

    pub fn payload(&self, seq: u64, sent_ns: u64) -> Bytes {
        let len = self.len(seq);
        let mut payload = BytesMut::with_capacity(len);
        payload.put_u64(sent_ns);
        payload.put_u64(seq);
        payload.put_slice(&pattern()[..len - HEADER_LEN]);
        payload.freeze()
    }
}

fn pattern() -> &'static [u8] {
    static PATTERN: std::sync::LazyLock<Vec<u8>> =
        std::sync::LazyLock::new(|| (0..MAX_OBJECT_BYTES).map(|i| (i % 251) as u8).collect());
    &PATTERN
}

pub const MAX_OBJECT_BYTES: usize = 1 << 20;

/// The measured part of the run: objects sent in it are counted.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub start_ns: u64,
    pub end_ns: u64,
}

impl Window {
    pub fn contains(&self, ns: u64) -> bool {
        (self.start_ns..self.end_ns).contains(&ns)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Arrival {
    /// The first copy of an object sent in the window.
    Delivered {
        sent_ns: u64,
    },
    Duplicate,
    Corrupt,
    OutsideWindow,
}

/// What one subscription received of one track.
#[derive(Default)]
pub struct Delivery {
    /// A bit per sequence number received.
    seen: Vec<u64>,
}

impl Delivery {
    pub fn receive(&mut self, track: &TrackSpec, window: Window, payload: &[u8]) -> Arrival {
        let Some((header, rest)) = payload.split_first_chunk::<HEADER_LEN>() else {
            return Arrival::Corrupt;
        };
        let (sent_ns, seq) = header.split_at(8);
        let sent_ns = u64::from_be_bytes(sent_ns.try_into().expect("8 of 16 bytes"));
        let seq = u64::from_be_bytes(seq.try_into().expect("8 of 16 bytes"));
        // Checked before the bitset grows to `seq`.
        if payload.len() != track.len(seq)
            || rest != &pattern()[..rest.len()]
            || seq > u64::from(u32::MAX)
        {
            return Arrival::Corrupt;
        }
        if !window.contains(sent_ns) {
            return Arrival::OutsideWindow;
        }
        let (word, bit) = ((seq / 64) as usize, 1u64 << (seq % 64));
        if word >= self.seen.len() {
            self.seen.resize(word + 1, 0);
        }
        if self.seen[word] & bit != 0 {
            return Arrival::Duplicate;
        }
        self.seen[word] |= bit;
        Arrival::Delivered { sent_ns }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use proptest::prelude::*;

    use super::*;

    const TRACK: TrackSpec = TrackSpec {
        name: "video",
        objects_per_sec: 30,
        objects_per_group: 3,
        first_object_bytes: 400,
        object_bytes: 90,
    };
    const WINDOW: Window = Window {
        start_ns: 100,
        end_ns: 200,
    };

    #[test]
    fn a_payload_of_the_wrong_length_or_pattern_is_corrupt() {
        // Arrange
        let mut delivery = Delivery::default();
        let short = TRACK.payload(1, 150).slice(..89);
        let mut wrong = TRACK.payload(1, 150).to_vec();
        *wrong.last_mut().unwrap() ^= 1;

        // Act
        let arrivals = [&short[..], &wrong, &[0; 15]].map(|p| delivery.receive(&TRACK, WINDOW, p));

        // Assert
        assert_eq!(
            arrivals,
            [Arrival::Corrupt, Arrival::Corrupt, Arrival::Corrupt]
        );
    }

    #[test]
    fn the_window_includes_its_start_and_excludes_its_end() {
        // Arrange
        let mut delivery = Delivery::default();

        // Act
        let arrivals = [99, 100, 199, 200]
            .into_iter()
            .enumerate()
            .map(|(seq, sent_ns)| {
                delivery.receive(&TRACK, WINDOW, &TRACK.payload(seq as u64, sent_ns))
            })
            .collect::<Vec<_>>();

        // Assert
        assert_eq!(
            arrivals,
            [
                Arrival::OutsideWindow,
                Arrival::Delivered { sent_ns: 100 },
                Arrival::Delivered { sent_ns: 199 },
                Arrival::OutsideWindow,
            ]
        );
    }

    proptest! {
        #[test]
        fn each_sequence_number_is_delivered_once_in_any_order(
            seqs in prop::collection::vec(prop_oneof![0u64..10, 60u64..70, 126u64..130], 1..100)
        ) {
            // Arrange
            let mut delivery = Delivery::default();
            let mut model = HashSet::new();

            // Act / Assert: the bitset agrees with a set
            for seq in seqs {
                let arrival = delivery.receive(&TRACK, WINDOW, &TRACK.payload(seq, 150));
                let expected = if model.insert(seq) {
                    Arrival::Delivered { sent_ns: 150 }
                } else {
                    Arrival::Duplicate
                };
                prop_assert_eq!(arrival, expected);
            }
        }
    }
}
