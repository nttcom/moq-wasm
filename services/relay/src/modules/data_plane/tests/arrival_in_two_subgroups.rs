use std::{sync::mpsc, time::Duration};

use moqt::{
    object::{SubgroupPart, SubgroupStart},
    subscribe::{FilterTarget, RangeFilter, RangeFilters},
};

use crate::modules::{
    data_plane::cache::track_cache::location,
    test_support::relay_harness::{
        RelayHarness,
        fixtures::cached_object::{arriving_object, stream_object_in_subgroup},
    },
    test_support::within,
};

/// The runtime has one worker and the test waits on its own thread, so that a
/// task that never yields fails the test instead of hanging it.
#[test]
fn a_whole_copy_in_another_subgroup_leaves_the_worker_free() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();

    let ran = runtime.block_on(async {
        // Arrange: a viewer that takes only object 0, and object 1 arriving
        // on subgroup 0
        let harness = RelayHarness::new();
        let mut egress = harness.start_draft18_egress().await;
        let only = 0..=0;
        let filter = RangeFilter::new(0, FilterTarget::ObjectId, vec![only]).unwrap();
        egress.set_range_filters(RangeFilters::new(vec![filter]).unwrap());
        let first = harness.open_upstream_stream();
        first.header(0);
        first.objects(&[0]);
        first.send(SubgroupPart::ObjectStart {
            object: arriving_object(0, 1),
            payload_len: 8,
        });
        egress.expect_sent_object().await;
        egress.expect_sent_object().await;

        // Act: object 1 arrives whole on subgroup 1
        let second = harness.open_upstream_stream();
        second.send(SubgroupPart::Header(SubgroupStart {
            group_id: 0,
            subgroup_id: 1,
            publisher_priority: 128,
            ends_group: false,
        }));
        second.send(SubgroupPart::Object(
            stream_object_in_subgroup(0, 1, 1).object,
        ));
        within(async {
            while harness.cache().largest_location() != Some(location(0, 1)) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let (sender, receiver) = mpsc::channel();
        tokio::spawn(async move { sender.send(()) });
        let ran = receiver.recv_timeout(Duration::from_secs(2)).is_ok();
        first.reset();
        ran
    });
    runtime.shutdown_background();

    // Assert
    assert!(ran, "the only worker never ran another task");
}
