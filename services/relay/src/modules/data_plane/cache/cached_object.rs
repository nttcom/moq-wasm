use std::{borrow::Cow, time::Duration};

use bytes::{BufMut, Bytes, BytesMut};
use moqt::{
    object::{ExtensionHeaders, ForwardingPreference, Object, ObjectStatus, SubgroupStart},
    subscribe::{FilterableObject, RangeFilters},
};
use tokio::time::Instant;

use crate::modules::data_plane::cache::{disk_cache::StoredPayload, subgroup_key::SubgroupKey};

/// How long the disk cache keeps a payload, and the cap on any
/// MAX_CACHE_DURATION (draft-14 §8.1 makes caching optional).
pub(crate) const RETENTION_LIMIT: Duration = Duration::from_secs(3600);

const IMMUTABLE_PROPERTIES: u64 = 0x0B;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CacheStamp {
    pub(crate) max_cache_duration: Option<Duration>,
    pub(crate) persist: bool,
    /// The upstream session does not compare the status of duplicates
    /// (draft-18 §9.1).
    pub(crate) status_may_change: bool,
}

impl CacheStamp {
    pub(crate) fn apply(self, mut object: CachedObject) -> CachedObject {
        object.expires_at = self
            .max_cache_duration
            .map(|duration| object.received_at + duration.min(RETENTION_LIMIT));
        object.persisted = self.persist;
        object.status_may_change = self.status_may_change;
        object
    }
}

/// Whether an object passes the object filters (draft-23 §3.3.2), judged on
/// its header alone. `status_may_change` is as on [`CachedObject`].
pub(crate) fn passes_filters(
    object: &Object,
    status_may_change: bool,
    filters: &RangeFilters,
) -> bool {
    if filters.is_empty() {
        return true;
    }
    let subgroup_id = match object.forwarding {
        ForwardingPreference::Subgroup { subgroup_id } => Some(subgroup_id),
        ForwardingPreference::Datagram => None,
    };
    filters.matches(&FilterableObject {
        subgroup_id,
        object_id: object.location.object_id,
        publisher_priority: object.publisher_priority,
        properties: &filterable_properties(&object.extension_headers, status_may_change),
    })
}

/// The properties as `RangeFilters` reads them. Immutable Properties from a
/// draft-14 publisher are in the draft-14 encoding, so their pairs are listed
/// beside the others. Only draft-14 compares duplicate statuses.
fn filterable_properties(
    headers: &ExtensionHeaders,
    status_may_change: bool,
) -> Cow<'_, ExtensionHeaders> {
    let immutable = if status_may_change {
        Vec::new()
    } else {
        headers.immutable_extensions()
    };
    if immutable.is_empty() {
        return Cow::Borrowed(headers);
    }
    let mut pairs: Vec<_> = headers
        .key_value_pairs
        .iter()
        .filter(|pair| pair.key != IMMUTABLE_PROPERTIES)
        .cloned()
        .collect();
    for contents in immutable {
        let Ok(length) = u32::try_from(contents.len()) else {
            continue;
        };
        // `ExtensionHeaders::decode` reads a length first; this is its 4-byte
        // QUIC varint.
        let mut block = BytesMut::with_capacity(4 + contents.len());
        block.put_u32(0x8000_0000 | length);
        block.put(contents);
        if let Ok(decoded) = ExtensionHeaders::decode(&mut block.freeze()) {
            pairs.extend(decoded.key_value_pairs);
        }
    }
    Cow::Owned(ExtensionHeaders::new(pairs))
}

/// draft-14 §10.2.1 canonical object as stored by the relay cache.
#[derive(Clone, Debug)]
pub(crate) struct CachedObject {
    pub(crate) object: Object,
    pub(crate) received_at: Instant,
    /// draft-14 §9.2.1.3: from this instant on, the object must not start to
    /// be forwarded. Set when the subscription or fetch it arrived on carried
    /// MAX_CACHE_DURATION.
    pub(crate) expires_at: Option<Instant>,
    pub(crate) persisted: bool,
    pub(crate) stored: Option<StoredPayload>,
    /// From a draft-14 FETCH, which carries no forwarding preference: a
    /// datagram object is in the subgroup of its Object ID (§10.4.4).
    pub(crate) forwarding_inferred: bool,
    /// From a session that does not compare the status of duplicates
    /// (draft-18 §9.1).
    pub(crate) status_may_change: bool,
    /// Position in the cache's arrival order of live datagrams; `None` while
    /// only a FETCH has delivered the object.
    pub(crate) datagram_arrival_seq: Option<u64>,
    /// Position in the order the cache took its objects, from 1; an object
    /// that arrives again after the last publisher left takes a new one.
    pub(crate) arrival: u64,
    /// The copy cached first came on a live subscription, not from a FETCH.
    pub(crate) arrived_live: bool,
}

impl CachedObject {
    pub(crate) fn from_object(object: Object) -> Self {
        Self {
            object,
            received_at: Instant::now(),
            expires_at: None,
            persisted: false,
            stored: None,
            forwarding_inferred: false,
            status_may_change: false,
            datagram_arrival_seq: None,
            arrival: 0,
            arrived_live: false,
        }
    }

    pub(crate) async fn load(&self) -> anyhow::Result<Object> {
        let mut object = self.object.clone();
        if self.object.payload.is_empty()
            && let Some(stored) = &self.stored
        {
            object.payload = stored.read().await?;
        }
        Ok(object)
    }

    fn is_on_disk_only(&self) -> bool {
        self.stored.is_some() && self.object.payload.is_empty()
    }

    pub(crate) fn payload_len(&self) -> usize {
        self.stored
            .as_ref()
            .map_or(self.object.payload.len(), |stored| stored.len)
    }

    pub(crate) fn with_stored(&self, stored: StoredPayload) -> Self {
        let mut object = self.clone();
        object.stored = Some(stored);
        object
    }

    pub(crate) fn without_memory_payload(&self) -> Self {
        let mut object = self.clone();
        object.object.payload = Bytes::new();
        object
    }

    pub(crate) fn retained_until(&self) -> Instant {
        self.expires_at
            .unwrap_or(self.received_at + RETENTION_LIMIT)
    }

    pub(crate) fn expiry(&self) -> Option<Instant> {
        if self.stored.is_some() {
            Some(self.retained_until())
        } else {
            self.expires_at
        }
    }

    pub(crate) fn is_expired(&self, now: Instant) -> bool {
        self.expiry().is_some_and(|expiry| now >= expiry)
            || self.stored.as_ref().is_some_and(StoredPayload::is_lost)
    }

    pub(crate) fn end_of_group(start: &SubgroupStart, object_id: u64) -> Self {
        Self::from_object(Object {
            location: moqt::object::Location {
                group_id: start.group_id,
                object_id,
            },
            forwarding: ForwardingPreference::Subgroup {
                subgroup_id: start.subgroup_id,
            },
            publisher_priority: start.publisher_priority,
            status: ObjectStatus::EndOfGroup,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::new(),
            ends_group: false,
        })
    }

    pub(crate) fn passes(&self, filters: &RangeFilters) -> bool {
        passes_filters(&self.object, self.status_may_change, filters)
    }

    pub(crate) fn subgroup_key(&self) -> SubgroupKey {
        SubgroupKey::of(&self.object)
    }

    /// draft-14 §8.1: a duplicate whose Forwarding Preference, Subgroup ID,
    /// Priority or Payload differ, or whose Status moves between Normal,
    /// End of Group and End of Track, makes the track Malformed. Extension
    /// header changes and transitions involving Does Not Exist are allowed.
    /// draft-18 §9.1 compares no status, so the status counts only when
    /// neither copy came from such a session.
    /// A datagram's `ends_group` is not a §10.2.1 property and FETCH cannot
    /// carry it, so it is never compared.
    pub(crate) fn conflicts_with(&self, other: &Self) -> bool {
        if self.forwarding_conflicts_with(other)
            || self.object.publisher_priority != other.object.publisher_priority
        {
            return true;
        }
        if self.object.status == ObjectStatus::DoesNotExist
            || other.object.status == ObjectStatus::DoesNotExist
        {
            return false;
        }
        let compares_status = !self.status_may_change && !other.status_may_change;
        (compares_status && self.object.status != other.object.status)
            || self.payload_differs(other)
    }

    fn payload_differs(&self, other: &Self) -> bool {
        if !self.is_on_disk_only() && !other.is_on_disk_only() {
            self.object.payload != other.object.payload
        } else {
            self.payload_len() != other.payload_len()
        }
    }

    /// A draft-14 FETCH carries no forwarding preference; its copy of a
    /// datagram object arrives as a subgroup object whose Subgroup ID is its
    /// Object ID (draft-14 §10.4.4), so that pairing is the same object, not a
    /// conflict. Objects that carry their preference are compared exactly.
    fn forwarding_conflicts_with(&self, other: &Self) -> bool {
        match (self.object.forwarding, other.object.forwarding) {
            (ForwardingPreference::Subgroup { subgroup_id }, ForwardingPreference::Datagram)
                if self.forwarding_inferred =>
            {
                subgroup_id != self.object.location.object_id
            }
            (ForwardingPreference::Datagram, ForwardingPreference::Subgroup { subgroup_id })
                if other.forwarding_inferred =>
            {
                subgroup_id != self.object.location.object_id
            }
            (forwarding, other_forwarding) => forwarding != other_forwarding,
        }
    }

    pub(crate) fn is_datagram(&self) -> bool {
        self.object.forwarding == ForwardingPreference::Datagram
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::relay_harness::fixtures::cached_object::{
        datagram_object, fetched_copy_in_subgroup, status_object, stream_object,
        stream_object_in_subgroup, stream_object_with_payload,
    };
    use moqt::object::{KeyValuePair, VariantType};

    fn extension_headers() -> ExtensionHeaders {
        ExtensionHeaders::new(vec![KeyValuePair {
            key: 2,
            value: VariantType::Even(7),
        }])
    }

    #[test]
    fn identical_duplicate_is_identical() {
        // Arrange / Act / Assert
        assert!(!stream_object(0, 0).conflicts_with(&stream_object(0, 0)));
    }

    #[test]
    fn differing_payload_is_a_conflict() {
        // Arrange
        let first = stream_object_with_payload(0, 0, Bytes::from_static(b"a"));
        let second = stream_object_with_payload(0, 0, Bytes::from_static(b"b"));
        // Act / Assert
        assert!(first.conflicts_with(&second));
    }

    #[test]
    fn differing_priority_is_a_conflict() {
        // Arrange
        let first = stream_object(0, 0);
        let mut second = stream_object(0, 0);
        second.object.publisher_priority = first.object.publisher_priority + 1;
        // Act / Assert
        assert!(first.conflicts_with(&second));
    }

    #[test]
    fn differing_subgroup_or_forwarding_preference_is_a_conflict() {
        // Arrange / Act / Assert
        assert!(stream_object(0, 0).conflicts_with(&stream_object_in_subgroup(0, 1, 0)));
        assert!(stream_object(0, 3).conflicts_with(&datagram_object(0, 3)));
    }

    #[test]
    fn fetched_copy_of_a_datagram_object_is_not_a_conflict() {
        // Arrange: §10.4.4 — the fetched copy carries subgroup id = object id
        let fetched = fetched_copy_in_subgroup(0, 5, 5);
        let live = datagram_object(0, 5);
        // Act / Assert: both orders
        assert!(!fetched.conflicts_with(&live));
        assert!(!live.conflicts_with(&fetched));
    }

    #[test]
    fn subgroup_object_with_another_subgroup_id_conflicts_with_a_datagram() {
        // Arrange
        let subgroup = fetched_copy_in_subgroup(0, 1, 5);
        let live = datagram_object(0, 5);
        // Act / Assert
        assert!(subgroup.conflicts_with(&live));
    }

    #[test]
    fn subgroup_object_with_a_known_preference_conflicts_with_a_datagram() {
        // Arrange: a live or draft-18 FETCH object tells its preference
        let subgroup = stream_object_in_subgroup(0, 5, 5);
        let live = datagram_object(0, 5);
        // Act / Assert: both orders
        assert!(subgroup.conflicts_with(&live));
        assert!(live.conflicts_with(&subgroup));
    }

    #[test]
    fn differing_extension_headers_are_not_a_conflict() {
        // Arrange: §8.1 allows extension headers to be added, removed or updated
        let first = stream_object(0, 0);
        let mut second = stream_object(0, 0);
        second.object.extension_headers = extension_headers();
        // Act / Assert
        assert!(!first.conflicts_with(&second));
    }

    #[test]
    fn transition_to_or_from_does_not_exist_is_not_a_conflict() {
        // Arrange
        let normal = stream_object(0, 0);
        let missing = status_object(0, 0, ObjectStatus::DoesNotExist);
        // Act / Assert: either arrival order is a tolerated duplicate
        assert!(!normal.conflicts_with(&missing));
        assert!(!missing.conflicts_with(&normal));
    }

    #[test]
    fn a_status_change_from_a_session_that_does_not_compare_it_is_not_a_conflict() {
        // Arrange
        let normal = stream_object_with_payload(0, 0, Bytes::new());
        let mut end_of_group = status_object(0, 0, ObjectStatus::EndOfGroup);
        end_of_group.status_may_change = true;
        // Act / Assert: draft-18 §9.1, whichever copy arrived first
        assert!(!normal.conflicts_with(&end_of_group));
        assert!(!end_of_group.conflicts_with(&normal));
    }

    #[test]
    fn a_payload_change_from_a_session_that_does_not_compare_the_status_is_a_conflict() {
        // Arrange
        let mut first = stream_object_with_payload(0, 0, Bytes::from_static(b"a"));
        first.status_may_change = true;
        let mut second = stream_object_with_payload(0, 0, Bytes::from_static(b"b"));
        second.status_may_change = true;
        // Act / Assert: draft-18 §9.1 still compares the payload
        assert!(first.conflicts_with(&second));
    }

    #[test]
    fn transition_between_normal_and_end_of_group_is_a_conflict() {
        // Arrange
        let normal = stream_object_with_payload(0, 0, Bytes::new());
        let end_of_group = status_object(0, 0, ObjectStatus::EndOfGroup);
        // Act / Assert
        assert!(normal.conflicts_with(&end_of_group));
    }
}
