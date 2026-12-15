use std::ops::RangeInclusive;

use moqt::object::Location;
use proptest::{prelude::*, sample::select};

use crate::modules::{
    domain::location_cursor::LocationCursor, test_support::relay_harness::fixtures::location,
};

const MIDDLE: u64 = 6;

const OBJECT_IDS: [u64; 8] = [0, 1, 2, 3, 4, 5, MIDDLE, u64::MAX];

pub(crate) fn id_near_bounds() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0),
        Just(1),
        Just(u64::MAX - 1),
        Just(u64::MAX),
        0..8u64,
        any::<u64>(),
    ]
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Groups {
    first: u64,
    count: u64,
}

pub(crate) fn groups(count: u64) -> impl Strategy<Value = Groups> {
    prop_oneof![
        Just(Groups { first: 0, count }),
        Just(Groups {
            first: u64::MAX - (count - 1),
            count,
        }),
    ]
}

impl Groups {
    fn ids(self) -> RangeInclusive<u64> {
        self.first..=self.first + (self.count - 1)
    }

    pub(crate) fn positions(self) -> Vec<Location> {
        self.ids()
            .flat_map(|group_id| OBJECT_IDS.map(|object_id| location(group_id, object_id)))
            .collect()
    }

    fn end(self) -> LocationCursor {
        LocationCursor::after_group(*self.ids().end())
    }

    pub(crate) fn bounds(self) -> Vec<LocationCursor> {
        let mut bounds: Vec<LocationCursor> = self
            .positions()
            .into_iter()
            .map(LocationCursor::At)
            .collect();
        bounds.push(self.end());
        bounds
    }

    pub(crate) fn object_location(self) -> impl Strategy<Value = Location> {
        (
            self.ids(),
            select(
                OBJECT_IDS
                    .into_iter()
                    .filter(|&object_id| object_id != MIDDLE)
                    .collect::<Vec<_>>(),
            ),
        )
            .prop_map(|(group_id, object_id)| location(group_id, object_id))
    }

    pub(crate) fn stand_in(self) -> impl Strategy<Value = Location> {
        (self.ids(), select(OBJECT_IDS.to_vec()))
            .prop_map(|(group_id, object_id)| location(group_id, object_id))
    }

    pub(crate) fn bound(self) -> impl Strategy<Value = LocationCursor> {
        prop_oneof![
            9 => self.stand_in().prop_map(LocationCursor::At),
            1 => Just(self.end()),
        ]
    }
}

pub(crate) fn last_held(stand_in: Location) -> Location {
    match stand_in.object_id {
        MIDDLE => location(stand_in.group_id, u64::MAX - 1),
        _ => stand_in,
    }
}
