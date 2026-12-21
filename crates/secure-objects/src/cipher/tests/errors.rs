use std::sync::Arc;

use bytes::Bytes;
use moqt::object::{ExtensionHeaders, KeyValuePair, VariantType};

use super::super::{DerivedTrackKey, protect, unprotect};
use super::{keys_for, metadata, vector_base_key, vector_track};
use crate::error::{ProtectError, UnprotectError};
use crate::framing::{PlainObject, ProtectedObject};
use crate::keys::{KeyId, KeyUsage};

#[test]
fn protect_rejects_out_of_range_object_id() {
    // Arrange
    let track = vector_track();
    let key_id = KeyId::new(7);
    let base_key = vector_base_key();
    let metadata = metadata(42, u64::from(u32::MAX) + 1, 128);
    let plain = PlainObject::plain(Bytes::from_static(b"data"));

    // Act
    let error = protect(&track, key_id, &base_key, metadata, &plain).unwrap_err();

    // Assert
    assert!(matches!(
        error,
        ProtectError::ObjectIdOutOfRange { object_id } if object_id == u64::from(u32::MAX) + 1
    ));
}

#[test]
fn protect_rejects_invalid_property() {
    // Arrange
    let track = vector_track();
    let key_id = KeyId::new(7);
    let base_key = vector_base_key();
    let plain = PlainObject {
        mutable_headers: ExtensionHeaders::default(),
        immutable_properties: vec![KeyValuePair {
            key: 0x02,
            value: VariantType::Even(7),
        }],
        encrypted_properties: Vec::new(),
        payload: Bytes::from_static(b"data"),
    };

    // Act
    let error = protect(&track, key_id, &base_key, metadata(42, 1, 128), &plain).unwrap_err();

    // Assert
    assert!(matches!(
        error,
        ProtectError::InvalidProperty { key: 0x02, .. }
    ));
}

#[test]
fn no_send_key_error_reports_missing_send_key() {
    // Arrange
    let error = ProtectError::NoSendKey;

    // Act / Assert
    assert_eq!(error.to_string(), "no active send key configured");
}

#[test]
fn encrypt_failed_error_reports_aead_failure() {
    // Arrange
    let error = ProtectError::EncryptFailed;

    // Act / Assert
    assert_eq!(error.to_string(), "AEAD encryption failed");
}

#[test]
fn unprotect_rejects_out_of_range_object_id_before_parsing() {
    // Arrange
    let track = vector_track();
    let keys = keys_for(KeyId::new(7), &vector_base_key());
    let metadata = metadata(42, u64::from(u32::MAX) + 1, 128);
    let protected = ProtectedObject {
        extension_headers: ExtensionHeaders::default(),
        payload: Bytes::new(),
    };

    // Act
    let error = unprotect(&track, &keys, metadata, &protected).unwrap_err();

    // Assert
    assert!(matches!(
        error,
        UnprotectError::ObjectIdOutOfRange { object_id } if object_id == u64::from(u32::MAX) + 1
    ));
}

#[test]
fn unprotect_requires_key_id_property() {
    // Arrange
    let track = vector_track();
    let keys = keys_for(KeyId::new(7), &vector_base_key());
    let metadata = metadata(42, 1, 128);
    let protected = ProtectedObject {
        extension_headers: ExtensionHeaders::default(),
        payload: Bytes::from_static(b"ciphertext"),
    };

    // Act
    let error = unprotect(&track, &keys, metadata, &protected).unwrap_err();

    // Assert
    assert_eq!(error, UnprotectError::MissingKeyId);
}

#[test]
fn unprotect_rejects_malformed_immutable_properties() {
    // Arrange
    let track = vector_track();
    let keys = keys_for(KeyId::new(7), &vector_base_key());
    let metadata = metadata(42, 1, 128);
    let protected = ProtectedObject {
        extension_headers: ExtensionHeaders::new(vec![KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(Bytes::from_static(&[0x02])),
        }]),
        payload: Bytes::from_static(b"ciphertext"),
    };

    // Act
    let error = unprotect(&track, &keys, metadata, &protected).unwrap_err();

    // Assert
    assert_eq!(error, UnprotectError::MalformedImmutableProperties);
}

#[test]
fn unprotect_rejects_unknown_key_id() {
    // Arrange
    let track = vector_track();
    let key_id = KeyId::new(7);
    let base_key = vector_base_key();
    let metadata = metadata(42, 1, 128);
    let plain = PlainObject::plain(Bytes::from_static(b"data"));
    let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
    let keys = keys_for(KeyId::new(8), &base_key);

    // Act
    let error = unprotect(&track, &keys, metadata, &protected).unwrap_err();

    // Assert
    assert_eq!(error, UnprotectError::UnknownKeyId { key_id });
}

#[test]
fn unprotect_rejects_authentication_failure() {
    // Arrange
    let track = vector_track();
    let key_id = KeyId::new(7);
    let base_key = vector_base_key();
    let metadata = metadata(42, 1, 128);
    let plain = PlainObject::plain(Bytes::from_static(b"data"));
    let mut protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
    let mut ciphertext = protected.payload.to_vec();
    let last = ciphertext.len() - 1;
    ciphertext[last] ^= 0x01;
    protected.payload = Bytes::from(ciphertext);
    let keys = keys_for(key_id, &base_key);

    // Act
    let error = unprotect(&track, &keys, metadata, &protected).unwrap_err();

    // Assert
    assert_eq!(error, UnprotectError::AuthenticationFailed { key_id });
}

#[test]
fn derived_track_key_rejects_mismatched_key_id() {
    // Arrange
    let track = vector_track();
    let key_id = KeyId::new(7);
    let base_key = vector_base_key();
    let metadata = metadata(42, 1, 128);
    let plain = PlainObject::plain(Bytes::from_static(b"data"));
    let protected = protect(&track, key_id, &base_key, metadata, &plain).unwrap();
    let derived = DerivedTrackKey::new(&track, KeyId::new(8), &base_key, Arc::new(KeyUsage::new()));

    // Act
    let error = derived.unprotect(metadata, &protected).unwrap_err();

    // Assert
    assert_eq!(error, UnprotectError::UnknownKeyId { key_id });
}
