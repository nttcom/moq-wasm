//! IDs kept as inclusive ranges, each from its start to its end.

use std::collections::BTreeMap;

/// Adds `id` to `ranges`, joining the ones it connects.
pub(crate) fn insert_id(ranges: &mut BTreeMap<u64, u64>, id: u64) {
    let mut start = id;
    if let Some((&prev, &end)) = ranges.range(..=id).next_back() {
        if end >= id {
            return;
        }
        if end + 1 == id {
            start = prev;
        }
    }
    let end = id
        .checked_add(1)
        .and_then(|next| ranges.remove(&next))
        .unwrap_or(id);
    ranges.insert(start, end);
}

/// The end of the range that holds `id`.
pub(crate) fn range_end_holding(ranges: &BTreeMap<u64, u64>, id: u64) -> Option<u64> {
    ranges
        .range(..=id)
        .next_back()
        .map(|(_, &end)| end)
        .filter(|&end| end >= id)
}

/// Bounds the memory of the ranges when IDs leave many gaps.
pub(crate) const MAX_REMEMBERED_RANGES: usize = 256;

/// `insert_id` for IDs that may be forgotten: past `MAX_REMEMBERED_RANGES`, the
/// lowest range goes.
pub(crate) fn remember_id(ranges: &mut BTreeMap<u64, u64>, id: u64) {
    insert_id(ranges, id);
    if ranges.len() > MAX_REMEMBERED_RANGES {
        ranges.pop_first();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_lowest_range_is_forgotten_past_the_limit() {
        // Arrange: every other ID, so each is a range of its own
        let mut ranges = BTreeMap::new();

        // Act: one range more than is kept
        for index in 0..=MAX_REMEMBERED_RANGES as u64 {
            remember_id(&mut ranges, 2 * index);
        }

        // Assert
        assert_eq!(range_end_holding(&ranges, 0), None);
        assert_eq!(range_end_holding(&ranges, 2), Some(2));
    }

    proptest! {
        #[test]
        fn the_ranges_hold_what_was_inserted_and_never_touch(
            ids in prop::collection::vec(prop_oneof![0..12_u64, u64::MAX - 4..=u64::MAX], 0..24)
        ) {
            // Arrange
            let mut ranges = BTreeMap::new();
            let mut inserted = BTreeSet::new();

            // Act
            for id in ids {
                insert_id(&mut ranges, id);
                inserted.insert(id);
            }

            // Assert
            for id in (0..14).chain(u64::MAX - 6..=u64::MAX) {
                let end = range_end_holding(&ranges, id);
                prop_assert_eq!(end.is_some(), inserted.contains(&id), "{}", id);
            }
            let bounds: Vec<(u64, u64)> = ranges.into_iter().collect();
            for pair in bounds.windows(2) {
                prop_assert!(pair[0].1 + 1 < pair[1].0, "{:?}", pair);
            }
        }
    }
}
