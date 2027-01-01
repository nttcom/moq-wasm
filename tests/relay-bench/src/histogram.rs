//! A log-linear histogram of microsecond values with bounded relative error.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

const SUB_BITS: u32 = 7;
/// Buckets per power of two, so a reported value is at most 1/128 above the
/// recorded one.
const SUB: u64 = 1 << SUB_BITS;
const BUCKETS: usize = (u64::BITS - SUB_BITS + 1) as usize * SUB as usize;

pub struct Histogram {
    counts: Box<[AtomicU64]>,
    max: AtomicU64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Summary {
    pub count: u64,
    pub p50: u64,
    pub p90: u64,
    pub p99: u64,
    #[serde(rename = "p99.9")]
    pub p999: u64,
    pub max: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            counts: (0..BUCKETS).map(|_| AtomicU64::new(0)).collect(),
            max: AtomicU64::new(0),
        }
    }
}

impl Histogram {
    pub fn record(&self, value: u64) {
        self.counts[index(value)].fetch_add(1, Ordering::Relaxed);
        self.max.fetch_max(value, Ordering::Relaxed);
    }

    /// `None` when nothing was recorded.
    pub fn summary(&self) -> Option<Summary> {
        let count = self.counts.iter().map(|c| c.load(Ordering::Relaxed)).sum();
        let max = self.max.load(Ordering::Relaxed);
        (count > 0).then(|| Summary {
            count,
            p50: self.percentile(count, 500),
            p90: self.percentile(count, 900),
            p99: self.percentile(count, 990),
            p999: self.percentile(count, 999),
            max,
        })
    }

    /// The nearest-rank percentile, in thousandths.
    fn percentile(&self, count: u64, permille: u64) -> u64 {
        let rank = (count * permille).div_ceil(1000).max(1);
        let mut seen = 0;
        for (index, bucket) in self.counts.iter().enumerate() {
            seen += bucket.load(Ordering::Relaxed);
            if seen >= rank {
                return highest(index).min(self.max.load(Ordering::Relaxed));
            }
        }
        self.max.load(Ordering::Relaxed)
    }
}

fn index(value: u64) -> usize {
    if value < SUB {
        return value as usize;
    }
    let shift = value.ilog2() - SUB_BITS;
    ((u64::from(shift) + 1) * SUB + (value >> shift) - SUB) as usize
}

/// The highest value `index` maps to this bucket.
fn highest(index: usize) -> u64 {
    let index = index as u64;
    if index < SUB {
        return index;
    }
    let shift = index / SUB - 1;
    let mantissa = index % SUB + SUB;
    (mantissa << shift) + ((1 << shift) - 1)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn values() -> impl Strategy<Value = Vec<u64>> {
        let value = prop_oneof![
            0..2 * SUB,
            (0..u64::BITS, -1i64..=1)
                .prop_map(|(bit, step)| (1u64 << bit).saturating_add_signed(step)),
            any::<u64>(),
            Just(u64::MAX),
        ];
        prop::collection::vec(value, 1..300)
    }

    fn assert_close(reported: u64, sorted: &[u64], permille: u64) {
        let rank = (sorted.len() as u64 * permille).div_ceil(1000).max(1);
        let exact = sorted[rank as usize - 1];
        assert!(reported >= exact, "{reported} < {exact}");
        assert!(
            reported - exact <= exact / SUB,
            "{reported} far above {exact}"
        );
    }

    #[test]
    fn nothing_recorded_has_no_summary() {
        // Arrange
        let histogram = Histogram::default();

        // Act / Assert
        assert_eq!(histogram.summary(), None);
    }

    proptest! {
        #[test]
        fn percentiles_are_within_one_bucket_of_the_sorted_values(mut recorded in values()) {
            // Arrange
            let histogram = Histogram::default();

            // Act
            for value in &recorded {
                histogram.record(*value);
            }
            let summary = histogram.summary().unwrap();

            // Assert: against a sort of the same values
            recorded.sort_unstable();
            prop_assert_eq!(summary.count, recorded.len() as u64);
            prop_assert_eq!(summary.max, *recorded.last().unwrap());
            assert_close(summary.p50, &recorded, 500);
            assert_close(summary.p90, &recorded, 900);
            assert_close(summary.p99, &recorded, 990);
            assert_close(summary.p999, &recorded, 999);
        }
    }
}
