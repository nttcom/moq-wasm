use std::{
    collections::{HashMap, hash_map::Entry},
    hash::{BuildHasher, DefaultHasher, Hasher, RandomState},
};

use crate::modules::extensions::mutex::lock_ignoring_poison;
use crate::modules::moqt::{
    control_plane::control_messages::messages::parameters::location::Location,
    data_plane::{
        malformed_track_error::MalformedTrackError,
        object::canonical_object::{ForwardingPreference, Object},
    },
};

pub(crate) struct ObjectLedger {
    hasher: RandomState,
    objects: std::sync::Mutex<HashMap<Location, Recorded>>,
}

#[derive(Clone, Copy)]
struct Recorded {
    subgroup: u64,
    packed: u64,
}

const PAYLOAD_HASH: u64 = (1 << 51) - 1;
const PRIORITY_SHIFT: u32 = 51;
/// A flag, not a Subgroup ID: draft-18 §1.4.1 / §11.4.2 use all 64 bits.
const DATAGRAM: u64 = 1 << 62;

impl std::fmt::Debug for ObjectLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectLedger").finish_non_exhaustive()
    }
}

impl ObjectLedger {
    pub(crate) fn new() -> Self {
        Self {
            hasher: RandomState::new(),
            objects: std::sync::Mutex::default(),
        }
    }

    pub(crate) fn payload_hasher(&self) -> PayloadHasher {
        PayloadHasher(self.hasher.build_hasher())
    }

    pub(crate) fn check(&self, object: &Object) -> Result<(), MalformedTrackError> {
        let mut payload = self.payload_hasher();
        payload.update(&object.payload);
        self.check_hashed(object, payload)
    }

    pub(crate) fn check_hashed(
        &self,
        object: &Object,
        payload: PayloadHasher,
    ) -> Result<(), MalformedTrackError> {
        let received = Recorded::new(object, payload.0.finish());
        let mut objects = lock_ignoring_poison(&self.objects);
        match objects.entry(object.location) {
            Entry::Vacant(slot) => {
                slot.insert(received);
            }
            Entry::Occupied(mut recorded) => {
                let recorded = recorded.get_mut();
                if recorded.conflicts_with(received) {
                    return Err(MalformedTrackError::ConflictingDuplicate {
                        location: object.location,
                    });
                }
            }
        }
        Ok(())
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
    fn new(object: &Object, payload_hash: u64) -> Self {
        let mut packed = (payload_hash & PAYLOAD_HASH)
            | (u64::from(object.publisher_priority) << PRIORITY_SHIFT);
        let subgroup = match object.forwarding {
            ForwardingPreference::Subgroup { subgroup_id } => subgroup_id,
            ForwardingPreference::Datagram => {
                packed |= DATAGRAM;
                0
            }
        };
        Self { subgroup, packed }
    }

    fn priority(self) -> u8 {
        (self.packed >> PRIORITY_SHIFT) as u8
    }

    fn payload_hash(self) -> u64 {
        self.packed & PAYLOAD_HASH
    }

    fn datagram(self) -> bool {
        self.packed & DATAGRAM != 0
    }

    fn conflicts_with(self, other: Self) -> bool {
        self.forwarding_conflicts_with(other)
            || self.priority() != other.priority()
            || self.payload_hash() != other.payload_hash()
    }

    fn forwarding_conflicts_with(self, other: Self) -> bool {
        match (self.datagram(), other.datagram()) {
            (true, true) => false,
            (false, false) => self.subgroup != other.subgroup,
            _ => true,
        }
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use crate::object::StreamPriority;
    use bytes::Bytes;

    use super::{ObjectLedger, Recorded};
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

    fn check_both(first: &Object, second: &Object) -> Result<(), MalformedTrackError> {
        let ledger = ObjectLedger::new();
        ledger.check(first).unwrap();
        ledger.check(second)
    }

    #[test]
    fn a_payload_hashed_in_pieces_matches_the_whole_payload() {
        // Arrange
        let ledger = ObjectLedger::new();
        let object = object_with_extensions();
        ledger.check(&object).unwrap();
        let mut pieces = ledger.payload_hasher();
        let (first, rest) = object.payload.split_at(1);
        pieces.update(first);
        pieces.update(rest);

        // Act
        let result = ledger.check_hashed(&object, pieces);

        // Assert: the same object, however its payload arrived
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_ledger_entry_takes_32_bytes() {
        // Act
        let entry = std::mem::size_of::<(Location, Recorded)>();
        // Assert: with hashbrown's control byte and 7/8 load, about 38 B per object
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
        let subgroup_first = check_both(&in_subgroup, &datagram);
        let datagram_first = check_both(&datagram, &in_subgroup);

        // Assert: draft-18 §9.1, in both orders
        assert_eq!(subgroup_first, conflict(&in_subgroup));
        assert_eq!(datagram_first, conflict(&in_subgroup));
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
                    check_both(&first, &second),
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
            assert_eq!(check_both(&first, &copy), conflict(&first), "{copy:?}");
        }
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
    fn a_subgroup_copy_of_a_datagram_with_a_known_preference_is_a_conflict() {
        // Arrange: FETCH carries the preference
        let live = datagram();
        let ledger = ObjectLedger::new();
        ledger.check(&live).unwrap();
        // Act / Assert
        assert_eq!(
            ledger.check(&fetched_in(&live, live.location.object_id)),
            conflict(&live)
        );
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
    async fn a_draft23_copy_arriving_in_pieces_with_another_payload_is_a_malformed_track() {
        assert_copy_arriving_in_pieces(
            published_track_over("ledger-copy-in-pieces-draft23", Version::Draft23).await,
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
    async fn a_draft23_datagram_repeated_with_another_priority_is_a_malformed_track() {
        assert_datagram_copies(
            published_track_over("ledger-datagram-copies-draft23", Version::Draft23).await,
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
    async fn a_draft23_fetched_copy_of_a_subscribed_object_with_another_payload_is_a_malformed_track()
     {
        assert_fetched_copy_of_a_subscribed_object(
            published_track_over("ledger-fetch-copy-draft23", Version::Draft23).await,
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

        use super::super::ObjectLedger;
        use crate::object::{
            ExtensionHeaders, ForwardingPreference, Location, MalformedTrackError, Object,
            ObjectStatus,
        };

        fn conflicts(first: &Object, second: &Object) -> bool {
            first.forwarding != second.forwarding
                || first.publisher_priority != second.publisher_priority
                || first.payload != second.payload
        }

        fn usually<T: Clone + std::fmt::Debug + 'static>(
            usual: T,
            other: T,
        ) -> impl Strategy<Value = T> {
            prop_oneof![6 => Just(usual), 1 => Just(other)]
        }

        fn copy() -> impl Strategy<Value = Object> {
            let status = select(vec![
                ObjectStatus::Normal,
                ObjectStatus::Normal,
                ObjectStatus::EndOfGroup,
                ObjectStatus::EndOfTrack,
            ]);
            (
                0..2u64,
                any::<bool>(),
                select(vec![0u64, 1, u64::MAX]),
                usually(7u8, 8),
                status,
                usually(Bytes::from_static(b"payload"), Bytes::from_static(b"other")),
            )
                .prop_map(
                    |(object_id, datagram, subgroup_id, priority, status, payload)| {
                        let forwarding = if datagram {
                            ForwardingPreference::Datagram
                        } else {
                            ForwardingPreference::Subgroup { subgroup_id }
                        };
                        let payload = if status == ObjectStatus::Normal {
                            payload
                        } else {
                            Bytes::new()
                        };
                        Object {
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
                        }
                    },
                )
        }

        fn arrivals() -> impl Strategy<Value = (Vec<Object>, Vec<Object>)> {
            vec(copy(), 1..16)
                .prop_flat_map(|copies| (Just(copies.clone()), Just(copies).prop_shuffle()))
        }

        fn malformed_in_model(copies: &[Object]) -> BTreeSet<Location> {
            copies
                .iter()
                .enumerate()
                .filter(|(index, copy)| {
                    copies[index + 1..]
                        .iter()
                        .any(|other| other.location == copy.location && conflicts(copy, other))
                })
                .map(|(_, copy)| copy.location)
                .collect()
        }

        fn rejected_in_model(copies: &[Object]) -> Vec<bool> {
            let mut accepted: Vec<&Object> = Vec::new();
            copies
                .iter()
                .map(|copy| {
                    let rejected = accepted.iter().any(|earlier| {
                        earlier.location == copy.location && conflicts(earlier, copy)
                    });
                    if !rejected {
                        accepted.push(copy);
                    }
                    rejected
                })
                .collect()
        }

        fn rejected_by_ledger(copies: &[Object]) -> Vec<bool> {
            let ledger = ObjectLedger::new();
            copies
                .iter()
                .map(|copy| match ledger.check(copy) {
                    Ok(()) => false,
                    Err(MalformedTrackError::ConflictingDuplicate { location }) => {
                        assert_eq!(location, copy.location);
                        true
                    }
                    Err(error) => panic!("{error:?}"),
                })
                .collect()
        }

        fn rejected_locations(copies: &[Object], rejected: &[bool]) -> BTreeSet<Location> {
            copies
                .iter()
                .zip(rejected)
                .filter(|(_, rejected)| **rejected)
                .map(|(copy, _)| copy.location)
                .collect()
        }

        proptest! {
            #[test]
            fn a_copy_is_rejected_when_it_conflicts_with_any_accepted_copy(
                (copies, shuffled) in arrivals()
            ) {
                // Arrange
                let malformed = malformed_in_model(&copies);

                // Act
                let in_order = rejected_by_ledger(&copies);
                let reordered = rejected_by_ledger(&shuffled);

                // Assert: an object is malformed when any two of its copies
                // conflict, whichever arrived first
                prop_assert_eq!(&in_order, &rejected_in_model(&copies));
                prop_assert_eq!(&reordered, &rejected_in_model(&shuffled));
                prop_assert_eq!(rejected_locations(&copies, &in_order), malformed.clone());
                prop_assert_eq!(rejected_locations(&shuffled, &reordered), malformed);
            }
        }
    }
}
