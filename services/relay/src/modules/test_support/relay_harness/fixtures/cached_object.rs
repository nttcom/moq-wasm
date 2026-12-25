use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use moqt::object::{ExtensionHeaders, ForwardingPreference, Object, ObjectStatus};

use super::location;
use crate::modules::{
    data_plane::{
        cache::subgroup_key::SubgroupKey,
        cache::{
            cached_object::{CachedObject, OBJECT_OVERHEAD_BYTES},
            track_cache::{
                FetchCursor, FetchInterrupted, MAX_SUBGROUPS_PER_GROUP, NextObject,
                OpenSubgroupGuard, TrackCache, TrackMalformed,
            },
        },
    },
    domain::object_cursor::ObjectCursor,
    test_support::within,
};

pub(crate) const FIXTURE_PRIORITY: u8 = 128;
pub(crate) const MIB: usize = 1024 * 1024;
/// `CachedObject::loaded_memory_len` of an object with a 1 MiB payload.
pub(crate) const MIB_OBJECT_MEMORY: u32 = MIB as u32 + OBJECT_OVERHEAD_BYTES as u32;

pub(crate) fn subgroup_key(group_id: u64, subgroup_id: u64) -> SubgroupKey {
    SubgroupKey::Stream {
        group_id,
        subgroup_id,
    }
}

pub(crate) fn fill_group_with_subgroups(cache: &TrackCache, group_id: u64) {
    for subgroup_id in 0..MAX_SUBGROUPS_PER_GROUP as u64 {
        let open = cache.open_subgroup(subgroup_key(group_id, subgroup_id));
        if subgroup_id > 0 {
            open.finish();
        }
    }
}

pub(crate) fn stream_key(group_id: u64) -> SubgroupKey {
    SubgroupKey::Stream {
        group_id,
        subgroup_id: 0,
    }
}

pub(crate) fn stream_object(group_id: u64, object_id: u64) -> CachedObject {
    stream_object_with_payload(group_id, object_id, Bytes::from_static(b"payload"))
}

pub(crate) fn arriving_object(group_id: u64, object_id: u64) -> Object {
    Object {
        payload: Bytes::new(),
        ..stream_object(group_id, object_id).object
    }
}

pub(crate) fn stream_object_in_subgroup(
    group_id: u64,
    subgroup_id: u64,
    object_id: u64,
) -> CachedObject {
    let mut cached = stream_object(group_id, object_id);
    cached.object.forwarding = ForwardingPreference::Subgroup { subgroup_id };
    cached
}

pub(crate) fn fetched_copy_in_subgroup(
    group_id: u64,
    subgroup_id: u64,
    object_id: u64,
) -> CachedObject {
    let mut cached = stream_object_in_subgroup(group_id, subgroup_id, object_id);
    cached.forwarding_inferred = true;
    cached
}

pub(crate) fn stream_object_with_payload(
    group_id: u64,
    object_id: u64,
    payload: Bytes,
) -> CachedObject {
    CachedObject::from_object(Object {
        location: location(group_id, object_id),
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: FIXTURE_PRIORITY,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload,
        ends_group: false,
    })
}

/// A 1 MiB payload counted in `alive` until its last clone is dropped. All
/// payloads share one zeroed buffer.
pub(crate) fn counted_payload(alive: &Arc<AtomicUsize>) -> Bytes {
    alive.fetch_add(1, Ordering::Relaxed);
    Bytes::from_owner(CountedPayload(alive.clone()))
}

struct CountedPayload(Arc<AtomicUsize>);

impl AsRef<[u8]> for CountedPayload {
    fn as_ref(&self) -> &[u8] {
        static ZEROES: [u8; MIB] = [0; MIB];
        &ZEROES
    }
}

impl Drop for CountedPayload {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn status_object(group_id: u64, object_id: u64, status: ObjectStatus) -> CachedObject {
    let mut cached = stream_object_with_payload(group_id, object_id, Bytes::new());
    cached.object.status = status;
    cached
}

pub(crate) fn datagram_object(group_id: u64, object_id: u64) -> CachedObject {
    let mut cached = stream_object(group_id, object_id);
    cached.object.forwarding = ForwardingPreference::Datagram;
    cached
}

pub(crate) fn open_group<'a>(
    cache: &'a TrackCache,
    group_id: u64,
    object_ids: &[u64],
) -> OpenSubgroupGuard<'a> {
    let open = cache.open_subgroup(stream_key(group_id));
    for &object_id in object_ids {
        let _ = open.insert(stream_object(group_id, object_id));
    }
    open
}

pub(crate) fn insert_closed_group(cache: &TrackCache, group_id: u64, object_ids: &[u64]) {
    open_group(cache, group_id, object_ids).finish();
}

pub(crate) fn insert_aborted_group(cache: &TrackCache, group_id: u64, object_ids: &[u64]) {
    drop(open_group(cache, group_id, object_ids));
}

pub(crate) async fn fetch_all(
    cache: &TrackCache,
    start: moqt::object::Location,
    end: moqt::object::Location,
    group_order: moqt::object::GroupOrder,
) -> Result<Vec<moqt::object::Object>, FetchInterrupted> {
    within(async {
        let mut cursor = FetchCursor::new(cache, start, end, group_order);
        let mut objects = Vec::new();
        while let Some(object) = cursor.next().await? {
            objects.push(object.object.clone());
        }
        Ok(objects)
    })
    .await
}

pub(crate) async fn next_subgroup_object(
    cache: &TrackCache,
    key: SubgroupKey,
    generation: usize,
    from: ObjectCursor,
) -> Result<NextObject, TrackMalformed> {
    within(cache.next_subgroup_object_or_wait(key, generation, from)).await
}
