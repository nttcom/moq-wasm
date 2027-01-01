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
