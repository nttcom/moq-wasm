use std::{
    collections::{BTreeMap, btree_map::Entry},
    hash::{BuildHasher, DefaultHasher, Hasher, RandomState},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use crate::modules::extensions::mutex::lock_ignoring_poison;
use crate::modules::moqt::{
    control_plane::control_messages::messages::parameters::location::Location,
    data_plane::{
        malformed_track_error::MalformedTrackError,
        object::{
            canonical_object::{ForwardingPreference, Object},
            object_status::ObjectStatus,
        },
    },
    version::Version,
};

pub(crate) struct ObjectLedger {
    hasher: RandomState,
    max_entries: usize,
    budget: Arc<LedgerBudget>,
    objects: std::sync::Mutex<BTreeMap<Location, Recorded>>,
}

#[derive(Clone, Copy)]
struct Recorded {
    subgroup: u64,
    packed: u64,
}

/// The objects one track's ledger records, about 65 MB. The ledgers of one
/// connection record no more than this between them either (8 times it on an
/// inter-relay one, `transport::max_ledger_objects`). Above either bound the
/// track being written forgets its smallest Location, so a conflicting
/// duplicate of an object that old is no longer detected.
pub(crate) const MAX_ENTRIES: usize = 1_000_000;

/// The objects the ledgers sharing it may still record.
#[derive(Debug)]
pub(crate) struct LedgerBudget(AtomicUsize);

impl LedgerBudget {
    pub(crate) fn new(max_objects: usize) -> Self {
        Self(AtomicUsize::new(max_objects))
    }

    fn try_take(&self) -> bool {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |free| {
                free.checked_sub(1)
            })
            .is_ok()
    }

    fn give_back(&self, objects: usize) {
        self.0.fetch_add(objects, Ordering::Relaxed);
    }
}

const PAYLOAD_HASH: u64 = (1 << 51) - 1;
const PRIORITY_SHIFT: u32 = 51;
const STATUS_SHIFT: u32 = 59;
/// A flag, not a Subgroup ID: draft-18 §1.4.1 / §11.4.2 use all 64 bits.
const DATAGRAM: u64 = 1 << 62;
const FORWARDING_INFERRED: u64 = 1 << 63;

impl std::fmt::Debug for ObjectLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectLedger").finish_non_exhaustive()
    }
}

impl Drop for ObjectLedger {
    fn drop(&mut self) {
        let objects = lock_ignoring_poison(&self.objects).len();
        self.budget.give_back(objects);
    }
}

impl ObjectLedger {
    /// A ledger no other one takes room from.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::sharing(Arc::new(LedgerBudget::new(MAX_ENTRIES)))
    }

    pub(crate) fn sharing(budget: Arc<LedgerBudget>) -> Self {
        Self::bounded(MAX_ENTRIES, budget)
    }

    fn bounded(max_entries: usize, budget: Arc<LedgerBudget>) -> Self {
        Self {
            hasher: RandomState::new(),
            max_entries,
            budget,
            objects: std::sync::Mutex::default(),
        }
    }

    pub(crate) fn payload_hasher(&self) -> PayloadHasher {
        PayloadHasher(self.hasher.build_hasher())
    }

    pub(crate) fn check(
        &self,
        object: &Object,
        source: CopySource,
    ) -> Result<(), MalformedTrackError> {
        let mut payload = self.payload_hasher();
        payload.update(&object.payload);
        self.check_hashed(object, payload, source)
    }

    pub(crate) fn check_hashed(
        &self,
        object: &Object,
        payload: PayloadHasher,
        source: CopySource,
    ) -> Result<(), MalformedTrackError> {
        let received = Recorded::new(object, payload.0.finish(), source.forwarding_inferred());
        let mut objects = lock_ignoring_poison(&self.objects);
        match objects.entry(object.location) {
            Entry::Vacant(slot) => {
                slot.insert(received);
                if objects.len() > self.max_entries || !self.budget.try_take() {
                    objects.pop_first();
                }
            }
            Entry::Occupied(mut recorded) => {
                let recorded = recorded.get_mut();
                if recorded.conflicts_with(received, object.location.object_id, source) {
                    return Err(MalformedTrackError::ConflictingDuplicate {
                        location: object.location,
                    });
                }
                let forwarding = if received.forwarding_inferred() {
                    *recorded
                } else {
                    received
                };
                if recorded.status() == ObjectStatus::DoesNotExist {
                    *recorded = received;
                }
                recorded.subgroup = forwarding.subgroup;
                recorded.packed = (recorded.packed & !(DATAGRAM | FORWARDING_INFERRED))
                    | (forwarding.packed & (DATAGRAM | FORWARDING_INFERRED));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CopySource {
    Subscription(Version),
    Fetch(Version),
}

impl CopySource {
    fn version(self) -> Version {
        match self {
            Self::Subscription(version) | Self::Fetch(version) => version,
        }
    }

    /// A draft-14 FETCH carries no forwarding preference, so a datagram
    /// object arrives as a subgroup object whose Subgroup ID is its Object
    /// ID (§10.4.4).
    fn forwarding_inferred(self) -> bool {
        matches!(self, Self::Fetch(version) if !version.fetch_carries_forwarding_preference())
    }
}

#[derive(Debug)]
pub(crate) struct PayloadHasher(DefaultHasher);

impl PayloadHasher {
    pub(crate) fn update(&mut self, piece: &[u8]) {
        self.0.write(piece);
    }
}

impl Recorded {
    fn new(object: &Object, payload_hash: u64, forwarding_inferred: bool) -> Self {
        let mut packed = (payload_hash & PAYLOAD_HASH)
            | (u64::from(object.publisher_priority) << PRIORITY_SHIFT)
            | (u64::from(u8::from(object.status)) << STATUS_SHIFT);
        let subgroup = match object.forwarding {
            ForwardingPreference::Subgroup { subgroup_id } => subgroup_id,
            ForwardingPreference::Datagram => {
                packed |= DATAGRAM;
                0
            }
        };
        if forwarding_inferred {
            packed |= FORWARDING_INFERRED;
        }
        Self { subgroup, packed }
    }

    fn priority(self) -> u8 {
        (self.packed >> PRIORITY_SHIFT) as u8
    }

    fn status(self) -> ObjectStatus {
        let code = (self.packed >> STATUS_SHIFT) as u8 & 0x7;
        ObjectStatus::try_from(code).expect("`new` packs a valid status")
    }

    fn payload_hash(self) -> u64 {
        self.packed & PAYLOAD_HASH
    }

    fn datagram(self) -> bool {
        self.packed & DATAGRAM != 0
    }

    fn forwarding_inferred(self) -> bool {
        self.packed & FORWARDING_INFERRED != 0
    }

    fn conflicts_with(self, other: Self, object_id: u64, source: CopySource) -> bool {
        if self.forwarding_conflicts_with(other, object_id) || self.priority() != other.priority() {
            return true;
        }
        let (status, other_status) = (self.status(), other.status());
        if status == ObjectStatus::DoesNotExist || other_status == ObjectStatus::DoesNotExist {
            return false;
        }
        (source.version().compares_duplicate_status() && status != other_status)
            || self.payload_hash() != other.payload_hash()
    }

    fn forwarding_conflicts_with(self, other: Self, object_id: u64) -> bool {
        match (self.datagram(), other.datagram()) {
            (true, true) => false,
            (true, false) => !(other.forwarding_inferred() && other.subgroup == object_id),
            (false, true) => !(self.forwarding_inferred() && self.subgroup == object_id),
            (false, false) => self.subgroup != other.subgroup,
        }
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use crate::object::StreamPriority;
    use bytes::Bytes;

    use std::sync::Arc;

    use super::{CopySource, LedgerBudget, MAX_ENTRIES, ObjectLedger, Recorded};
    use crate::{
        Version,
        fetch::Fetch,
        modules::test_support::{
            PublishedTrack, data_receiver, fetch_answered_with, location, next_subgroup,
            object_with_extensions, published_track, published_track_over, read_subgroup_objects,
            send_subgroup_object, within,
        },
        object::{
            DataReceiver, ExtensionHeaders, ForwardingPreference, KeyValuePair, Location,
            MalformedTrackError, Object, ObjectStatus, StreamReceiveError, Subgroup, SubgroupPart,
            SubgroupStart, TrackData, VariantType,
        },
    };

    fn conflict(object: &Object) -> Result<(), MalformedTrackError> {
        Err(MalformedTrackError::ConflictingDuplicate {
            location: object.location,
        })
    }

    fn status_object(status: ObjectStatus) -> Object {
        Object {
            status,
            payload: Bytes::new(),
            ..object_with_extensions()
        }
    }

    const LIVE: CopySource = CopySource::Subscription(Version::Draft14);
    const DRAFT18: CopySource = CopySource::Subscription(Version::Draft18);
    const DRAFT14_FETCH: CopySource = CopySource::Fetch(Version::Draft14);
    const DRAFT18_FETCH: CopySource = CopySource::Fetch(Version::Draft18);

    fn check_both(first: &Object, second: &Object) -> Result<(), MalformedTrackError> {
        check_both_from(first, second, LIVE)
    }

    fn check_both_from(
        first: &Object,
        second: &Object,
        source: CopySource,
    ) -> Result<(), MalformedTrackError> {
        let ledger = ObjectLedger::new();
        ledger.check(first, source).unwrap();
        ledger.check(second, source)
    }

    #[test]
    fn a_payload_hashed_in_pieces_matches_the_whole_payload() {
        // Arrange
        let ledger = ObjectLedger::new();
        let object = object_with_extensions();
        ledger.check(&object, LIVE).unwrap();
        let mut pieces = ledger.payload_hasher();
        let (first, rest) = object.payload.split_at(1);
        pieces.update(first);
        pieces.update(rest);

        // Act
        let result = ledger.check_hashed(&object, pieces, LIVE);

        // Assert: the same object, however its payload arrived
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_ledger_entry_takes_32_bytes() {
        // Act
        let entry = std::mem::size_of::<(Location, Recorded)>();
        // Assert: MAX_ENTRIES states the memory of a full ledger from this size
        assert_eq!(entry, 32);
    }

    #[test]
    fn an_identical_duplicate_passes() {
        // Arrange
        let object = object_with_extensions();
        // Act / Assert
        assert_eq!(check_both(&object, &object), Ok(()));
    }

    #[test]
    fn a_duplicate_with_other_extension_headers_passes() {
        // Arrange
        let first = object_with_extensions();
        let second = Object {
            extension_headers: ExtensionHeaders::new(vec![KeyValuePair {
                key: 0x02,
                value: VariantType::Even(1),
            }]),
            ..first.clone()
        };
        // Act / Assert
        assert_eq!(check_both(&first, &second), Ok(()));
    }

    #[test]
    fn a_duplicate_with_another_payload_is_a_conflict() {
        // Arrange
        let first = object_with_extensions();
        let second = Object {
            payload: Bytes::from_static(b"other"),
            ..first.clone()
        };
        // Act / Assert
        assert_eq!(check_both(&first, &second), conflict(&first));
    }

    #[test]
    fn a_duplicate_with_a_payload_of_the_same_length_is_a_conflict() {
        // Arrange
        let first = Object {
            payload: Bytes::from_static(b"aa"),
            ..object_with_extensions()
        };
        let second = Object {
            payload: Bytes::from_static(b"ab"),
            ..first.clone()
        };
        // Act / Assert
        assert_eq!(check_both(&first, &second), conflict(&first));
    }

    #[test]
    fn a_duplicate_with_another_priority_is_a_conflict() {
        // Arrange
        let first = object_with_extensions();
        let second = Object {
            publisher_priority: first.publisher_priority + 1,
            ..first.clone()
        };
        // Act / Assert
        assert_eq!(check_both(&first, &second), conflict(&first));
    }

    #[test]
    fn a_duplicate_in_another_subgroup_is_a_conflict() {
        // Arrange
        let first = object_with_extensions();
        let second = Object {
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 9 },
            ..first.clone()
        };
        // Act / Assert
        assert_eq!(check_both(&first, &second), conflict(&first));
    }

    #[test]
    fn a_duplicate_with_another_forwarding_preference_is_a_conflict() {
        // Arrange
        let first = object_with_extensions();
        let second = Object {
            forwarding: ForwardingPreference::Datagram,
            ..first.clone()
        };
        // Act / Assert: both orders
        assert_eq!(check_both(&first, &second), conflict(&first));
        assert_eq!(check_both(&second, &first), conflict(&first));
    }

    #[test]
    fn a_draft18_subgroup_of_u64_max_and_a_datagram_are_a_conflict() {
        // Arrange: draft-18 §1.4.1 and §11.4.2 give a Subgroup ID all 64 bits
        let in_subgroup = Object {
            forwarding: ForwardingPreference::Subgroup {
                subgroup_id: u64::MAX,
            },
            ..object_with_extensions()
        };
        let datagram = Object {
            forwarding: ForwardingPreference::Datagram,
            ..in_subgroup.clone()
        };

        // Act
        let subgroup_first = check_both_from(&in_subgroup, &datagram, DRAFT18);
        let datagram_first = check_both_from(&datagram, &in_subgroup, DRAFT18);

        // Assert: draft-18 §9.1, in both orders
        assert_eq!(subgroup_first, conflict(&in_subgroup));
        assert_eq!(datagram_first, conflict(&in_subgroup));
    }

    #[test]
    fn a_draft14_status_moving_between_normal_end_of_group_and_end_of_track_is_a_conflict() {
        let statuses = [
            ObjectStatus::Normal,
            ObjectStatus::EndOfGroup,
            ObjectStatus::EndOfTrack,
        ];
        for first in statuses {
            for second in statuses.into_iter().filter(|second| *second != first) {
                // Arrange
                let (first, second) = (status_object(first), status_object(second));
                // Act / Assert: draft-14 §8.1 item 1
                assert_eq!(
                    check_both(&first, &second),
                    conflict(&first),
                    "{:?} then {:?}",
                    first.status,
                    second.status
                );
            }
        }
    }

    #[test]
    fn a_draft14_status_moving_to_or_from_does_not_exist_passes() {
        // Arrange
        let normal = object_with_extensions();
        let missing = status_object(ObjectStatus::DoesNotExist);
        // Act / Assert: draft-14 §8.1 item 1, both orders
        assert_eq!(check_both(&normal, &missing), Ok(()));
        assert_eq!(check_both(&missing, &normal), Ok(()));
    }

    #[test]
    fn a_draft18_duplicate_with_another_status_passes() {
        let statuses = [
            ObjectStatus::Normal,
            ObjectStatus::EndOfGroup,
            ObjectStatus::EndOfTrack,
        ];
        for first in statuses {
            for second in statuses.into_iter().filter(|second| *second != first) {
                // Arrange
                let (first, second) = (status_object(first), status_object(second));
                // Act / Assert: draft-18 §9.1 compares no status
                assert_eq!(
                    check_both_from(&first, &second, DRAFT18),
                    Ok(()),
                    "{:?} then {:?}",
                    first.status,
                    second.status
                );
            }
        }
    }

    #[test]
    fn a_draft18_duplicate_with_another_preference_subgroup_priority_or_payload_is_a_conflict() {
        // Arrange
        let first = object_with_extensions();
        let copies = [
            Object {
                forwarding: ForwardingPreference::Datagram,
                ..first.clone()
            },
            Object {
                forwarding: ForwardingPreference::Subgroup { subgroup_id: 9 },
                ..first.clone()
            },
            Object {
                publisher_priority: first.publisher_priority + 1,
                ..first.clone()
            },
            Object {
                payload: Bytes::from_static(b"other"),
                ..first.clone()
            },
        ];
        for copy in copies {
            // Act / Assert: draft-18 §9.1
            assert_eq!(
                check_both_from(&first, &copy, DRAFT18),
                conflict(&first),
                "{copy:?}"
            );
        }
    }

    #[test]
    fn an_object_found_missing_is_still_compared_with_its_first_copy() {
        // Arrange
        let ledger = ObjectLedger::new();
        let normal = object_with_extensions();
        ledger.check(&normal, LIVE).unwrap();
        ledger
            .check(&status_object(ObjectStatus::DoesNotExist), LIVE)
            .unwrap();
        let other = Object {
            payload: Bytes::from_static(b"other"),
            ..normal.clone()
        };
        // Act / Assert
        assert_eq!(ledger.check(&other, LIVE), conflict(&normal));
    }

    fn datagram() -> Object {
        Object {
            forwarding: ForwardingPreference::Datagram,
            ..object_with_extensions()
        }
    }

    fn fetched_in(object: &Object, subgroup_id: u64) -> Object {
        Object {
            forwarding: ForwardingPreference::Subgroup { subgroup_id },
            ..object.clone()
        }
    }

    #[test]
    fn a_draft14_fetched_copy_of_a_datagram_in_the_subgroup_of_its_object_id_passes() {
        // Arrange
        let live = datagram();
        let fetched = fetched_in(&live, live.location.object_id);
        let (live_first, fetched_first) = (ObjectLedger::new(), ObjectLedger::new());
        live_first.check(&live, LIVE).unwrap();
        fetched_first.check(&fetched, DRAFT14_FETCH).unwrap();
        // Act / Assert: both orders
        assert_eq!(live_first.check(&fetched, DRAFT14_FETCH), Ok(()));
        assert_eq!(fetched_first.check(&live, LIVE), Ok(()));
    }

    #[test]
    fn a_draft14_fetched_copy_of_a_datagram_in_another_subgroup_is_a_conflict() {
        // Arrange
        let live = datagram();
        let ledger = ObjectLedger::new();
        ledger.check(&live, LIVE).unwrap();
        // Act / Assert
        assert_eq!(
            ledger.check(
                &fetched_in(&live, live.location.object_id + 1),
                DRAFT14_FETCH
            ),
            conflict(&live)
        );
    }

    #[test]
    fn a_draft14_fetched_copy_is_compared_exactly_once_the_live_object_arrives() {
        // Arrange: the live datagram tells the preference the FETCH copy lacked
        let live = datagram();
        let fetched = fetched_in(&live, live.location.object_id);
        let ledger = ObjectLedger::new();
        ledger.check(&fetched, DRAFT14_FETCH).unwrap();
        ledger.check(&live, LIVE).unwrap();
        // Act / Assert: a subgroup copy with a known preference
        assert_eq!(ledger.check(&fetched, LIVE), conflict(&live));
    }

    #[test]
    fn a_draft14_fetched_copy_of_a_missing_datagram_keeps_it_a_datagram() {
        // Arrange: the FETCH copy replaces the Does Not Exist one
        let live = datagram();
        let missing = Object {
            status: ObjectStatus::DoesNotExist,
            payload: Bytes::new(),
            ..live.clone()
        };
        let in_subgroup = fetched_in(&live, live.location.object_id);
        let ledger = ObjectLedger::new();
        ledger.check(&missing, LIVE).unwrap();
        ledger.check(&in_subgroup, DRAFT14_FETCH).unwrap();
        // Act / Assert
        assert_eq!(ledger.check(&in_subgroup, LIVE), conflict(&live));
    }

    #[test]
    fn a_subgroup_copy_of_a_datagram_with_a_known_preference_is_a_conflict() {
        // Arrange: draft-18 FETCH carries the preference
        let live = datagram();
        let ledger = ObjectLedger::new();
        ledger.check(&live, LIVE).unwrap();
        // Act / Assert
        assert_eq!(
            ledger.check(&fetched_in(&live, live.location.object_id), DRAFT18_FETCH),
            conflict(&live)
        );
    }

    fn at(object_id: u64) -> Object {
        Object {
            location: location(0, object_id),
            ..object_with_extensions()
        }
    }

    fn recorded(ledger: &ObjectLedger) -> Vec<u64> {
        let objects = ledger.objects.lock().unwrap();
        objects.keys().map(|location| location.object_id).collect()
    }

    #[test]
    fn a_ledger_at_the_shared_total_forgets_only_its_own_smallest_location() {
        // Arrange
        let budget = Arc::new(LedgerBudget::new(3));
        let first = ObjectLedger::sharing(budget.clone());
        let second = ObjectLedger::sharing(budget);
        for object_id in 0..2 {
            first.check(&at(object_id), LIVE).unwrap();
        }
        second.check(&at(0), LIVE).unwrap();

        // Act
        second.check(&at(1), LIVE).unwrap();

        // Assert
        assert_eq!(recorded(&first), [0, 1]);
        assert_eq!(recorded(&second), [1]);
    }

    mod shared_total {
        use std::sync::atomic::Ordering;

        use proptest::{collection::vec, prelude::*};

        use super::*;

        const TRACKS: usize = 3;

        proptest! {
            #[test]
            fn the_shared_total_is_never_exceeded_and_dropped_ledgers_return_it(
                total in 0..8usize,
                per_ledger in 1..5usize,
                ops in vec((0..TRACKS, 0..16u64, prop::bool::weighted(0.1)), 0..64),
            ) {
                // Arrange
                let budget = Arc::new(LedgerBudget::new(total));
                let new_ledger = || ObjectLedger::bounded(per_ledger, budget.clone());
                let mut ledgers: Vec<ObjectLedger> = (0..TRACKS).map(|_| new_ledger()).collect();

                for (track, object_id, dropped) in ops {
                    // Act
                    if dropped {
                        ledgers[track] = new_ledger();
                    } else {
                        ledgers[track].check(&at(object_id), LIVE).unwrap();
                    }

                    // Assert
                    let held: usize = ledgers.iter().map(|ledger| recorded(ledger).len()).sum();
                    prop_assert!(held <= total);
                    prop_assert_eq!(held + budget.0.load(Ordering::Relaxed), total);
                    prop_assert!(ledgers.iter().all(|ledger| recorded(ledger).len() <= per_ledger));
                }
                drop(ledgers);
                prop_assert_eq!(budget.0.load(Ordering::Relaxed), total);
            }
        }
    }

    #[test]
    fn a_full_ledger_forgets_its_smallest_location() {
        // Arrange
        let ledger = ObjectLedger::bounded(3, Arc::new(LedgerBudget::new(MAX_ENTRIES)));
        let at = |object_id| Object {
            location: location(0, object_id),
            ..object_with_extensions()
        };
        for object_id in 0..4 {
            ledger.check(&at(object_id), LIVE).unwrap();
        }
        let entries = ledger.objects.lock().unwrap().len();
        let other = |object_id| Object {
            payload: Bytes::from_static(b"other"),
            ..at(object_id)
        };

        // Act
        let kept = ledger.check(&other(3), LIVE);
        let forgotten = ledger.check(&other(0), LIVE);

        // Assert: a conflict is found only for a location still recorded
        assert_eq!(entries, 3);
        assert_eq!(kept, conflict(&at(3)));
        assert_eq!(forgotten, Ok(()));
    }

    #[test]
    fn objects_at_other_locations_are_not_compared() {
        // Arrange
        let first = object_with_extensions();
        let second = Object {
            location: location(first.location.group_id, first.location.object_id + 1),
            payload: Bytes::from_static(b"other"),
            publisher_priority: first.publisher_priority + 1,
            ..first.clone()
        };
        // Act / Assert
        assert_eq!(check_both(&first, &second), Ok(()));
    }

    async fn receive_second_copy(
        track: &PublishedTrack,
        receiver: &mut DataReceiver,
        first: &Object,
        second: &Object,
    ) -> Result<Option<Subgroup>, StreamReceiveError> {
        within(send_subgroup_object(&track.client, &track.published, first)).await;
        let mut first_stream = within(next_subgroup(receiver)).await;
        let delivered = within(read_subgroup_objects(&mut first_stream)).await;
        assert_eq!(
            delivered
                .iter()
                .map(|object| object.location)
                .collect::<Vec<_>>(),
            [first.location]
        );
        within(send_subgroup_object(
            &track.client,
            &track.published,
            second,
        ))
        .await;
        let mut second_stream = within(next_subgroup(receiver)).await;
        within(second_stream.receive()).await.unwrap();
        within(second_stream.receive()).await
    }

    async fn assert_subgroup_copies(track: PublishedTrack) {
        // Arrange
        let identical = object_with_extensions();
        let first = Object {
            location: location(identical.location.group_id + 1, 0),
            ..identical.clone()
        };
        let other_payload = Object {
            payload: Bytes::from_static(b"other"),
            ..first.clone()
        };
        let mut receiver = data_receiver(&track.server, &track.accepted).await;

        // Act
        let identical_copy =
            receive_second_copy(&track, &mut receiver, &identical, &identical).await;
        let conflicting_copy =
            receive_second_copy(&track, &mut receiver, &first, &other_payload).await;

        // Assert
        assert!(
            matches!(&identical_copy, Ok(Some(Subgroup::Object(object)))
                if object.payload == identical.payload),
            "{identical_copy:?}"
        );
        assert!(
            matches!(
                conflicting_copy,
                Err(StreamReceiveError::MalformedTrack(
                    MalformedTrackError::ConflictingDuplicate { location }
                )) if location == first.location
            ),
            "{conflicting_copy:?}"
        );
    }

    #[tokio::test]
    async fn a_subgroup_object_repeated_with_another_payload_is_a_malformed_track() {
        assert_subgroup_copies(published_track("ledger-subgroup-copies").await).await;
    }

    #[tokio::test]
    async fn a_draft18_subgroup_object_repeated_with_another_payload_is_a_malformed_track() {
        assert_subgroup_copies(
            published_track_over("ledger-subgroup-copies-draft18", Version::Draft18).await,
        )
        .await;
    }

    async fn receive_status_change(
        track: PublishedTrack,
    ) -> Result<Option<Subgroup>, StreamReceiveError> {
        let first = status_object(ObjectStatus::EndOfGroup);
        let second = status_object(ObjectStatus::EndOfTrack);
        let mut receiver = data_receiver(&track.server, &track.accepted).await;
        receive_second_copy(&track, &mut receiver, &first, &second).await
    }

    #[tokio::test]
    async fn a_status_change_of_a_received_object_is_a_malformed_track_on_draft14() {
        // Arrange
        let track = published_track("ledger-status-change").await;
        let location = status_object(ObjectStatus::EndOfGroup).location;
        // Act
        let second_copy = receive_status_change(track).await;
        // Assert: draft-14 §8.1 item 1
        assert!(
            matches!(
                second_copy,
                Err(StreamReceiveError::MalformedTrack(
                    MalformedTrackError::ConflictingDuplicate { location: conflicting }
                )) if conflicting == location
            ),
            "{second_copy:?}"
        );
    }

    #[tokio::test]
    async fn a_status_change_of_a_received_object_is_accepted_on_draft18() {
        // Arrange
        let track = published_track_over("ledger-status-change-draft18", Version::Draft18).await;
        // Act
        let second_copy = receive_status_change(track).await;
        // Assert: draft-18 §9.1 compares no status, and the copy is passed on
        assert!(
            matches!(&second_copy, Ok(Some(Subgroup::Object(object)))
                if object.status == ObjectStatus::EndOfTrack),
            "{second_copy:?}"
        );
    }

    async fn assert_copy_arriving_in_pieces(track: PublishedTrack) {
        // Arrange: the second copy's payload is sent in two pieces, the
        // second only after the first piece has been read
        let first = object_with_extensions();
        let mut receiver = data_receiver(&track.server, &track.accepted).await;
        within(send_subgroup_object(
            &track.client,
            &track.published,
            &first,
        ))
        .await;
        let mut first_stream = within(next_subgroup(&mut receiver)).await;
        within(read_subgroup_objects(&mut first_stream)).await;
        let ForwardingPreference::Subgroup { subgroup_id } = first.forwarding else {
            unreachable!("object_with_extensions is a subgroup object");
        };
        let mut sender = within(async {
            track
                .client
                .publisher()
                .create_stream(&track.published)
                .next(StreamPriority::NEUTRAL)
                .await
                .unwrap()
                .start(SubgroupStart {
                    group_id: first.location.group_id,
                    subgroup_id,
                    publisher_priority: first.publisher_priority,
                    ends_group: false,
                })
                .await
                .unwrap()
        })
        .await;
        let other = Bytes::from_static(b"other payload");
        let head = Object {
            payload: Bytes::new(),
            ..first.clone()
        };
        within(sender.begin_object(&head, other.len()))
            .await
            .unwrap();
        within(sender.send_payload(&other.slice(..1)))
            .await
            .unwrap();
        let mut second_stream = within(next_subgroup(&mut receiver)).await.into_parts();
        within(second_stream.receive()).await.unwrap();
        let start = within(second_stream.receive()).await;
        let first_piece = within(second_stream.receive()).await;

        // Act
        within(sender.send_payload(&other.slice(1..)))
            .await
            .unwrap();
        let last_piece = within(second_stream.receive()).await;

        // Assert: draft-14 §8.1 / draft-18 §9.1, checked once the payload is
        // complete
        assert!(
            matches!(start, Ok(Some(SubgroupPart::ObjectStart { .. }))),
            "{start:?}"
        );
        assert!(
            matches!(
                first_piece,
                Ok(Some(SubgroupPart::Payload { last: false, .. }))
            ),
            "{first_piece:?}"
        );
        assert!(
            matches!(
                last_piece,
                Err(StreamReceiveError::MalformedTrack(
                    MalformedTrackError::ConflictingDuplicate { location }
                )) if location == first.location
            ),
            "{last_piece:?}"
        );
    }

    #[tokio::test]
    async fn a_copy_arriving_in_pieces_with_another_payload_is_a_malformed_track() {
        assert_copy_arriving_in_pieces(published_track("ledger-copy-in-pieces").await).await;
    }

    #[tokio::test]
    async fn a_draft18_copy_arriving_in_pieces_with_another_payload_is_a_malformed_track() {
        assert_copy_arriving_in_pieces(
            published_track_over("ledger-copy-in-pieces-draft18", Version::Draft18).await,
        )
        .await;
    }

    async fn assert_datagram_copies(track: PublishedTrack) {
        // Arrange
        let first = Object {
            forwarding: ForwardingPreference::Datagram,
            ..object_with_extensions()
        };
        let other_priority = Object {
            publisher_priority: first.publisher_priority + 1,
            ..first.clone()
        };
        let mut sender = track.client.publisher().create_datagram(&track.published);
        let mut receiver = data_receiver(&track.server, &track.accepted).await;

        // Act
        sender.send_object(&first).await.unwrap();
        let delivered = within(receiver.next()).await;
        sender.send_object(&other_priority).await.unwrap();
        let repeated = within(receiver.next()).await;

        // Assert
        assert!(
            matches!(delivered, Ok(Some(TrackData::Datagram(_)))),
            "{delivered:?}"
        );
        assert_eq!(
            repeated.unwrap_err(),
            MalformedTrackError::ConflictingDuplicate {
                location: first.location
            }
        );
    }

    #[tokio::test]
    async fn a_datagram_repeated_with_another_priority_is_a_malformed_track() {
        assert_datagram_copies(published_track("ledger-datagram-copies").await).await;
    }

    #[tokio::test]
    async fn a_draft18_datagram_repeated_with_another_priority_is_a_malformed_track() {
        assert_datagram_copies(
            published_track_over("ledger-datagram-copies-draft18", Version::Draft18).await,
        )
        .await;
    }

    async fn assert_fetched_copy_of_a_subscribed_object(track: PublishedTrack) {
        // Arrange
        let delivered = object_with_extensions();
        let mut receiver = data_receiver(&track.server, &track.accepted).await;
        within(send_subgroup_object(
            &track.client,
            &track.published,
            &delivered,
        ))
        .await;
        let mut stream = within(next_subgroup(&mut receiver)).await;
        within(read_subgroup_objects(&mut stream)).await;

        // Act
        let fetched = fetch_answered_with(
            &track,
            &Object {
                payload: Bytes::from_static(b"other"),
                ..delivered.clone()
            },
        )
        .await;

        // Assert
        assert!(
            matches!(&fetched, Err(StreamReceiveError::MalformedTrack(
                MalformedTrackError::ConflictingDuplicate { location }
            )) if *location == delivered.location),
            "{fetched:?}"
        );
    }

    #[tokio::test]
    async fn a_fetched_copy_of_a_subscribed_object_with_another_payload_is_a_malformed_track() {
        assert_fetched_copy_of_a_subscribed_object(published_track("ledger-fetch-copy").await)
            .await;
    }

    #[tokio::test]
    async fn a_draft18_fetched_copy_of_a_subscribed_object_with_another_payload_is_a_malformed_track()
     {
        assert_fetched_copy_of_a_subscribed_object(
            published_track_over("ledger-fetch-copy-draft18", Version::Draft18).await,
        )
        .await;
    }

    async fn receive_datagram(track: &PublishedTrack, live: &Object) -> DataReceiver {
        let mut receiver = data_receiver(&track.server, &track.accepted).await;
        track
            .client
            .publisher()
            .create_datagram(&track.published)
            .send_object(live)
            .await
            .unwrap();
        within(receiver.next()).await.unwrap();
        receiver
    }

    #[tokio::test]
    async fn a_draft14_fetched_copy_of_a_datagram_matches_it() {
        // Arrange: draft-14 FETCH sends it in the subgroup of its Object ID
        let track = published_track("ledger-fetched-datagram").await;
        let live = datagram();
        let _receiver = receive_datagram(&track, &live).await;

        // Act
        let fetched = fetch_answered_with(&track, &live).await;

        // Assert
        assert!(
            matches!(&fetched, Ok(Fetch::Object(object))
            if object.forwarding == ForwardingPreference::Subgroup {
                subgroup_id: live.location.object_id
            }),
            "{fetched:?}"
        );
    }

    #[tokio::test]
    async fn a_draft18_fetched_copy_of_a_datagram_is_compared_with_its_preference() {
        // Arrange
        let track = published_track_over("ledger-fetched-datagram-draft18", Version::Draft18).await;
        let live = datagram();
        let _receiver = receive_datagram(&track, &live).await;

        // Act
        let as_datagram = fetch_answered_with(&track, &live).await;
        let in_subgroup =
            fetch_answered_with(&track, &fetched_in(&live, live.location.object_id)).await;

        // Assert
        assert!(
            matches!(&as_datagram, Ok(Fetch::Object(object))
                if object.forwarding == ForwardingPreference::Datagram),
            "{as_datagram:?}"
        );
        assert!(
            matches!(&in_subgroup, Err(StreamReceiveError::MalformedTrack(
                MalformedTrackError::ConflictingDuplicate { location }
            )) if *location == live.location),
            "{in_subgroup:?}"
        );
    }

    mod properties {
        use std::collections::BTreeSet;

        use bytes::Bytes;
        use proptest::{collection::vec, prelude::*, sample::select};

        use super::super::{CopySource, ObjectLedger};
        use crate::{
            Version,
            object::{
                ExtensionHeaders, ForwardingPreference, Location, MalformedTrackError, Object,
                ObjectStatus,
            },
        };

        #[derive(Debug, Clone)]
        struct ReceivedCopy {
            object: Object,
            source: CopySource,
        }

        impl ReceivedCopy {
            fn preferences(&self) -> Vec<ForwardingPreference> {
                let mut preferences = vec![self.object.forwarding];
                if matches!(self.source, CopySource::Fetch(Version::Draft14))
                    && self.object.forwarding
                        == (ForwardingPreference::Subgroup {
                            subgroup_id: self.object.location.object_id,
                        })
                {
                    preferences.push(ForwardingPreference::Datagram);
                }
                preferences
            }

            fn conflicts_with(&self, other: &Self, version: Version) -> bool {
                let (status, other_status) = (self.object.status, other.object.status);
                let both_exist = status != ObjectStatus::DoesNotExist
                    && other_status != ObjectStatus::DoesNotExist;
                !self
                    .preferences()
                    .iter()
                    .any(|preference| other.preferences().contains(preference))
                    || self.object.publisher_priority != other.object.publisher_priority
                    || (both_exist
                        && (self.object.payload != other.object.payload
                            || (version == Version::Draft14 && status != other_status)))
            }
        }

        fn usually<T: Clone + std::fmt::Debug + 'static>(
            usual: T,
            other: T,
        ) -> impl Strategy<Value = T> {
            prop_oneof![6 => Just(usual), 1 => Just(other)]
        }

        fn copy(version: Version) -> impl Strategy<Value = ReceivedCopy> {
            let source = select(vec![
                CopySource::Subscription(version),
                CopySource::Fetch(version),
            ]);
            let status = select(vec![
                ObjectStatus::DoesNotExist,
                ObjectStatus::DoesNotExist,
                ObjectStatus::Normal,
                ObjectStatus::Normal,
                ObjectStatus::EndOfGroup,
                ObjectStatus::EndOfTrack,
            ]);
            (
                source,
                0..2u64,
                any::<bool>(),
                select(vec![0u64, 1, u64::MAX]),
                usually(7u8, 8),
                status,
                usually(Bytes::from_static(b"payload"), Bytes::from_static(b"other")),
            )
                .prop_map(
                    |(source, object_id, datagram, subgroup_id, priority, status, payload)| {
                        let forwarding =
                            if datagram && !matches!(source, CopySource::Fetch(Version::Draft14)) {
                                ForwardingPreference::Datagram
                            } else {
                                ForwardingPreference::Subgroup { subgroup_id }
                            };
                        let payload = if status == ObjectStatus::Normal {
                            payload
                        } else {
                            Bytes::new()
                        };
                        ReceivedCopy {
                            object: Object {
                                location: Location {
                                    group_id: 0,
                                    object_id,
                                },
                                forwarding,
                                publisher_priority: priority,
                                status,
                                extension_headers: ExtensionHeaders::default(),
                                payload,
                                ends_group: false,
                            },
                            source,
                        }
                    },
                )
        }

        fn arrivals() -> impl Strategy<Value = (Version, Vec<ReceivedCopy>, Vec<ReceivedCopy>)> {
            select(vec![Version::Draft14, Version::Draft18]).prop_flat_map(|version| {
                vec(copy(version), 1..16).prop_flat_map(move |copies| {
                    (
                        Just(version),
                        Just(copies.clone()),
                        Just(copies).prop_shuffle(),
                    )
                })
            })
        }

        fn malformed_in_model(copies: &[ReceivedCopy], version: Version) -> BTreeSet<Location> {
            copies
                .iter()
                .enumerate()
                .filter(|(index, copy)| {
                    copies[index + 1..].iter().any(|other| {
                        other.object.location == copy.object.location
                            && copy.conflicts_with(other, version)
                    })
                })
                .map(|(_, copy)| copy.object.location)
                .collect()
        }

        fn rejected_in_model(copies: &[ReceivedCopy], version: Version) -> Vec<bool> {
            let mut accepted: Vec<&ReceivedCopy> = Vec::new();
            copies
                .iter()
                .map(|copy| {
                    let rejected = accepted.iter().any(|earlier| {
                        earlier.object.location == copy.object.location
                            && earlier.conflicts_with(copy, version)
                    });
                    if !rejected {
                        accepted.push(copy);
                    }
                    rejected
                })
                .collect()
        }

        fn rejected_by_ledger(copies: &[ReceivedCopy]) -> Vec<bool> {
            let ledger = ObjectLedger::new();
            copies
                .iter()
                .map(|copy| match ledger.check(&copy.object, copy.source) {
                    Ok(()) => false,
                    Err(MalformedTrackError::ConflictingDuplicate { location }) => {
                        assert_eq!(location, copy.object.location);
                        true
                    }
                    Err(error) => panic!("{error:?}"),
                })
                .collect()
        }

        fn rejected_locations(copies: &[ReceivedCopy], rejected: &[bool]) -> BTreeSet<Location> {
            copies
                .iter()
                .zip(rejected)
                .filter(|(_, rejected)| **rejected)
                .map(|(copy, _)| copy.object.location)
                .collect()
        }

        proptest! {
            #[test]
            fn a_copy_is_rejected_when_it_conflicts_with_any_accepted_copy(
                (version, copies, shuffled) in arrivals()
            ) {
                // Arrange
                let malformed = malformed_in_model(&copies, version);

                // Act
                let in_order = rejected_by_ledger(&copies);
                let reordered = rejected_by_ledger(&shuffled);

                // Assert: an object is malformed when any two of its copies
                // conflict, whichever arrived first
                prop_assert_eq!(&in_order, &rejected_in_model(&copies, version));
                prop_assert_eq!(&reordered, &rejected_in_model(&shuffled, version));
                prop_assert_eq!(rejected_locations(&copies, &in_order), malformed.clone());
                prop_assert_eq!(rejected_locations(&shuffled, &reordered), malformed);
            }
        }
    }
}
