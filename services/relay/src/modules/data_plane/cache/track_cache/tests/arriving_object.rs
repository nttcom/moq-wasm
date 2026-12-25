use super::super::*;
use crate::modules::test_support::relay_harness::fixtures::cached_object::{
    arriving_object, insert_closed_group, open_group,
};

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
