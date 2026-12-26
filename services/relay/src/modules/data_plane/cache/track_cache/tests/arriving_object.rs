use std::time::Duration;

use super::super::*;
use crate::modules::test_support::relay_harness::fixtures::cached_object::{
    arriving_object, insert_closed_group, open_group, stream_key, stream_object_in_subgroup,
    subgroup_key,
};

#[tokio::test(start_paused = true)]
async fn an_arrival_is_not_settled_by_a_whole_copy_in_another_subgroup() {
    for ends_in_conflict in [false, true] {
        // Arrange: {0,0} arrives on subgroup 0, and is whole on subgroup 1
        let cache = TrackCache::new();
        let first = cache.open_subgroup(stream_key(0));
        let writer = first.begin_object(arriving_object(0, 0), 8, false);
        let second = cache.open_subgroup(subgroup_key(0, 1));
        second.insert(stream_object_in_subgroup(0, 1, 0)).unwrap();
        let mut settled = std::pin::pin!(cache.arrival_settled(stream_key(0), location(0, 0)));
        let wait = Duration::from_secs(1);
        assert!(tokio::time::timeout(wait, &mut settled).await.is_err());

        // Act: the copy of subgroup 0 is given up, or turns out to conflict
        if ends_in_conflict {
            let mut copy = stream_object_in_subgroup(0, 0, 0);
            copy.object.payload = "differs".into();
            assert!(first.insert(copy).is_err());
        }
        drop(writer);

        // Assert
        assert!(tokio::time::timeout(wait, settled).await.is_ok());
    }
}

#[test]
fn a_fetch_waits_for_an_arriving_object_that_later_ones_surround() {
    // Arrange: {0,1} is still arriving on one subgroup, {0,2} came on another
    let cache = TrackCache::new();
    cache.begin_live_ingest();
    let open = open_group(&cache, 0, &[0]);
    let _arriving = open.begin_object(arriving_object(0, 1), 8, false);
    insert_closed_group(&cache, 0, &[2]);

    // Act
    let resolution =
        cache.resolve_fetch_range(location(0, 0), location(0, 3), FetchContext::default());

    // Assert: no upstream FETCH for what is on its way
    assert_eq!(
        resolution,
        FetchRangeResolution::Serve {
            end_location: location(0, 3)
        }
    );
}
