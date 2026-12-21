use super::{CipherSuite, KeyId, KeyUsage, NamespaceKeySet, TrackBaseKey};
use crate::error::KeyError;

fn base_key(byte: u8) -> TrackBaseKey {
    TrackBaseKey::Aes128GcmSha256_128([byte; 16])
}

#[test]
fn key_id_round_trips_its_value() {
    // Arrange
    let key_id = KeyId::new(0x0123_4567_89ab_cdef);

    // Act / Assert
    assert_eq!(key_id.get(), 0x0123_4567_89ab_cdef);
}

#[test]
fn cipher_suite_parameters_match_draft_0x0004() {
    // Arrange
    let suite = CipherSuite::Aes128GcmSha256_128;

    // Act / Assert
    assert_eq!(suite.id(), 0x0004);
    assert_eq!(suite.key_len(), 16);
    assert_eq!(suite.nonce_len(), 12);
    assert_eq!(suite.tag_len(), 16);
    assert_eq!(suite.max_encrypted_blocks(), 1 << 36);
}

#[test]
fn encrypted_blocks_follows_the_ceil_formula() {
    // Arrange / Act / Assert
    assert_eq!(CipherSuite::Aes128GcmSha256_128.encrypted_blocks(0), 2);
    assert_eq!(CipherSuite::Aes128GcmSha256_128.encrypted_blocks(1), 3);
    assert_eq!(CipherSuite::Aes128GcmSha256_128.encrypted_blocks(16), 3);
    assert_eq!(CipherSuite::Aes128GcmSha256_128.encrypted_blocks(17), 4);
    assert_eq!(CipherSuite::Aes128GcmSha256_128.encrypted_blocks(80), 7);
}

#[test]
fn track_base_key_accepts_exact_suite_length() {
    // Arrange
    let bytes = [7u8; 16];

    // Act
    let key = TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, &bytes).unwrap();

    // Assert
    assert_eq!(key.suite(), CipherSuite::Aes128GcmSha256_128);
    assert!(matches!(key, TrackBaseKey::Aes128GcmSha256_128(inner) if inner == bytes));
}

#[test]
fn invalid_key_length_is_rejected() {
    // Arrange
    let short = [7u8; 15];

    // Act
    let error = TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, &short).unwrap_err();

    // Assert
    assert!(matches!(
        error,
        KeyError::InvalidKeyLength {
            suite: CipherSuite::Aes128GcmSha256_128,
            expected: 16,
            actual: 15,
        }
    ));
}

#[test]
fn track_base_key_debug_redacts_key_bytes() {
    // Arrange
    let key = TrackBaseKey::Aes128GcmSha256_128([0xAB; 16]);

    // Act
    let debug = format!("{key:?}");

    // Assert
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains("171"));
    assert!(!debug.contains("ab"));
}

#[test]
fn namespace_key_set_keeps_send_key_present() {
    // Arrange
    let send_id = KeyId::new(1);
    let mut keys = NamespaceKeySet::new(send_id, base_key(1));
    let retired_id = KeyId::new(2);

    // Act
    keys.add_key(retired_id, base_key(2));

    // Assert
    let (active_id, _) = keys.send_key().unwrap();
    assert_eq!(active_id, send_id);
    assert!(keys.get(retired_id).is_some());
    assert!(keys.remove_key(retired_id).is_ok());
    assert!(keys.get(retired_id).is_none());
}

#[test]
fn receive_only_key_set_has_no_send_key() {
    // Arrange
    let mut keys = NamespaceKeySet::receive_only();
    let key_id = KeyId::new(9);

    // Act
    keys.add_key(key_id, base_key(9));

    // Assert
    assert!(keys.send_key().is_none());
    assert!(keys.get(key_id).is_some());
}

#[test]
fn set_send_key_to_unknown_key_id_is_rejected() {
    // Arrange
    let send_id = KeyId::new(1);
    let absent_id = KeyId::new(2);
    let mut keys = NamespaceKeySet::new(send_id, base_key(1));

    // Act
    let error = keys.set_send_key(absent_id).unwrap_err();

    // Assert
    assert!(matches!(error, KeyError::UnknownKeyId(id) if id == absent_id));
    assert_eq!(keys.send_key().map(|(id, _)| id), Some(send_id));
}

#[test]
fn set_send_key_switches_to_a_present_key() {
    // Arrange
    let first_id = KeyId::new(1);
    let second_id = KeyId::new(2);
    let mut keys = NamespaceKeySet::new(first_id, base_key(1));
    keys.add_key(second_id, base_key(2));

    // Act
    keys.set_send_key(second_id).unwrap();

    // Assert
    assert_eq!(keys.send_key().map(|(id, _)| id), Some(second_id));
}

#[test]
fn remove_key_refuses_active_send_key() {
    // Arrange
    let send_id = KeyId::new(1);
    let mut keys = NamespaceKeySet::new(send_id, base_key(1));

    // Act
    let error = keys.remove_key(send_id).unwrap_err();

    // Assert
    assert!(matches!(error, KeyError::ActiveSendKey(id) if id == send_id));
    assert!(keys.get(send_id).is_some());
    assert_eq!(keys.send_key().map(|(id, _)| id), Some(send_id));
}

#[test]
fn remove_key_rejects_unknown_key_id() {
    // Arrange
    let absent_id = KeyId::new(42);
    let mut keys = NamespaceKeySet::receive_only();

    // Act
    let error = keys.remove_key(absent_id).unwrap_err();

    // Assert
    assert!(matches!(error, KeyError::UnknownKeyId(id) if id == absent_id));
}

#[test]
fn key_usage_starts_empty() {
    // Arrange
    let usage = KeyUsage::new();

    // Act
    let default_usage = KeyUsage::default();

    // Assert
    assert_eq!(
        usage
            .encrypted_blocks
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
    assert!(
        !usage
            .rotation_signaled
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert_eq!(
        default_usage
            .encrypted_blocks
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
}
