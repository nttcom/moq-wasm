use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use moqt::{TrackName, TrackNamespace};

use super::super::DerivedTrackKey;
use super::{metadata, vector_base_key};
use crate::error::ProtectError;
use crate::framing::{FullTrackName, PlainObject};
use crate::keys::{CipherSuite, KeyId, KeyUsage};

#[test]
fn encrypted_blocks_and_derived_protect_bill_the_formula() {
    // Arrange
    let suite = CipherSuite::Aes128GcmSha256_128;
    assert_eq!(suite.encrypted_blocks(80), 7);
    assert_eq!(suite.encrypted_blocks(2 * 1024 * 1024), 131_074);
    let track =
        FullTrackName::new(TrackNamespace::from(["room"]), TrackName::from("audio")).unwrap();
    let key_id = KeyId::new(1);
    let base_key = vector_base_key();
    let usage = Arc::new(KeyUsage::new());
    let derived = DerivedTrackKey::new(&track, key_id, &base_key, usage.clone());

    // Act: 80-byte payload encodes as 1-byte vi64 length + payload
    derived
        .protect(
            metadata(1, 0, 0),
            &PlainObject::plain(Bytes::from(vec![0u8; 80])),
        )
        .unwrap();

    // Assert
    assert_eq!(
        usage.encrypted_blocks.load(Ordering::Acquire),
        suite.encrypted_blocks(81)
    );

    // Act: 2 MiB payload crosses the 4-byte vi64 edge (2^21 - 1 / 2^21)
    let payload = Bytes::from(vec![0u8; 2 * 1024 * 1024]);
    derived
        .protect(metadata(1, 1, 0), &PlainObject::plain(payload.clone()))
        .unwrap();

    // Assert
    let encoded_len = 4 + payload.len();
    assert_eq!(
        usage.encrypted_blocks.load(Ordering::Acquire),
        suite.encrypted_blocks(81) + suite.encrypted_blocks(encoded_len)
    );
    assert_eq!(suite.encrypted_blocks(encoded_len), 131_075);
}

#[test]
fn rotation_flag_fires_once_at_75_percent() {
    // Arrange
    let suite = CipherSuite::Aes128GcmSha256_128;
    let threshold = suite.rotation_threshold_blocks();
    let track =
        FullTrackName::new(TrackNamespace::from(["room"]), TrackName::from("video")).unwrap();
    let key_id = KeyId::new(1);
    let base_key = vector_base_key();
    let usage = Arc::new(KeyUsage::new());
    let derived = DerivedTrackKey::new(&track, key_id, &base_key, usage.clone());
    let plain = PlainObject::plain(Bytes::from_static(b"12345678"));
    let needed = suite.encrypted_blocks(1 + 8);
    usage
        .encrypted_blocks
        .store(threshold - 2 * needed, Ordering::Release);

    // Act
    let before = derived.protect(metadata(1, 0, 0), &plain).unwrap();
    let crossing = derived.protect(metadata(1, 1, 0), &plain).unwrap();
    let after = derived.protect(metadata(1, 2, 0), &plain).unwrap();

    // Assert
    assert!(!before.key_rotation_needed);
    assert!(crossing.key_rotation_needed);
    assert!(!after.key_rotation_needed);
    assert_eq!(
        usage.encrypted_blocks.load(Ordering::Acquire),
        threshold + needed
    );
    assert!(usage.rotation_signaled.load(Ordering::Acquire));
}

#[test]
fn aead_limit_rejects_before_encrypting_at_100_percent() {
    // Arrange
    let suite = CipherSuite::Aes128GcmSha256_128;
    let max = suite.max_encrypted_blocks();
    let track =
        FullTrackName::new(TrackNamespace::from(["room"]), TrackName::from("video")).unwrap();
    let key_id = KeyId::new(1);
    let base_key = vector_base_key();
    let usage = Arc::new(KeyUsage::new());
    let derived = DerivedTrackKey::new(&track, key_id, &base_key, usage.clone());
    let plain = PlainObject::plain(Bytes::from_static(b"12345678"));
    let needed = suite.encrypted_blocks(1 + 8);
    usage
        .encrypted_blocks
        .store(max - needed + 1, Ordering::Release);

    // Act
    let error = derived.protect(metadata(1, 0, 0), &plain).unwrap_err();

    // Assert
    assert!(matches!(
        error,
        ProtectError::AeadLimitReached { key_id: id } if id == key_id
    ));
    assert_eq!(
        usage.encrypted_blocks.load(Ordering::Acquire),
        max - needed + 1
    );

    // Act: exactly filling the limit succeeds
    usage
        .encrypted_blocks
        .store(max - needed, Ordering::Release);
    let result = derived.protect(metadata(1, 1, 0), &plain).unwrap();

    // Assert
    assert_eq!(usage.encrypted_blocks.load(Ordering::Acquire), max);
    assert!(result.key_rotation_needed);
}

#[test]
fn rebuilt_derived_track_key_keeps_block_count() {
    // Arrange
    let suite = CipherSuite::Aes128GcmSha256_128;
    let track =
        FullTrackName::new(TrackNamespace::from(["room"]), TrackName::from("video")).unwrap();
    let key_id = KeyId::new(1);
    let base_key = vector_base_key();
    let usage = Arc::new(KeyUsage::new());
    let plain = PlainObject::plain(Bytes::from_static(b"12345678"));
    let needed = suite.encrypted_blocks(1 + 8);

    // Act
    let first = DerivedTrackKey::new(&track, key_id, &base_key, usage.clone());
    first.protect(metadata(1, 0, 0), &plain).unwrap();
    drop(first);
    let rebuilt = DerivedTrackKey::new(&track, key_id, &base_key, usage.clone());
    rebuilt.protect(metadata(1, 1, 0), &plain).unwrap();

    // Assert
    assert_eq!(usage.encrypted_blocks.load(Ordering::Acquire), 2 * needed);
}
