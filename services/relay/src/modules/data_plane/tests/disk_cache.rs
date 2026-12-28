use std::time::Duration;

use bytes::Bytes;
use moqt::{TrackProperties, object::ObjectStatus};

use crate::modules::test_support::ns;
use crate::modules::{
    data_plane::cache::{
        cached_object::{CacheStamp, OBJECT_OVERHEAD_BYTES, RETENTION_LIMIT},
        disk_cache::DiskCacheTask,
        store::TrackCacheStore,
        track_cache::{FetchContext, FetchRangeResolution},
    },
    domain::{session_id::SessionId, track_key::TrackKey},
    test_support::relay_harness::{
        FetchSent, RelayHarness,
        fixtures::{
            cached_object::{status_object, stream_key, stream_object, stream_object_with_payload},
            data_object::make_status_object,
            disk_cache::{TempDir, wait_until_stored},
            location,
        },
    },
};

const PERSIST: CacheStamp = CacheStamp {
    max_cache_duration: None,
    persist: true,
    status_may_change: false,
};

struct DiskBackedTrack {
    harness: RelayHarness,
    store: TrackCacheStore,
    _disk: DiskCacheTask,
    dir: TempDir,
}

fn disk_backed_track(name: &str, max_bytes: u64, stamp: CacheStamp) -> DiskBackedTrack {
    disk_backed_track_with_memory_cap(
        name,
        max_bytes,
        stamp,
        crate::config::CacheConfig::default().memory_cache_bytes,
    )
}

fn disk_backed_track_with_memory_cap(
    name: &str,
    max_bytes: u64,
    stamp: CacheStamp,
    memory_cache_bytes: u64,
) -> DiskBackedTrack {
    let dir = TempDir::new(name);
    let disk = DiskCacheTask::run(dir.config(max_bytes));
    let store = TrackCacheStore::with_disk(Some(disk.handle()), memory_cache_bytes);
    let cache = store.get_or_create(&TrackKey::new(ns("ns"), "track"));
    DiskBackedTrack {
        harness: RelayHarness::with_cache(cache, stamp),
        store,
        _disk: disk,
        dir,
    }
}

async fn ingest_group(harness: &RelayHarness, group_id: u64, payload: &'static [u8]) {
    let stream = harness.open_upstream_stream();
    stream.header(group_id);
    stream.object_with_payload(Bytes::from_static(payload));
    stream.fin();
    harness.wait_group_closed(group_id).await;
}

async fn ingest_group_ended_by_end_of_group(
    harness: &RelayHarness,
    group_id: u64,
    payload: &'static [u8],
) {
    let stream = harness.open_upstream_stream();
    stream.header(group_id);
    stream.object_with_payload(Bytes::from_static(payload));
    stream.send(make_status_object(group_id, 1, ObjectStatus::EndOfGroup));
    harness.wait_group_closed(group_id).await;
}

async fn evict_past_memory_ttl(harness: &RelayHarness) {
    tokio::time::sleep(Duration::from_millis(5)).await;
    harness.cache().evict(Duration::ZERO);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fetch_reads_a_persisted_payload_back_from_disk_after_the_memory_ttl() {
    // Arrange
    let track = disk_backed_track("fetch-from-disk", u64::MAX, PERSIST);
    ingest_group(&track.harness, 0, b"from disk").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;

    // Act
    evict_past_memory_ttl(&track.harness).await;
    let mut fetch = track.harness.start_fetch(location(0, 0), location(0, 1));

    // Assert: the payload left memory and still reaches the subscriber unchanged
    assert_eq!(track.harness.cache().occupancy().payload_bytes, 0);
    let object = fetch.expect_object().await;
    assert_eq!(object.payload, Bytes::from_static(b"from disk"));
    assert!(matches!(fetch.expect_end().await, FetchSent::Closed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_track_not_stamped_to_persist_leaves_at_the_memory_ttl() {
    // Arrange: a downstream relay's ingest, its upstream being another relay
    let track = disk_backed_track("not-persisted", u64::MAX, CacheStamp::default());
    ingest_group(&track.harness, 0, b"memory only").await;

    // Act
    evict_past_memory_ttl(&track.harness).await;

    // Assert
    assert!(track.harness.cache().is_empty());
    assert_eq!(track.dir.segment_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_group_of_a_persisted_track_stays_without_a_disk_copy() {
    // Arrange: an empty End of Group status object closes the group
    let track = disk_backed_track("end-of-group", u64::MAX, PERSIST);
    ingest_group_ended_by_end_of_group(&track.harness, 0, b"object").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;

    // Act
    evict_past_memory_ttl(&track.harness).await;

    // Assert: the whole group is still served from the cache
    let mut fetch = track.harness.start_fetch(location(0, 0), location(0, 0));
    fetch.expect_objects(&[(0, 0), (0, 1)]).await;
    assert!(matches!(fetch.expect_end().await, FetchSent::Closed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_group_of_a_persisted_track_stays_while_a_payload_of_its_group_does() {
    // Arrange: object 0 alone has a MAX_CACHE_DURATION
    let track = disk_backed_track("end-of-group-and-payload", u64::MAX, PERSIST);
    let cache = track.harness.cache();
    let expiring = CacheStamp {
        max_cache_duration: Some(Duration::from_millis(1)),
        ..PERSIST
    };
    let open = cache.open_subgroup(stream_key(0));
    let _ = open.insert(expiring.apply(stream_object(0, 0)));
    let _ = open.insert(PERSIST.apply(stream_object(0, 1)));
    let _ = open.insert(PERSIST.apply(status_object(0, 2, ObjectStatus::EndOfGroup)));
    open.finish();
    tokio::time::sleep(Duration::from_millis(5)).await;

    // Act
    cache.evict(Duration::from_secs(60));

    // Assert
    let mut fetch = track.harness.start_fetch(location(0, 1), location(0, 0));
    fetch.expect_objects(&[(0, 1), (0, 2)]).await;
    assert!(matches!(fetch.expect_end().await, FetchSent::Closed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persisted_group_holding_no_payload_leaves_at_the_memory_ttl() {
    // Arrange: a group closed by its End of Group alone
    let track = disk_backed_track("end-of-group-alone", u64::MAX, PERSIST);
    let stream = track.harness.open_upstream_stream();
    stream.header(0);
    stream.send(make_status_object(0, 0, ObjectStatus::EndOfGroup));
    track.harness.wait_group_closed(0).await;

    // Act
    evict_past_memory_ttl(&track.harness).await;

    // Assert
    assert!(track.harness.cache().is_empty());
}

async fn ingest_past_the_byte_cap(track: &DiskBackedTrack) {
    ingest_group(&track.harness, 0, b"first!").await;
    ingest_group(&track.harness, 1, b"second").await;
    wait_until_stored(track.harness.cache(), location(1, 0)).await;
    track.dir.wait_until_no_segments().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_over_a_deleted_segment_goes_upstream() {
    // Arrange
    let track = disk_backed_track("byte-cap-fetch", 6, PERSIST);
    ingest_past_the_byte_cap(&track).await;

    // Act
    let resolution = track.harness.cache().resolve_fetch_range(
        location(0, 0),
        location(0, 1),
        FetchContext::default(),
    );

    // Assert
    assert_eq!(resolution, FetchRangeResolution::NotCovered);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn objects_whose_segment_the_byte_cap_deleted_leave_the_cache() {
    // Arrange
    let track = disk_backed_track("byte-cap-evict", 6, PERSIST);
    ingest_past_the_byte_cap(&track).await;

    // Act
    track.harness.cache().evict(Duration::from_secs(60));

    // Assert
    assert!(track.harness.cache().is_empty());
}

#[tokio::test]
async fn a_persisted_object_leaves_the_cache_at_the_retention_limit() {
    // Arrange
    let track = disk_backed_track("retention-limit", u64::MAX, PERSIST);
    ingest_group(&track.harness, 0, b"an hour").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    evict_past_memory_ttl(&track.harness).await;
    tokio::time::pause();
    tokio::time::advance(RETENTION_LIMIT).await;

    // Act
    track.harness.cache().evict(Duration::ZERO);

    // Assert
    assert!(track.harness.cache().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_group_leaves_with_the_segment_the_byte_cap_deleted() {
    // Arrange: both groups' payloads share the deleted segment
    let track = disk_backed_track("byte-cap-end-of-group", 6, PERSIST);
    ingest_group_ended_by_end_of_group(&track.harness, 0, b"first!").await;
    ingest_group_ended_by_end_of_group(&track.harness, 1, b"second").await;
    wait_until_stored(track.harness.cache(), location(1, 0)).await;
    track.dir.wait_until_no_segments().await;

    // Act
    track.harness.cache().evict(Duration::from_secs(60));

    // Assert
    assert!(track.harness.cache().is_empty());
}

#[tokio::test]
async fn the_end_of_group_of_a_persisted_group_leaves_with_it_at_the_retention_limit() {
    // Arrange
    let track = disk_backed_track("retention-limit-end-of-group", u64::MAX, PERSIST);
    ingest_group_ended_by_end_of_group(&track.harness, 0, b"an hour").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    evict_past_memory_ttl(&track.harness).await;
    tokio::time::pause();
    tokio::time::advance(RETENTION_LIMIT).await;

    // Act
    track.harness.cache().evict(Duration::ZERO);

    // Assert
    assert!(track.harness.cache().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_tracks_newest_payload_and_end_of_group_stay_when_the_payload_never_reached_disk() {
    // Arrange: the missing directory fails the write, which leaves the payload
    // in memory only, as a write dropped from a full disk cache queue does
    let track = disk_backed_track("unstored-newest-end-of-group", u64::MAX, PERSIST);
    std::fs::remove_dir(track.dir.path()).unwrap();
    track.harness.cache().begin_live_ingest();
    ingest_group_ended_by_end_of_group(&track.harness, 0, b"memory only").await;

    // Act
    evict_past_memory_ttl(&track.harness).await;

    // Assert: the newest payload stays for a late subscriber beside the End of Group
    assert_eq!(track.harness.cache().occupancy().objects, 2);
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(0, 1))
    );
}

async fn idle_live_track_for_the_retention_limit(track: &DiskBackedTrack) {
    track.harness.cache().begin_live_ingest();
    ingest_group_ended_by_end_of_group(&track.harness, 0, b"an hour").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    evict_past_memory_ttl(&track.harness).await;
    tokio::time::pause();
    tokio::time::advance(RETENTION_LIMIT).await;
}

async fn idle_live_payload_track_for_the_retention_limit(track: &DiskBackedTrack) {
    track.harness.cache().begin_live_ingest();
    ingest_group(&track.harness, 0, b"an hour").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    evict_past_memory_ttl(&track.harness).await;
    tokio::time::pause();
    tokio::time::advance(RETENTION_LIMIT).await;
}

#[tokio::test]
async fn a_live_tracks_newest_payload_object_stays_at_the_retention_limit() {
    // Arrange
    let track = disk_backed_track("retention-limit-newest-payload", u64::MAX, PERSIST);
    idle_live_payload_track_for_the_retention_limit(&track).await;

    // Act
    track.harness.cache().evict(Duration::ZERO);

    // Assert: the payload's disk copy expired, but its location stays for Content Exists
    assert_eq!(track.harness.cache().occupancy().objects, 1);
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(0, 0))
    );
}

#[tokio::test]
async fn the_kept_newest_payload_object_leaves_once_a_newer_object_arrives() {
    // Arrange: group 0's payload was kept as the newest object past the retention limit
    let track = disk_backed_track("newer-than-kept-payload", u64::MAX, PERSIST);
    idle_live_payload_track_for_the_retention_limit(&track).await;
    track.harness.cache().evict(Duration::ZERO);
    tokio::time::resume();
    ingest_group(&track.harness, 1, b"newer").await;
    wait_until_stored(track.harness.cache(), location(1, 0)).await;

    // Act
    evict_past_memory_ttl(&track.harness).await;

    // Assert
    assert_eq!(track.harness.cache().occupancy().objects, 1);
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(1, 0))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_tracks_newest_payload_object_stays_when_the_byte_cap_deletes_its_segment() {
    // Arrange: the payload exceeds the cap, so its segment is deleted after the write
    let track = disk_backed_track("byte-cap-newest-payload", 6, PERSIST);
    track.harness.cache().begin_live_ingest();
    ingest_group(&track.harness, 0, b"first!!").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    track.dir.wait_until_no_segments().await;

    // Act
    track.harness.cache().evict(Duration::from_secs(60));

    // Assert
    assert_eq!(track.harness.cache().occupancy().objects, 1);
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(0, 0))
    );
}

#[tokio::test]
async fn a_live_tracks_newest_end_of_group_outlives_its_group_payload_at_the_retention_limit() {
    // Arrange
    let track = disk_backed_track("retention-limit-newest-end-of-group", u64::MAX, PERSIST);
    idle_live_track_for_the_retention_limit(&track).await;

    // Act
    track.harness.cache().evict(Duration::ZERO);

    // Assert: the payload left; the End of Group stays for Content Exists
    assert_eq!(track.harness.cache().occupancy().objects, 1);
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(0, 1))
    );
}

#[tokio::test]
async fn the_kept_end_of_group_leaves_once_a_newer_object_arrives() {
    // Arrange: group 0's End of Group was kept as the newest object past its payload
    let track = disk_backed_track("newer-than-kept-end-of-group", u64::MAX, PERSIST);
    idle_live_track_for_the_retention_limit(&track).await;
    track.harness.cache().evict(Duration::ZERO);
    tokio::time::resume();
    ingest_group(&track.harness, 1, b"newer").await;
    wait_until_stored(track.harness.cache(), location(1, 0)).await;

    // Act
    evict_past_memory_ttl(&track.harness).await;

    // Assert
    assert_eq!(track.harness.cache().occupancy().objects, 1);
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(1, 0))
    );
}

#[tokio::test]
async fn a_track_whose_publisher_left_loses_its_persisted_objects_after_the_grace_period() {
    // Arrange
    let track = disk_backed_track("publisher-left", u64::MAX, PERSIST);
    ingest_group(&track.harness, 0, b"ended").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    evict_past_memory_ttl(&track.harness).await;
    track.harness.cache().publisher_left();
    track.harness.cache().evict(Duration::from_secs(60));
    let kept_during_grace = !track.harness.cache().is_empty();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;

    // Act
    track.harness.cache().evict(Duration::from_secs(60));

    // Assert
    assert!(kept_during_grace);
    assert!(track.harness.cache().is_empty());
    tokio::time::resume();
    track.dir.wait_until_no_segments().await;
}

#[tokio::test]
async fn a_downstream_relay_drops_the_track_of_a_publisher_gone_past_the_grace_period() {
    // Arrange: a downstream relay's ingest, which keeps its objects in memory only
    let track = disk_backed_track("publisher-left-downstream", u64::MAX, CacheStamp::default());
    ingest_group(&track.harness, 0, b"ended").await;
    track.harness.cache().publisher_left();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;

    // Act
    track.harness.cache().evict(Duration::from_secs(60));

    // Assert
    assert!(track.harness.cache().is_empty());
}

#[tokio::test]
async fn a_publisher_returning_within_the_grace_period_keeps_the_persisted_objects() {
    // Arrange
    let track = disk_backed_track("publisher-returned", u64::MAX, PERSIST);
    ingest_group(&track.harness, 0, b"resumed").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    track.harness.cache().publisher_left();
    track
        .harness
        .cache()
        .publisher_started(SessionId::new(2), TrackProperties::default());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;

    // Act
    track.harness.cache().evict(Duration::from_secs(60));

    // Assert
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(0, 0))
    );
}

#[tokio::test]
async fn a_publisher_returning_after_the_grace_period_keeps_what_it_fills_before_its_first_live_object()
 {
    // Arrange: the publisher returns after the grace period and only a
    // joining FETCH fills the cache, as for a catalog, which sends its next
    // live object only when it changes
    let track = disk_backed_track("publisher-returned-late", u64::MAX, PERSIST);
    track.harness.cache().publisher_left();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    track
        .harness
        .cache()
        .publisher_started(SessionId::new(2), TrackProperties::default());
    ingest_group(&track.harness, 0, b"catalog").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;

    // Act
    track.harness.cache().evict(Duration::from_secs(60));

    // Assert
    assert_eq!(
        track.harness.cache().largest_location(),
        Some(location(0, 0))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn store_occupancy_reports_the_bytes_on_disk() {
    // Arrange
    let track = disk_backed_track("occupancy", u64::MAX, PERSIST);

    // Act
    ingest_group(&track.harness, 0, b"nine byte").await;

    // Assert
    tokio::time::timeout(Duration::from_secs(3), async {
        while track.store.occupancy().disk_payload_bytes != 9 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stored bytes should be reported");
}

#[tokio::test]
async fn store_occupancy_reports_the_disk_cap() {
    // Arrange
    let track = disk_backed_track("cap", 5 * 1024, PERSIST);

    // Act
    let occupancy = track.store.occupancy();

    // Assert
    assert_eq!(occupancy.disk_max_bytes, 5 * 1024);
}

async fn store_object(track: &DiskBackedTrack, payload: &'static [u8]) {
    track
        .harness
        .cache()
        .insert(PERSIST.apply(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(payload),
        )))
        .unwrap();
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_duplicate_of_a_stored_payload_still_in_memory_is_compared_byte_for_byte() {
    // Arrange
    let track = disk_backed_track("duplicate-in-memory", u64::MAX, PERSIST);
    store_object(&track, b"first").await;

    // Act
    let inserted = track.harness.cache().insert(stream_object_with_payload(
        0,
        0,
        Bytes::from_static(b"other"),
    ));

    // Assert
    assert!(inserted.is_err());
    assert!(track.harness.cache().is_malformed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_cap_evicts_only_the_memory_payload_of_disk_backed_objects() {
    // Arrange: two 6-byte payloads are backed by disk, with room in memory for one
    let cap = 2 * OBJECT_OVERHEAD_BYTES + 6;
    let track = disk_backed_track_with_memory_cap("memory-cap-disk", u64::MAX, PERSIST, cap);
    ingest_group(&track.harness, 0, b"first!").await;
    wait_until_stored(track.harness.cache(), location(0, 0)).await;
    ingest_group(&track.harness, 1, b"second").await;
    wait_until_stored(track.harness.cache(), location(1, 0)).await;

    // Act
    track.store.evict(Duration::from_secs(60));

    // Assert: the oldest object lost only its memory payload and still serves from disk
    assert_eq!(track.store.occupancy().payload_bytes, 6);
    assert_eq!(track.store.occupancy().objects, 2);
    assert_eq!(track.harness.cache().memory_bytes(), cap);
    assert!(track.harness.cache().has_stored_payload(location(0, 0)));
    let mut fetch = track.harness.start_fetch(location(0, 0), location(0, 1));
    let object = fetch.expect_object().await;
    assert_eq!(object.payload, Bytes::from_static(b"first!"));
    assert!(matches!(fetch.expect_end().await, FetchSent::Closed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_duplicate_of_a_payload_only_on_disk_is_compared_by_length() {
    let cases: [(&str, &'static [u8], bool); 2] = [
        ("duplicate-on-disk-same-length", b"other", true),
        ("duplicate-on-disk-other-length", b"longer", false),
    ];
    for (name, duplicate, accepted) in cases {
        // Arrange: "first" is on disk only
        let track = disk_backed_track(name, u64::MAX, PERSIST);
        store_object(&track, b"first").await;
        evict_past_memory_ttl(&track.harness).await;

        // Act
        let inserted = track.harness.cache().insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(duplicate),
        ));

        // Assert: a different payload of the same length is not detected
        assert_eq!(inserted.is_ok(), accepted, "{name}");
        assert_eq!(track.harness.cache().is_malformed(), !accepted, "{name}");
    }
}
