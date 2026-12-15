use std::sync::Arc;

use tokio::time::Instant;

use crate::modules::{
    data_plane::cache::{cached_object::CachedObject, track_cache::NextObject},
    domain::{location_cursor::LocationCursor, object_cursor::ObjectCursor},
};

use super::{FetchInterrupted, Ledger, TrackCache, location};

pub(crate) struct FetchCursor<'a> {
    cache: &'a TrackCache,
    groups: std::vec::IntoIter<u64>,
    start: moqt::object::Location,
    end: moqt::object::Location,
    current: Option<GroupCursor>,
}

struct GroupCursor {
    group_id: u64,
    reopen_count: usize,
    /// Where the decided positions of the group end. Reads inside it never
    /// wait; `TrackCache::evict` is what ends it sooner, by removing an object
    /// of the range.
    known_end: Option<LocationCursor>,
    next: ObjectCursor,
    end_exclusive: Option<u64>,
}

impl GroupCursor {
    fn reached_end(&self, cursor: ObjectCursor) -> bool {
        cursor.object_id().is_none_or(|object_id| {
            self.end_exclusive
                .is_some_and(|end_object_id| object_id >= end_object_id)
        })
    }

    fn is_known(&self, cursor: ObjectCursor) -> bool {
        self.known_end.is_some_and(|end| match cursor {
            ObjectCursor::At(object_id) => {
                LocationCursor::At(location(self.group_id, object_id)) < end
            }
            ObjectCursor::PastGroup => true,
        })
    }

    fn is_fully_known(&self) -> bool {
        self.known_end
            .is_some_and(|end| end > LocationCursor::At(location(self.group_id, u64::MAX)))
    }

    /// Where the decided positions from `cursor` end now.
    fn decided_until(&self, ledger: &Ledger, cursor: ObjectCursor) -> Option<LocationCursor> {
        let ObjectCursor::At(object_id) = cursor else {
            return None;
        };
        ledger
            .known_ranges
            .end_of_range_containing(location(self.group_id, object_id))
    }
}

impl<'a> FetchCursor<'a> {
    pub(crate) fn new(
        cache: &'a TrackCache,
        start: moqt::object::Location,
        end: moqt::object::Location,
        group_order: moqt::object::GroupOrder,
    ) -> Self {
        let mut groups = cache.read().groups_in_range(start.group_id, end.group_id);
        if matches!(group_order, moqt::object::GroupOrder::Descending) {
            groups.reverse();
        }
        Self {
            cache,
            groups: groups.into_iter(),
            start,
            end,
            current: None,
        }
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Arc<CachedObject>>, FetchInterrupted> {
        loop {
            let Some(group) = self.current.as_mut() else {
                let Some(group_id) = self.groups.next() else {
                    return Ok(None);
                };
                self.current = Some(self.enter_group(group_id));
                continue;
            };
            if group.reached_end(group.next) {
                self.current = None;
                continue;
            }
            let (in_known, cached) = {
                let ledger = self.cache.read();
                let in_known = group.is_known(group.next);
                // Knowledge only shrinks by eviction, so a decided position the
                // FETCH still owes that is no longer decided lost its object:
                // the response cannot end with a FIN (draft-18 §10.12.3).
                if in_known && group.decided_until(&ledger, group.next) < group.known_end {
                    return Err(FetchInterrupted::Incomplete);
                }
                let cached = in_known
                    .then(|| {
                        ledger
                            .next_group_object(group.group_id, group.next)
                            .filter(|object| {
                                ledger.positions_decided(
                                    group.group_id,
                                    group.next,
                                    LocationCursor::At(object.object.location),
                                )
                            })
                    })
                    .flatten();
                (in_known, cached)
            };
            let found = match cached {
                Some(object) => NextObject::Object(object),
                None if in_known => NextObject::Finished,
                None => {
                    self.cache
                        .next_group_object_or_wait(
                            group.group_id,
                            group.reopen_count,
                            group.next,
                            group.end_exclusive,
                        )
                        .await?
                }
            };
            match found {
                // draft-14 §9.2.1.3: an expired object must not start to be
                // forwarded, so the FETCH cannot be completed from cache.
                NextObject::Object(object) if object.is_expired(Instant::now()) => {
                    return Err(FetchInterrupted::Incomplete);
                }
                NextObject::Object(object) => {
                    let object_id = object.object.location.object_id;
                    group.next = ObjectCursor::after(object_id);
                    if group.reached_end(ObjectCursor::At(object_id)) {
                        self.current = None;
                        continue;
                    }
                    return Ok(Some(object));
                }
                NextObject::Aborted => return Err(FetchInterrupted::Incomplete),
                // Group reads return only cached objects: FETCH never serves
                // an object whose payload is still arriving.
                NextObject::Partial(_) => unreachable!("a group read returned a partial object"),
                NextObject::Finished if group.is_fully_known() => self.current = None,
                NextObject::Finished if in_known => {
                    group.next = group
                        .known_end
                        .and_then(|end| match end {
                            LocationCursor::At(end) => Some(ObjectCursor::At(end.object_id)),
                            LocationCursor::PastLast => None,
                        })
                        .unwrap_or(group.next);
                }
                NextObject::Finished => self.current = None,
            }
        }
    }

    fn enter_group(&self, group_id: u64) -> GroupCursor {
        let ledger = self.cache.read();
        let reopen_count = ledger.reopen_count_in_group(group_id);
        let known_end = ledger
            .known_ranges
            .end_of_range_containing(location(group_id, 0));
        let next = if group_id == self.start.group_id {
            ObjectCursor::At(self.start.object_id)
        } else {
            ObjectCursor::At(0)
        };
        let end_exclusive = if group_id == self.end.group_id && self.end.object_id != 0 {
            Some(self.end.object_id)
        } else {
            None
        };
        GroupCursor {
            group_id,
            reopen_count,
            known_end,
            next,
            end_exclusive,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::modules::{
        data_plane::cache::subgroup_key::SubgroupKey,
        test_support::relay_harness::fixtures::cached_object::{
            fetch_all, open_group, stream_object_in_subgroup,
        },
    };

    #[tokio::test]
    async fn fetch_resets_when_a_group_closes_over_an_undecided_object_id() {
        // Arrange: objects 0 and 2 arrived; object 1 was skipped and is undecided
        let cache = TrackCache::new();
        let open = open_group(&cache, 0, &[0, 2]);
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 0),
            moqt::object::GroupOrder::Ascending,
        );
        let first = cursor.next().await.unwrap().unwrap();

        // Act: the group closes while the FETCH waits at object 1
        let ((), next) = tokio::join!(
            async {
                tokio::task::yield_now().await;
                open.finish();
            },
            cursor.next(),
        );

        // Assert: object 0 was delivered and object 2 is never sent past undecided 1
        assert_eq!(first.object.location, location(0, 0));
        assert!(
            matches!(next, Err(FetchInterrupted::Incomplete)),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn fetch_waits_for_an_undecided_object_arriving_in_another_subgroup() {
        // Arrange: subgroup 0 delivered objects 0 and 2; object 1 is still undecided
        let cache = TrackCache::new();
        let subgroup0 = open_group(&cache, 0, &[0, 2]);
        let subgroup1 = cache.open_subgroup(SubgroupKey::Stream {
            group_id: 0,
            subgroup_id: 1,
        });
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 0),
            moqt::object::GroupOrder::Ascending,
        );
        let first = cursor.next().await.unwrap().unwrap();

        // Act: object 2 cannot be handed over while 1 is undecided; 1 arrives
        // late in another subgroup before the group closes
        assert!(
            tokio::time::timeout(Duration::from_millis(50), cursor.next())
                .await
                .is_err(),
            "object 2 was served past undecided object 1"
        );
        let _ = subgroup1.insert(stream_object_in_subgroup(0, 1, 1));
        let second = cursor.next().await.unwrap().unwrap();
        let third = cursor.next().await.unwrap().unwrap();
        subgroup0.finish();
        subgroup1.finish();
        let end = cursor.next().await;

        // Assert: every object is delivered in order and the decided group ends with FIN
        assert_eq!(first.object.location, location(0, 0));
        assert_eq!(second.object.location, location(0, 1));
        assert_eq!(third.object.location, location(0, 2));
        assert!(matches!(end, Ok(None)), "{end:?}");
    }

    #[tokio::test]
    async fn fetch_over_fully_decided_group_ends_with_fin() {
        // Arrange: every position of the closed group is decided
        let cache = TrackCache::new();
        open_group(&cache, 0, &[0, 1, 2]).finish();

        // Act
        let objects = fetch_all(
            &cache,
            location(0, 0),
            location(0, 0),
            moqt::object::GroupOrder::Ascending,
        )
        .await
        .unwrap();

        // Assert
        let object_ids: Vec<_> = objects
            .iter()
            .map(|object| object.location.object_id)
            .collect();
        assert_eq!(object_ids, vec![0, 1, 2]);
    }

    mod properties {
        use std::collections::BTreeSet;

        use moqt::object::Location;
        use proptest::{
            collection::{btree_set, vec},
            prelude::*,
            sample::select,
        };

        use super::*;
        use crate::modules::test_support::{
            location_strategies::{Groups, groups},
            relay_harness::fixtures::{cached_object::stream_object, location},
        };

        #[derive(Debug)]
        struct Case {
            groups: Groups,
            objects: BTreeSet<Location>,
            known: Vec<(LocationCursor, LocationCursor)>,
            start: Location,
            end: Location,
        }

        fn fetch_range(groups: Groups) -> impl Strategy<Value = (Location, Location)> {
            groups.stand_in().prop_flat_map(move |start| {
                let ends: Vec<Location> = groups
                    .positions()
                    .into_iter()
                    .filter(|end| {
                        end.group_id == start.group_id && (end.object_id == 0 || start < *end)
                    })
                    .collect();
                (Just(start), select(ends))
            })
        }

        fn case() -> impl Strategy<Value = Case> {
            groups(1).prop_flat_map(|groups| {
                (
                    btree_set(groups.object_location(), 0..6),
                    vec((groups.bound(), groups.bound()), 0..5),
                    fetch_range(groups),
                )
                    .prop_map(move |(objects, known, (start, end))| Case {
                        groups,
                        objects,
                        known,
                        start,
                        end,
                    })
            })
        }

        fn expected(
            case: &Case,
            known_positions: &BTreeSet<Location>,
        ) -> Result<Vec<Location>, ()> {
            if case.objects.is_empty() {
                return Ok(Vec::new());
            }
            let group_id = case.start.group_id;
            let end_exclusive = (case.end.group_id == group_id && case.end.object_id != 0)
                .then_some(case.end.object_id);
            let range_end = end_exclusive.map_or_else(
                || LocationCursor::after_group(group_id),
                |end| LocationCursor::At(location(group_id, end)),
            );
            let mut cursor = ObjectCursor::At(case.start.object_id);
            let mut objects = Vec::new();
            loop {
                if cursor
                    .object_id()
                    .is_none_or(|object_id| end_exclusive.is_some_and(|end| object_id >= end))
                {
                    return Ok(objects);
                }
                let from = cursor.object_id().expect("checked past the group");
                let next = case.objects.iter().copied().find(|at| {
                    at.group_id == group_id
                        && at.object_id >= from
                        && end_exclusive.is_none_or(|end| at.object_id < end)
                });
                let until = next.map_or(range_end, LocationCursor::At);
                let start_at = LocationCursor::At(location(group_id, from));
                let gap_decided = case.groups.positions().into_iter().all(|position| {
                    let at = LocationCursor::At(position);
                    !(start_at <= at && at < until) || known_positions.contains(&position)
                });
                if !gap_decided {
                    return Err(());
                }
                let Some(object) = next else {
                    return Ok(objects);
                };
                objects.push(object);
                cursor = ObjectCursor::after(object.object_id);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            #[test]
            fn fetch_serves_an_object_only_once_the_positions_before_it_are_decided(
                case in case(),
            ) {
                // Arrange
                let cache = TrackCache::new();
                for &at in &case.objects {
                    cache
                        .insert(stream_object(at.group_id, at.object_id))
                        .expect("distinct objects");
                }
                for &(from, until) in &case.known {
                    cache.insert_known_until(from, until);
                }
                let mut known_positions = BTreeSet::new();
                for &(from, until) in &case.known {
                    for position in case.groups.positions() {
                        let at = LocationCursor::At(position);
                        if from <= at && at < until {
                            known_positions.insert(position);
                        }
                    }
                }
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .unwrap();

                // Act
                let actual = runtime.block_on(fetch_all(
                    &cache,
                    case.start,
                    case.end,
                    moqt::object::GroupOrder::Ascending,
                ));
                let expected = expected(&case, &known_positions);

                // Assert
                match (expected, actual) {
                    (Ok(expected), Ok(objects)) => {
                        let actual: Vec<Location> = objects.iter().map(|o| o.location).collect();
                        prop_assert_eq!(actual, expected);
                    }
                    (Err(()), Err(FetchInterrupted::Incomplete)) => {}
                    (expected, actual) => {
                        prop_assert!(false, "expected {:?}, got {:?}", expected, actual);
                    }
                }
            }
        }
    }
}
