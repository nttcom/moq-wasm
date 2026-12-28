use bytes::{Buf, Bytes};
use moqt::object::{ExtensionHeaders, KeyValuePair, VariantType};
use moqt::wire::draft18;
use moqt::{TrackName, TrackNamespace};

use super::super::{
    FullTrackName, MAX_ENCRYPTED_PROPERTIES_LENGTH, PlainObject, key_id as parse_key_id,
    partition_loc_headers,
};
use super::{
    base_key, keys_for, metadata, plaintext_with_inner, seal_plaintext_with_immutable, track,
};
use crate::cipher::{self, TrackMaterial, protect, unprotect};
use crate::error::{ProtectError, UnprotectError};
use crate::keys::KeyId;

#[test]
fn full_track_name_rejects_invalid_names() {
    // Arrange
    let empty_field = (
        TrackNamespace::from(["example.com", ""]),
        TrackName::from("video"),
    );
    let oversized = (
        TrackNamespace::from(["example.com"]),
        TrackName::from(vec![b't'; 4097]),
    );

    // Act / Assert
    assert!(FullTrackName::new(empty_field.0, empty_field.1).is_err());
    assert!(FullTrackName::new(oversized.0, oversized.1).is_err());
}

#[test]
fn partition_loc_headers_splits_loc_properties() {
    // Arrange
    let headers = ExtensionHeaders::new(vec![
        KeyValuePair {
            key: 0x10,
            value: VariantType::Even(123),
        },
        KeyValuePair {
            key: 0x0C,
            value: VariantType::Even(42),
        },
        KeyValuePair {
            key: 0x3C,
            value: VariantType::Even(7),
        },
        KeyValuePair {
            key: 0x0D,
            value: VariantType::Odd(Bytes::from_static(b"cfg")),
        },
        KeyValuePair {
            key: 0x08,
            value: VariantType::Even(1000),
        },
    ]);

    // Act
    let partitioned = partition_loc_headers(headers);

    // Assert
    assert_eq!(
        partitioned.mutable.key_value_pairs,
        vec![KeyValuePair {
            key: 0x3C,
            value: VariantType::Even(7),
        }]
    );
    assert_eq!(partitioned.immutable.len(), 2);
    assert_eq!(partitioned.immutable[0].key, 0x10);
    assert_eq!(partitioned.immutable[1].key, 0x08);
    assert_eq!(partitioned.encrypted.len(), 2);
    assert_eq!(partitioned.encrypted[0].key, 0x0C);
    assert_eq!(partitioned.encrypted[1].key, 0x0D);
}

#[test]
fn key_id_parses_present_key_id_and_rejects_missing_or_malformed() {
    // Arrange
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let protected = protect(
        &track,
        key_id,
        &base_key,
        metadata(42, 1, 128),
        &PlainObject::plain(Bytes::from_static(b"data")),
    )
    .unwrap();
    let without_key_id = ExtensionHeaders::new(vec![KeyValuePair {
        key: 0x0B,
        value: VariantType::Odd(
            draft18::encode_properties(&[KeyValuePair {
                key: 0x08,
                value: VariantType::Even(1000),
            }])
            .unwrap(),
        ),
    }]);
    let malformed = ExtensionHeaders::new(vec![KeyValuePair {
        key: 0x0B,
        value: VariantType::Odd(Bytes::from_static(&[0x02])),
    }]);
    let even_value = ExtensionHeaders::new(vec![KeyValuePair {
        key: 0x0B,
        value: VariantType::Even(0),
    }]);

    // Act
    let present = parse_key_id(&protected.extension_headers);
    let missing = parse_key_id(&without_key_id);
    let malformed_decode = parse_key_id(&malformed);
    let non_odd_block = parse_key_id(&even_value);
    let absent_block = parse_key_id(&ExtensionHeaders::default());

    // Assert
    assert_eq!(present, Ok(KeyId::new(7)));
    assert_eq!(missing, Err(UnprotectError::MissingKeyId));
    assert_eq!(
        malformed_decode,
        Err(UnprotectError::MalformedImmutableProperties)
    );
    assert_eq!(
        non_odd_block,
        Err(UnprotectError::MalformedImmutableProperties)
    );
    assert_eq!(absent_block, Err(UnprotectError::MissingKeyId));
}

#[test]
fn protect_places_loc_properties_per_wire_format() {
    // Arrange
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let metadata = metadata(42, 1, 128);
    let headers = ExtensionHeaders::new(vec![
        KeyValuePair {
            key: 0x10,
            value: VariantType::Even(123),
        },
        KeyValuePair {
            key: 0x3C,
            value: VariantType::Even(7),
        },
        KeyValuePair {
            key: 0x0C,
            value: VariantType::Even(42),
        },
        KeyValuePair {
            key: 0x0D,
            value: VariantType::Odd(Bytes::from_static(b"cfg")),
        },
        KeyValuePair {
            key: 0x08,
            value: VariantType::Even(1000),
        },
    ]);
    let plain = PlainObject::from_loc(headers, Bytes::from_static(b"payload"));

    // Act
    let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();

    // Assert: only mutable 0x3C and one 0x0B are top-level
    let top_level = &protected.extension_headers.key_value_pairs;
    assert_eq!(top_level.len(), 2);
    assert_eq!(top_level[0].key, 0x3C);
    assert_eq!(top_level[1].key, 0x0B);
    let VariantType::Odd(immutable_bytes) = &top_level[1].value else {
        panic!("0x0B must carry Odd bytes");
    };
    let immutable_properties = draft18::decode_properties(immutable_bytes.clone()).unwrap();
    assert_eq!(
        immutable_properties,
        vec![
            KeyValuePair {
                key: 0x02,
                value: VariantType::Even(7),
            },
            KeyValuePair {
                key: 0x08,
                value: VariantType::Even(1000),
            },
            KeyValuePair {
                key: 0x10,
                value: VariantType::Even(123),
            },
        ]
    );

    // Assert: plaintext is vi64(payload_len) || payload || 0x0A list
    let material = TrackMaterial::derive(&track, key_id, &base_key);
    let aad = cipher::build_aad(42, 1, 128, immutable_bytes);
    let nonce = material.nonce(42, 1);
    let mut plaintext = material.open(&nonce, &aad, &protected.payload).unwrap();
    let payload_len = draft18::get_vi64(&mut plaintext).unwrap();
    assert_eq!(payload_len, 7);
    let payload = plaintext.copy_to_bytes(payload_len as usize);
    assert_eq!(payload.as_ref(), b"payload");
    let property_type = draft18::get_vi64(&mut plaintext).unwrap();
    assert_eq!(property_type, 0x0A);
    let inner_len = draft18::get_vi64(&mut plaintext).unwrap();
    let inner = plaintext.copy_to_bytes(inner_len as usize);
    assert!(!plaintext.has_remaining());
    assert_eq!(
        draft18::decode_properties(inner).unwrap(),
        vec![
            KeyValuePair {
                key: 0x0C,
                value: VariantType::Even(42),
            },
            KeyValuePair {
                key: 0x0D,
                value: VariantType::Odd(Bytes::from_static(b"cfg")),
            },
        ]
    );

    // Act / Assert: unprotect restores the partitions
    let keys = keys_for(key_id, &base_key);
    let unprotected = unprotect(&track, &keys, metadata, &protected).unwrap();
    assert_eq!(unprotected.key_id, key_id);
    assert_eq!(unprotected.payload, Bytes::from_static(b"payload"));
    assert_eq!(
        unprotected.mutable_headers.key_value_pairs,
        vec![KeyValuePair {
            key: 0x3C,
            value: VariantType::Even(7),
        }]
    );
    assert_eq!(
        unprotected.immutable_properties,
        vec![
            KeyValuePair {
                key: 0x08,
                value: VariantType::Even(1000),
            },
            KeyValuePair {
                key: 0x10,
                value: VariantType::Even(123),
            },
        ]
    );
    assert_eq!(
        unprotected.encrypted_properties,
        vec![
            KeyValuePair {
                key: 0x0C,
                value: VariantType::Even(42),
            },
            KeyValuePair {
                key: 0x0D,
                value: VariantType::Odd(Bytes::from_static(b"cfg")),
            },
        ]
    );
}

#[test]
fn unprotect_skips_trailing_padding_with_two_byte_length() {
    // Arrange: 0x0C Audio Level 5, then 0x32 Padding of length 3 with non-zero contents
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let metadata = metadata(42, 1, 128);
    let inner = [0x0C, 0x05, 0x26, 0x00, 0x03, 0xAA, 0xBB, 0xCC];
    let protected = seal_plaintext_with_immutable(
        &track,
        key_id,
        &base_key,
        metadata,
        plaintext_with_inner(b"abc", &inner),
    );
    let keys = keys_for(key_id, &base_key);

    // Act
    let unprotected = unprotect(&track, &keys, metadata, &protected).unwrap();

    // Assert
    assert_eq!(unprotected.payload, Bytes::from_static(b"abc"));
    assert_eq!(
        unprotected.encrypted_properties,
        vec![KeyValuePair {
            key: 0x0C,
            value: VariantType::Even(5),
        }]
    );
}

#[test]
fn unprotect_rejects_malformed_plaintext() {
    // Arrange
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let metadata = metadata(42, 1, 128);
    let keys = keys_for(key_id, &base_key);

    let mut trailing_after_list = plaintext_with_inner(b"abc", &[0x0C, 0x05]).to_vec();
    trailing_after_list.push(0x00);
    let mut trailing_after_padding = plaintext_with_inner(
        b"abc",
        &[0x0C, 0x05, 0x26, 0x00, 0x03, 0xAA, 0xBB, 0xCC, 0x00],
    )
    .to_vec();
    trailing_after_padding.push(0x00);
    let malformed_plaintexts = [
        Bytes::from_static(&[0x05, b'a']),
        Bytes::from_static(&[0x01, b'a', 0x09, 0x00]),
        Bytes::from_static(&[0x00, 0x0A, 0x05, 0xAA]),
        plaintext_with_inner(b"abc", &[0x0D, 0x05, 0xAA]),
        Bytes::from(trailing_after_list),
        Bytes::from(trailing_after_padding),
        plaintext_with_inner(b"abc", &[0x32, 0x00, 0x05, 0xAA, 0xBB]),
    ];

    // Act / Assert
    for plaintext in malformed_plaintexts {
        let protected =
            seal_plaintext_with_immutable(&track, key_id, &base_key, metadata, plaintext);
        let error = unprotect(&track, &keys, metadata, &protected).unwrap_err();
        assert_eq!(error, UnprotectError::MalformedPlaintext);
    }
}

#[test]
fn unprotect_refuses_an_encrypted_properties_list_over_the_limit() {
    // Arrange: 0x0C Audio Level 5 repeated, 2 bytes each
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let metadata = metadata(42, 1, 128);
    let keys = keys_for(key_id, &base_key);
    let sealed = |length: usize| {
        let mut inner = [0x00, 0x05].repeat(length / 2);
        inner[0] = 0x0C;
        let plaintext = plaintext_with_inner(b"abc", &inner);
        seal_plaintext_with_immutable(&track, key_id, &base_key, metadata, plaintext)
    };

    // Act
    let longest = unprotect(
        &track,
        &keys,
        metadata,
        &sealed(MAX_ENCRYPTED_PROPERTIES_LENGTH),
    );
    let too_long = unprotect(
        &track,
        &keys,
        metadata,
        &sealed(MAX_ENCRYPTED_PROPERTIES_LENGTH + 2),
    );

    // Assert
    assert_eq!(
        longest.unwrap().encrypted_properties.len(),
        MAX_ENCRYPTED_PROPERTIES_LENGTH / 2
    );
    assert_eq!(too_long.unwrap_err(), UnprotectError::MalformedPlaintext);
}

#[test]
fn protect_refuses_an_encrypted_properties_list_over_the_limit() {
    // Arrange
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let video_configs = |last: usize| PlainObject {
        encrypted_properties: [usize::from(u16::MAX), last]
            .map(|length| KeyValuePair {
                key: 0x0D,
                value: VariantType::Odd(Bytes::from(vec![0; length])),
            })
            .to_vec(),
        ..PlainObject::plain(Bytes::from_static(b"abc"))
    };
    let protect = |plain| protect(&track, key_id, &base_key, metadata(42, 1, 128), &plain);

    // Act / Assert
    assert!(protect(video_configs(65_000)).is_ok());
    assert!(matches!(
        protect(video_configs(usize::from(u16::MAX))),
        Err(ProtectError::InvalidProperty { key: 0x0A, .. })
    ));
}

#[test]
fn encrypted_properties_list_is_omitted_when_empty() {
    // Arrange
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let metadata = metadata(42, 1, 128);
    let plain = PlainObject::plain(Bytes::from_static(b"hi"));

    // Act
    let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
    let keys = keys_for(key_id, &base_key);
    let unprotected = unprotect(&track, &keys, metadata, &protected).unwrap();

    // Assert: vi64(2) || "hi" + 16-byte tag, with no 0x0A list
    assert_eq!(protected.payload.len(), 3 + 16);
    assert_eq!(unprotected.payload, Bytes::from_static(b"hi"));
    assert!(unprotected.encrypted_properties.is_empty());
    assert!(unprotected.immutable_properties.is_empty());
}

#[test]
fn unprotected_object_flattens_headers_without_key_id() {
    // Arrange
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let metadata = metadata(42, 1, 128);
    let headers = ExtensionHeaders::new(vec![
        KeyValuePair {
            key: 0x3C,
            value: VariantType::Even(7),
        },
        KeyValuePair {
            key: 0x10,
            value: VariantType::Even(123),
        },
        KeyValuePair {
            key: 0x0C,
            value: VariantType::Even(42),
        },
    ]);
    let plain = PlainObject::from_loc(headers, Bytes::from_static(b"payload"));
    let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
    let keys = keys_for(key_id, &base_key);
    let unprotected = unprotect(&track, &keys, metadata, &protected).unwrap();

    // Act
    let (flat_headers, payload) = unprotected.into_flat_extension_headers();

    // Assert
    assert_eq!(payload, Bytes::from_static(b"payload"));
    assert_eq!(
        flat_headers.key_value_pairs,
        vec![
            KeyValuePair {
                key: 0x3C,
                value: VariantType::Even(7),
            },
            KeyValuePair {
                key: 0x10,
                value: VariantType::Even(123),
            },
            KeyValuePair {
                key: 0x0C,
                value: VariantType::Even(42),
            },
        ]
    );
}

#[test]
fn protected_mutable_headers_cannot_override_authenticated_or_decrypted_values() {
    // Arrange
    let track = track();
    let key_id = KeyId::new(7);
    let base_key = base_key(9);
    let metadata = metadata(42, 1, 128);
    let headers = ExtensionHeaders::new(vec![
        KeyValuePair {
            key: 0x3C,
            value: VariantType::Even(7),
        },
        KeyValuePair {
            key: 0x10,
            value: VariantType::Even(123),
        },
        KeyValuePair {
            key: 0x0C,
            value: VariantType::Even(42),
        },
    ]);
    let plain = PlainObject::from_loc(headers, Bytes::from_static(b"payload"));
    let mut protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
    protected.extension_headers.key_value_pairs.insert(
        0,
        KeyValuePair {
            key: 0x0C,
            value: VariantType::Even(77),
        },
    );
    protected.extension_headers.key_value_pairs.insert(
        0,
        KeyValuePair {
            key: 0x10,
            value: VariantType::Even(999),
        },
    );
    let keys = keys_for(key_id, &base_key);

    // Act
    let unprotected = unprotect(&track, &keys, metadata, &protected).unwrap();
    let (flat_headers, payload) = unprotected.clone().into_flat_extension_headers();

    // Assert: injected mutable values are dropped before and during flattening
    assert_eq!(
        unprotected.mutable_headers.key_value_pairs,
        vec![KeyValuePair {
            key: 0x3C,
            value: VariantType::Even(7),
        }]
    );
    assert_eq!(payload, Bytes::from_static(b"payload"));
    assert_eq!(
        flat_headers.key_value_pairs,
        vec![
            KeyValuePair {
                key: 0x3C,
                value: VariantType::Even(7),
            },
            KeyValuePair {
                key: 0x10,
                value: VariantType::Even(123),
            },
            KeyValuePair {
                key: 0x0C,
                value: VariantType::Even(42),
            },
        ]
    );
}
