use std::ops::Range;

use moqt::{
    fetch::RangeStatus,
    object::{GroupOrder, Location},
};

use super::fetch_delivery::delivery_order;
use crate::modules::domain::location_cursor::LocationCursor;

/// The ranges an upstream FETCH reported, each with its status, which the
/// relay keeps (draft-23 §3.2.3).
pub(crate) type ReportedGaps = Vec<(Range<LocationCursor>, RangeStatus)>;

/// Splits the gap that follows `after` (the start of the response if `None`)
/// through `last` into stretches of one status, in `group_order`: what
/// `reported` says of them, or `otherwise`. Each entry is the status through
/// its Location. `range` is what the response covers.
pub(crate) fn split_gap(
    range: &Range<LocationCursor>,
    group_order: GroupOrder,
    after: Option<Location>,
    last: Location,
    reported: &[(Range<LocationCursor>, RangeStatus)],
    otherwise: RangeStatus,
) -> Vec<(Location, RangeStatus)> {
    let key = |at| delivery_order(group_order, at);
    let in_gap = |at: &Location| {
        range.contains(&LocationCursor::At(*at))
            && after.is_none_or(|after| key(after) < key(*at))
            && key(*at) < key(last)
    };
    let mut cuts: Vec<Location> = reported
        .iter()
        .flat_map(|(reported, _)| [reported.start, reported.end])
        .flat_map(stretch_ends_around)
        .flatten()
        .filter(in_gap)
        .collect();
    cuts.push(last);
    cuts.sort_unstable_by_key(|&at| key(at));

    let mut stretches: Vec<(Location, RangeStatus)> = Vec::new();
    for cut in cuts {
        let status = reported
            .iter()
            .find(|(reported, _)| reported.contains(&LocationCursor::At(cut)))
            .map_or(otherwise, |&(_, status)| status);
        match stretches.last_mut() {
            Some(previous) if previous.1 == status => previous.0 = cut,
            _ => stretches.push((cut, status)),
        }
    }
    stretches
}

/// Where a stretch can end because a reported range starts or ends at
/// `boundary`: just before it, and, as a descending response leaves a group
/// for the one below, at the ends of its group and of the next.
fn stretch_ends_around(boundary: LocationCursor) -> [Option<Location>; 3] {
    let end_of = |group_id| Location {
        group_id,
        object_id: u64::MAX,
    };
    match boundary {
        LocationCursor::PastLast => [Some(Location::MAX), None, None],
        LocationCursor::At(at) => {
            let before = match at.object_id.checked_sub(1) {
                Some(object_id) => Some(Location { object_id, ..at }),
                None => at.group_id.checked_sub(1).map(end_of),
            };
            [
                before,
                Some(end_of(at.group_id)),
                at.group_id.checked_add(1).map(end_of),
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::modules::test_support::relay_harness::fixtures::location;

    const OBJECTS: [u64; 5] = [0, 1, 2, 3, u64::MAX];

    fn status_of(
        at: Location,
        stretches: &[(Location, RangeStatus)],
        group_order: GroupOrder,
    ) -> Option<RangeStatus> {
        stretches
            .iter()
            .find(|(last, _)| delivery_order(group_order, at) <= delivery_order(group_order, *last))
            .map(|&(_, status)| status)
    }

    fn any_location() -> impl Strategy<Value = Location> {
        (0..4u64, prop::sample::select(OBJECTS.to_vec()))
            .prop_map(|(group_id, object_id)| location(group_id, object_id))
    }

    fn any_reported() -> impl Strategy<Value = ReportedGaps> {
        let status = prop::sample::select(vec![
            RangeStatus::Unknown,
            RangeStatus::TimedOut,
            RangeStatus::Gone,
        ]);
        prop::collection::vec((any_location(), status), 0..6).prop_map(|mut boundaries| {
            boundaries.sort_unstable_by_key(|&(at, _)| at);
            boundaries
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    let range = LocationCursor::At(pair[0].0)..LocationCursor::after(pair[1].0);
                    (range, pair[0].1)
                })
                .collect()
        })
    }

    proptest! {
        #[test]
        fn every_location_of_a_gap_keeps_its_reported_status_or_gets_the_other(
            reported in any_reported(),
            descending in any::<bool>(),
            after in prop::option::of(any_location()),
            last in any_location(),
        ) {
            // Arrange: groups 0 to 3, and the objects a boundary can tell apart
            let group_order = if descending {
                GroupOrder::Descending
            } else {
                GroupOrder::Ascending
            };
            let range = LocationCursor::At(location(0, 0))..LocationCursor::after_group(3);
            let after_key = after.map(|at| delivery_order(group_order, at));
            prop_assume!(after_key < Some(delivery_order(group_order, last)));

            // Act
            let stretches = split_gap(
                &range,
                group_order,
                after,
                last,
                &reported,
                RangeStatus::TimedOut,
            );

            // Assert
            prop_assert_eq!(stretches.last().map(|&(at, _)| at), Some(last));
            let advance_and_change_status = stretches.windows(2).all(|pair| {
                delivery_order(group_order, pair[0].0) < delivery_order(group_order, pair[1].0)
                    && pair[0].1 != pair[1].1
            });
            prop_assert!(advance_and_change_status, "{:?}", stretches);
            for group_id in 0..4 {
                for object_id in OBJECTS {
                    let at = location(group_id, object_id);
                    let key = Some(delivery_order(group_order, at));
                    if key <= after_key || key > Some(delivery_order(group_order, last)) {
                        continue;
                    }
                    let expected = reported
                        .iter()
                        .find(|(reported, _)| reported.contains(&LocationCursor::At(at)))
                        .map_or(RangeStatus::TimedOut, |&(_, status)| status);
                    prop_assert_eq!(
                        status_of(at, &stretches, group_order),
                        Some(expected),
                        "{:?} in {:?}",
                        at,
                        stretches
                    );
                }
            }
        }
    }
}
