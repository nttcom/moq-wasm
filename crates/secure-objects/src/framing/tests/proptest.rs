use bytes::Bytes;
use moqt::object::{ExtensionHeaders, KeyValuePair, Location, VariantType};
use moqt::{TrackName, TrackNamespace};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

use super::super::{
    FullTrackName, ObjectMetadata, PROTECTED_PROPERTY_KEYS, PlainObject, ProtectedObject,
    key_id as parse_key_id, partition_loc_headers,
};
use super::{keys_for, metadata};
use crate::cipher::{protect, unprotect};
use crate::error::{ProtectError, UnprotectError};
use crate::keys::{KeyId, NamespaceKeySet, TrackBaseKey};

fn name_field() -> impl Strategy<Value = Bytes> {
    prop_oneof![
        Just(Bytes::from_static(b"a")),
        Just(Bytes::from_static(b"example.com")),
        vec(any::<u8>(), 1..=16).prop_map(Bytes::from),
    ]
}

fn track_namespace() -> impl Strategy<Value = TrackNamespace> {
    vec(name_field(), 0..=3).prop_map(TrackNamespace::from_fields)
}

fn non_empty_track_namespace() -> impl Strategy<Value = TrackNamespace> {
    vec(name_field(), 1..=3).prop_map(TrackNamespace::from_fields)
}

fn track_name() -> impl Strategy<Value = TrackName> {
    prop_oneof![
        Just(TrackName::from("")),
        Just(TrackName::from("video")),
        vec(any::<u8>(), 0..=16).prop_map(TrackName::from),
    ]
}

fn non_empty_track_name() -> impl Strategy<Value = TrackName> {
    vec(any::<u8>(), 1..=16).prop_map(TrackName::from)
}

fn full_track_name() -> impl Strategy<Value = FullTrackName> {
    (track_namespace(), track_name())
        .prop_map(|(namespace, track_name)| FullTrackName::new(namespace, track_name).unwrap())
}

fn tamper_track() -> impl Strategy<Value = FullTrackName> {
    (non_empty_track_namespace(), non_empty_track_name())
        .prop_map(|(namespace, track_name)| FullTrackName::new(namespace, track_name).unwrap())
}

fn key_id() -> impl Strategy<Value = KeyId> {
    prop_oneof![
        Just(KeyId::new(0)),
        Just(KeyId::new(1)),
        Just(KeyId::new(7)),
        Just(KeyId::new(u64::MAX)),
        any::<u64>().prop_map(KeyId::new),
    ]
}

fn track_base_key() -> impl Strategy<Value = TrackBaseKey> {
    vec(any::<u8>(), 16).prop_map(|bytes| {
        let mut key = [0u8; 16];
        key.copy_from_slice(&bytes);
        TrackBaseKey::Aes128GcmSha256_128(key)
    })
}

fn group_id() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0),
        Just(1),
        Just((1 << 62) - 1),
        Just(1 << 62),
        Just(u64::MAX),
        any::<u64>(),
    ]
}

fn valid_object_id() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0u64),
        Just(1u64),
        Just(u64::from(u32::MAX)),
        any::<u32>().prop_map(u64::from),
    ]
}

fn object_metadata() -> impl Strategy<Value = ObjectMetadata> {
    (group_id(), valid_object_id(), any::<u8>()).prop_map(
        |(group_id, object_id, publisher_priority)| ObjectMetadata {
            location: Location {
                group_id,
                object_id,
            },
            publisher_priority,
        },
    )
}

fn even_value() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0),
        Just(1),
        Just(127),
        Just(128),
        Just(16_383),
        Just(16_384),
        Just(u64::MAX),
        any::<u64>(),
    ]
}

fn odd_value() -> impl Strategy<Value = Bytes> {
    prop_oneof![
        Just(Bytes::new()),
        Just(Bytes::from_static(&[1])),
        Just(Bytes::from(vec![0xAA; 63])),
        Just(Bytes::from(vec![0xAA; 64])),
        vec(any::<u8>(), 0..=64).prop_map(Bytes::from),
    ]
}

fn mutable_even_key() -> impl Strategy<Value = u64> {
    select(vec![0x00u64, 0x04, 0x06, 0x0E, 0x14, 0x3C, 0x40, 0x100])
}

fn mutable_odd_key() -> impl Strategy<Value = u64> {
    select(vec![0x01u64, 0x03, 0x05, 0x0F, 0x11, 0x3D, 0x41, 0x101])
}

fn loc_header_pair() -> impl Strategy<Value = KeyValuePair> {
    prop_oneof![
        even_value().prop_map(|value| KeyValuePair {
            key: 0x08,
            value: VariantType::Even(value),
        }),
        even_value().prop_map(|value| KeyValuePair {
            key: 0x10,
            value: VariantType::Even(value),
        }),
        even_value().prop_map(|value| KeyValuePair {
            key: 0x0C,
            value: VariantType::Even(value),
        }),
        odd_value().prop_map(|value| KeyValuePair {
            key: 0x0D,
            value: VariantType::Odd(value),
        }),
        (mutable_even_key(), even_value()).prop_map(|(key, value)| KeyValuePair {
            key,
            value: VariantType::Even(value),
        }),
        (mutable_odd_key(), odd_value()).prop_map(|(key, value)| KeyValuePair {
            key,
            value: VariantType::Odd(value),
        }),
    ]
}

fn loc_headers() -> impl Strategy<Value = ExtensionHeaders> {
    vec(loc_header_pair(), 0..=12).prop_map(ExtensionHeaders::new)
}

fn protected_key_pair() -> impl Strategy<Value = KeyValuePair> {
    let even_keys: Vec<u64> = PROTECTED_PROPERTY_KEYS
        .iter()
        .copied()
        .filter(|key| key.is_multiple_of(2))
        .collect();
    let odd_keys: Vec<u64> = PROTECTED_PROPERTY_KEYS
        .iter()
        .copied()
        .filter(|key| !key.is_multiple_of(2))
        .collect();
    prop_oneof![
        (select(even_keys), even_value()).prop_map(|(key, value)| KeyValuePair {
            key,
            value: VariantType::Even(value),
        }),
        (select(odd_keys), odd_value()).prop_map(|(key, value)| KeyValuePair {
            key,
            value: VariantType::Odd(value),
        }),
    ]
}

fn payload_len() -> impl Strategy<Value = usize> {
    prop_oneof![
        Just(0),
        Just(1),
        Just(15),
        Just(16),
        Just(17),
        Just(63),
        Just(64),
        Just(127),
        Just(128),
        Just(8191),
        Just(8192),
        Just(16_383),
        Just(16_384),
        0..=256usize,
    ]
}

fn payload() -> impl Strategy<Value = Bytes> {
    payload_len().prop_flat_map(|len| vec(any::<u8>(), len).prop_map(Bytes::from))
}

#[derive(Debug, Clone, Copy)]
enum TamperTarget {
    Ciphertext,
    Immutable,
    Priority,
    GroupId,
    ObjectId,
    Namespace,
    TrackName,
}

fn tamper_target() -> impl Strategy<Value = TamperTarget> {
    prop_oneof![
        Just(TamperTarget::Ciphertext),
        Just(TamperTarget::Immutable),
        Just(TamperTarget::Priority),
        Just(TamperTarget::GroupId),
        Just(TamperTarget::ObjectId),
        Just(TamperTarget::Namespace),
        Just(TamperTarget::TrackName),
    ]
}

proptest! {
    #[test]
    fn protect_unprotect_round_trips(
        track in full_track_name(),
        key_id in key_id(),
        base_key in track_base_key(),
        metadata in object_metadata(),
        headers in loc_headers(),
        payload in payload(),
    ) {
        // Arrange
        let plain = PlainObject::from_loc(headers.clone(), payload.clone());
        let keys = keys_for(key_id, &base_key);
        let expected = partition_loc_headers(headers);
        let mut expected_immutable = expected.immutable.clone();
        expected_immutable.sort_by_key(|pair| pair.key);
        let mut expected_encrypted = expected.encrypted.clone();
        expected_encrypted.sort_by_key(|pair| pair.key);

        // Act
        let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
        let unprotected = unprotect(&track, &keys, metadata, &protected).unwrap();

        // Assert
        prop_assert!(parse_key_id(&protected.extension_headers).is_ok());
        prop_assert_eq!(unprotected.key_id, key_id);
        prop_assert_eq!(&unprotected.payload, &payload);
        prop_assert_eq!(&unprotected.mutable_headers, &expected.mutable);
        prop_assert_eq!(&unprotected.immutable_properties, &expected_immutable);
        prop_assert_eq!(&unprotected.encrypted_properties, &expected_encrypted);
        let (flat_headers, flat_payload) = unprotected.into_flat_extension_headers();
        prop_assert_eq!(flat_payload, payload);
        let mut expected_flat = expected.mutable.key_value_pairs;
        expected_flat.extend(expected_immutable);
        expected_flat.extend(expected_encrypted);
        prop_assert_eq!(flat_headers.key_value_pairs, expected_flat);
    }

    #[test]
    fn injected_protected_mutable_headers_do_not_change_flattened_headers(
        track in full_track_name(),
        key_id in key_id(),
        base_key in track_base_key(),
        metadata in object_metadata(),
        headers in loc_headers(),
        payload in payload(),
        injected in protected_key_pair(),
    ) {
        // Arrange
        let plain = PlainObject::from_loc(headers, payload);
        let keys = keys_for(key_id, &base_key);
        let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
        let unprotected = unprotect(&track, &keys, metadata, &protected).unwrap();
        let (baseline_headers, baseline_payload) =
            unprotected.clone().into_flat_extension_headers();

        // Act
        let mut injected_object = unprotected;
        injected_object
            .mutable_headers
            .key_value_pairs
            .insert(0, injected);
        let (flat_headers, flat_payload) = injected_object.into_flat_extension_headers();

        // Assert
        prop_assert_eq!(flat_payload, baseline_payload);
        prop_assert_eq!(
            flat_headers.key_value_pairs,
            baseline_headers.key_value_pairs
        );
    }

    #[test]
    fn out_of_range_object_id_fails_before_crypto(
        track in full_track_name(),
        key_id in key_id(),
        base_key in track_base_key(),
        group_id in group_id(),
        object_id in (u64::from(u32::MAX) + 1)..=u64::MAX,
    ) {
        // Arrange
        let metadata = metadata(group_id, object_id, 0);
        let plain = PlainObject::plain(Bytes::from_static(b"data"));
        let keys = NamespaceKeySet::new(key_id, base_key.clone());

        // Act
        let protect_error = protect(&track, key_id, &base_key, metadata, &plain).unwrap_err();
        let protected = ProtectedObject {
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::new(),
        };
        let unprotect_error = unprotect(&track, &keys, metadata, &protected).unwrap_err();

        // Assert
        let protect_out_of_range = matches!(
            protect_error,
            ProtectError::ObjectIdOutOfRange { object_id: found } if found == object_id
        );
        let unprotect_out_of_range = matches!(
            unprotect_error,
            UnprotectError::ObjectIdOutOfRange { object_id: found } if found == object_id
        );
        prop_assert!(protect_out_of_range);
        prop_assert!(unprotect_out_of_range);
    }

    #[test]
    fn single_bit_tampering_is_rejected(
        track in tamper_track(),
        key_id in key_id(),
        base_key in track_base_key(),
        metadata in object_metadata(),
        headers in loc_headers(),
        payload in payload(),
        target in tamper_target(),
        selector in any::<u64>(),
        bit in 0u8..8,
    ) {
        // Arrange
        let plain = PlainObject::from_loc(headers, payload);
        let keys = keys_for(key_id, &base_key);
        let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
        prop_assert!(unprotect(&track, &keys, metadata, &protected).is_ok());

        // Act
        let (tampered_track, tampered_metadata, tampered_protected) = match target {
            TamperTarget::Ciphertext => {
                let mut bytes = protected.payload.to_vec();
                let index = (selector as usize) % bytes.len();
                bytes[index] ^= 1 << bit;
                let tampered = ProtectedObject {
                    extension_headers: protected.extension_headers.clone(),
                    payload: Bytes::from(bytes),
                };
                (track, metadata, tampered)
            }
            TamperTarget::Immutable => {
                let mut headers = protected.extension_headers.clone();
                let block = headers
                    .key_value_pairs
                    .iter_mut()
                    .find(|pair| pair.key == 0x0B)
                    .unwrap();
                let VariantType::Odd(bytes) = &block.value else {
                    panic!("0x0B must carry Odd bytes");
                };
                let mut bytes = bytes.to_vec();
                let index = (selector as usize) % bytes.len();
                bytes[index] ^= 1 << bit;
                block.value = VariantType::Odd(Bytes::from(bytes));
                let tampered = ProtectedObject {
                    extension_headers: headers,
                    payload: protected.payload.clone(),
                };
                (track, metadata, tampered)
            }
            TamperTarget::Priority => {
                let mut tampered_metadata = metadata;
                tampered_metadata.publisher_priority ^= 1 << bit;
                (track, tampered_metadata, protected)
            }
            TamperTarget::GroupId => {
                let mut tampered_metadata = metadata;
                tampered_metadata.location.group_id ^= 1u64 << (selector % 64);
                (track, tampered_metadata, protected)
            }
            TamperTarget::ObjectId => {
                let mut tampered_metadata = metadata;
                tampered_metadata.location.object_id ^= 1u64 << (selector % 64);
                (track, tampered_metadata, protected)
            }
            TamperTarget::Namespace => {
                let mut fields = track.namespace().fields().to_vec();
                let field_index = (selector as usize) % fields.len();
                let mut bytes = fields[field_index].to_vec();
                let byte_index = ((selector >> 32) as usize) % bytes.len();
                bytes[byte_index] ^= 1 << bit;
                fields[field_index] = Bytes::from(bytes);
                let tampered_track = FullTrackName::new(
                    TrackNamespace::from_fields(fields),
                    track.track_name().clone(),
                )
                .unwrap();
                (tampered_track, metadata, protected)
            }
            TamperTarget::TrackName => {
                let mut bytes = track.track_name().as_bytes().to_vec();
                let index = (selector as usize) % bytes.len();
                bytes[index] ^= 1 << bit;
                let tampered_track = FullTrackName::new(
                    track.namespace().clone(),
                    TrackName::from(bytes),
                )
                .unwrap();
                (tampered_track, metadata, protected)
            }
        };
        let result = unprotect(&tampered_track, &keys, tampered_metadata, &tampered_protected);

        // Assert
        prop_assert!(result.is_err(), "tamper target {target:?} was accepted");
    }
}
