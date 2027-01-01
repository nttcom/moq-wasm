use std::sync::Arc;

use tokio::time::Instant;

use crate::modules::{
    data_plane::cache::cached_object::CachedObject,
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
            let found = if in_known {
                cached
            } else {
                self.cache
                    .next_group_object_or_wait(
                        group.group_id,
                        group.reopen_count,
                        group.next,
                        group.end_exclusive,
                    )
                    .await?
            };
            match found {
                Some(object)
                    if group.reached_end(ObjectCursor::At(object.object.location.object_id)) =>
                {
                    self.current = None;
                }
                // draft-14 §9.2.1.3: an expired object must not start to be
                // forwarded, so the FETCH cannot be completed from cache.
                Some(object) if object.is_expired(Instant::now()) => {
                    return Err(FetchInterrupted::Incomplete);
                }
                Some(object) => {
                    group.next = ObjectCursor::after(object.object.location.object_id);
                    return Ok(Some(object));
                }
                None if group.is_fully_known() => self.current = None,
                None if in_known => {
                    group.next = group
                        .known_end
                        .and_then(|end| match end {
                            LocationCursor::At(end) => Some(ObjectCursor::At(end.object_id)),
                            LocationCursor::PastLast => None,
                        })
                        .unwrap_or(group.next);
                }
                None => self.current = None,
            }
        }
    }

    fn enter_group(&self, group_id: u64) -> GroupCursor {
        let ledger = self.cache.read();
        let first_object_id = if group_id == self.start.group_id {
            self.start.object_id
        } else {
            0
        };
        let end_exclusive = if group_id == self.end.group_id && self.end.object_id != 0 {
            Some(self.end.object_id)
        } else {
            None
        };
        let reopen_count = ledger.reopen_count_in_group(group_id, end_exclusive);
        // Losing a position past the FETCH's end must not interrupt it.
        let known_end = ledger
            .known_ranges
            .end_of_range_containing(location(group_id, first_object_id))
            .map(|known_end| match end_exclusive {
                Some(end) => known_end.min(LocationCursor::At(location(group_id, end))),
                None => known_end,
            });
        GroupCursor {
            group_id,
            reopen_count,
            known_end,
            next: ObjectCursor::At(first_object_id),
            end_exclusive,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::modules::{
        data_plane::cache::{cached_object::CacheStamp, subgroup_key::SubgroupKey},
        test_support::relay_harness::fixtures::cached_object::{
            arriving_object, datagram_object, fetch_all, open_group, stream_object,
            stream_object_in_subgroup, subgroup_key,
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
    async fn a_reopening_past_the_fetch_end_fails_a_waiting_fetch_that_lost_an_object() {
        // Arrange: a FETCH of [0:0, 0:4) waits at object 2, an earlier FETCH
        // brought object 5, and subgroup 1 keeps the group open
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let other = cache.open_subgroup(subgroup_key(0, 1));
        let stream = open_group(&cache, 0, &[0, 1]);
        cache.insert(stream_object(0, 5)).unwrap();
        cache.insert_fetch_known_range(location(0, 5), location(0, 6));
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 4),
            moqt::object::GroupOrder::Ascending,
        );
        for _ in 0..2 {
            cursor.next().await.unwrap().unwrap();
        }

        // Act: the publisher is lost inside object 2, and its next stream has
        // nothing left to send
        let ((), next) = tokio::join!(
            async {
                tokio::task::yield_now().await;
                drop(stream.begin_object(arriving_object(0, 2), 8));
                drop(stream);
                cache.open_subgroup(subgroup_key(0, 0)).finish();
                other.finish();
            },
            cursor.next(),
        );

        // Assert: the new run starts past the range, but object 2 is lost
        assert!(
            matches!(next, Err(FetchInterrupted::Incomplete)),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn a_reopening_of_a_stream_that_passed_the_fetch_end_does_not_fail_a_waiting_fetch() {
        // The last objects of the aborted stream of a FETCH of [0:0, 0:4)
        for past_the_end in [&[3][..], &[3, 4]] {
            // Arrange: object 2 is not on that stream, and subgroup 1 keeps
            // the group open
            let cache = TrackCache::new();
            cache.begin_live_ingest();
            let other = cache.open_subgroup(subgroup_key(0, 1));
            let stream = open_group(&cache, 0, &[0, 1]);
            for &object_id in past_the_end {
                stream.insert(stream_object(0, object_id)).unwrap();
            }
            let mut cursor = FetchCursor::new(
                &cache,
                location(0, 0),
                location(0, 4),
                moqt::object::GroupOrder::Ascending,
            );
            for _ in 0..2 {
                cursor.next().await.unwrap().unwrap();
            }

            // Act: the stream aborts, its next one ends, and 2 arrives
            let ((), next) = tokio::join!(
                async {
                    tokio::task::yield_now().await;
                    drop(stream);
                    cache.open_subgroup(subgroup_key(0, 0)).finish();
                    other.insert(stream_object_in_subgroup(0, 1, 2)).unwrap();
                },
                cursor.next(),
            );

            // Assert
            let next = next.unwrap().unwrap();
            assert_eq!(next.object.location.object_id, 2, "{past_the_end:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_reopening_of_an_aborted_datagram_run_fails_a_waiting_fetch() {
        // Arrange: a FETCH of [0:0, 0:4) waits at object 2 of datagrams 0, 1, 3
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let run = cache.open_subgroup(key);
        for object_id in [0, 1, 3] {
            run.insert(datagram_object(0, object_id)).unwrap();
        }
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 4),
            moqt::object::GroupOrder::Ascending,
        );
        for _ in 0..2 {
            cursor.next().await.unwrap().unwrap();
        }

        // Act: the run aborts and another starts
        drop(run);
        let _again = cache.open_subgroup(key);
        let next = tokio::time::timeout(Duration::from_secs(60), cursor.next()).await;

        // Assert
        assert!(
            matches!(next, Ok(Err(FetchInterrupted::Incomplete))),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn the_first_datagram_of_a_group_does_not_fail_a_waiting_fetch() {
        // Arrange: a FETCH of [0:0, 0:3) waits at object 1 of a group on a stream
        let cache = TrackCache::new();
        let subgroup = open_group(&cache, 0, &[0]);
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 3),
            moqt::object::GroupOrder::Ascending,
        );
        let first = cursor.next().await.unwrap().unwrap();

        // Act: object 1 is the group's first datagram
        let (_datagrams, second) = tokio::join!(
            async {
                tokio::task::yield_now().await;
                let datagrams = cache.open_subgroup(SubgroupKey::Datagram { group_id: 0 });
                let _ = datagrams.insert(datagram_object(0, 1));
                datagrams
            },
            cursor.next(),
        );
        let _ = subgroup.insert(stream_object(0, 2));
        let third = cursor.next().await;
        let end = cursor.next().await;

        // Assert
        assert_eq!(first.object.location, location(0, 0));
        assert!(
            matches!(&second, Ok(Some(object)) if object.object.location == location(0, 1)),
            "{second:?}"
        );
        assert!(
            matches!(&third, Ok(Some(object)) if object.object.location == location(0, 2)),
            "{third:?}"
        );
        assert!(matches!(end, Ok(None)), "{end:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn evicting_an_old_datagram_run_does_not_fail_a_waiting_fetch() {
        // Arrange: a late datagram gave the group a second run; object 5 of
        // the first one expires
        let cache = TrackCache::new();
        let subgroup = open_group(&cache, 0, &[0]);
        let key = SubgroupKey::Datagram { group_id: 0 };
        let first_run = cache.open_subgroup(key);
        let expiring = CacheStamp {
            max_cache_duration: Some(Duration::from_millis(1)),
            ..CacheStamp::default()
        };
        let _ = first_run.insert(expiring.apply(datagram_object(0, 5)));
        first_run.finish();
        let second_run = cache.open_subgroup(key);
        let _ = second_run.insert(datagram_object(0, 6));
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 2),
            moqt::object::GroupOrder::Ascending,
        );
        assert!(cursor.next().await.unwrap().is_some());

        // Act: the eviction forgets the first run while the FETCH waits
        let ((), second) = tokio::join!(
            async {
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_millis(2)).await;
                cache.evict(Duration::from_secs(10));
                let _ = subgroup.insert(stream_object(0, 1));
            },
            cursor.next(),
        );

        // Assert
        assert!(
            matches!(&second, Ok(Some(object)) if object.object.location == location(0, 1)),
            "{second:?}"
        );
    }

    #[tokio::test]
    async fn a_datagram_run_reopened_after_an_abort_fails_a_waiting_fetch() {
        // Arrange: a FETCH of [0:0, 0:3) waits at object 1
        let cache = TrackCache::new();
        let _subgroup = open_group(&cache, 0, &[0]);
        let key = SubgroupKey::Datagram { group_id: 0 };
        let datagrams = cache.open_subgroup(key);
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 3),
            moqt::object::GroupOrder::Ascending,
        );
        assert!(cursor.next().await.unwrap().is_some());

        // Act: the datagrams are cut off and start again
        let (_reopened, second) = tokio::join!(
            async {
                tokio::task::yield_now().await;
                drop(datagrams);
                cache.open_subgroup(key)
            },
            cursor.next(),
        );

        // Assert: a datagram of the range may have been lost
        assert!(
            matches!(second, Err(FetchInterrupted::Incomplete)),
            "{second:?}"
        );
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
            relay_harness::fixtures::location,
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
