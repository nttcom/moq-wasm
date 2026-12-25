use std::time::Duration;

use bytes::Bytes;
use moqt::{
    object::{ExtensionHeaders, ForwardingPreference, Object, ObjectStatus, SubgroupStart},
    subscribe::{FilterableObject, RangeFilters},
};
use tokio::time::Instant;

use crate::modules::data_plane::cache::{disk_cache::StoredPayload, subgroup_key::SubgroupKey};

/// How long the disk cache keeps a payload, and the cap on any
/// MAX_CACHE_DURATION (draft-14 §8.1 makes caching optional).
pub(crate) const RETENTION_LIMIT: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CacheStamp {
    pub(crate) max_cache_duration: Option<Duration>,
    pub(crate) persist: bool,
}

impl CacheStamp {
    pub(crate) fn apply(self, mut object: CachedObject) -> CachedObject {
        object.expires_at = self
            .max_cache_duration
            .map(|duration| object.received_at + duration.min(RETENTION_LIMIT));
        object.persisted = self.persist;
        object
    }
}

/// Whether an object passes the object filters (draft-23 §3.3.2), judged on
/// its header alone.
pub(crate) fn passes_filters(object: &Object, filters: &RangeFilters) -> bool {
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
        properties: &object.extension_headers,
    })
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
        passes_filters(&self.object, filters)
    }

    pub(crate) fn subgroup_key(&self) -> SubgroupKey {
        SubgroupKey::of(&self.object)
    }

    /// draft-18 §9.1: a duplicate whose Forwarding Preference, Subgroup ID,
    /// Priority or Payload differ makes the track Malformed. Neither its
    /// properties nor its status are compared.
    /// A datagram's `ends_group` is not compared, as FETCH cannot carry it.
    pub(crate) fn conflicts_with(&self, other: &Self) -> bool {
        self.object.forwarding != other.object.forwarding
            || self.object.publisher_priority != other.object.publisher_priority
            || self.payload_differs(other)
    }

    fn payload_differs(&self, other: &Self) -> bool {
        if !self.is_on_disk_only() && !other.is_on_disk_only() {
            self.object.payload != other.object.payload
        } else {
            self.payload_len() != other.payload_len()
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
        datagram_object, status_object, stream_object, stream_object_in_subgroup,
        stream_object_with_payload,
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
        // Arrange: §9.1 allows extension headers to be added, removed or updated
        let first = stream_object(0, 0);
        let mut second = stream_object(0, 0);
        second.object.extension_headers = extension_headers();
        // Act / Assert
        assert!(!first.conflicts_with(&second));
    }

    #[test]
    fn a_status_change_is_not_a_conflict() {
        // Arrange
        let normal = stream_object_with_payload(0, 0, Bytes::new());
        let end_of_group = status_object(0, 0, ObjectStatus::EndOfGroup);
        // Act / Assert: draft-18 §9.1, whichever copy arrived first
        assert!(!normal.conflicts_with(&end_of_group));
        assert!(!end_of_group.conflicts_with(&normal));
    }
}
