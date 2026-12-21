//! Error types for `secure-objects`.

use crate::keys::{CipherSuite, KeyId};

/// Errors constructing a [`crate::FullTrackName`].
#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
#[error("invalid full track name: empty namespace field or draft-18 §2.4.1 length limit exceeded")]
pub struct InvalidTrackName;

/// Errors constructing key material or updating a [`crate::NamespaceKeySet`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    #[error("invalid key length for {suite:?}: expected {expected} bytes, got {actual}")]
    InvalidKeyLength {
        suite: CipherSuite,
        expected: usize,
        actual: usize,
    },
    #[error("key id {} is not in the key set", .0.get())]
    UnknownKeyId(KeyId),
    #[error("cannot remove active send key id {}; rotate first", .0.get())]
    ActiveSendKey(KeyId),
}

/// Errors protecting an object.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProtectError {
    #[error("object id {object_id} exceeds 32-bit Secure Objects limit")]
    ObjectIdOutOfRange { object_id: u64 },
    #[error("no active send key configured")]
    NoSendKey,
    #[error("AEAD encryption limit reached for key id {}", .key_id.get())]
    AeadLimitReached { key_id: KeyId },
    #[error("invalid object property {key:#x}: {reason}")]
    InvalidProperty { key: u64, reason: &'static str },
    #[error("AEAD encryption failed")]
    EncryptFailed,
}

/// Errors unprotecting an object.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnprotectError {
    #[error("object id {object_id} exceeds 32-bit Secure Objects limit")]
    ObjectIdOutOfRange { object_id: u64 },
    #[error("missing Secure Object Key ID property")]
    MissingKeyId,
    #[error("malformed Immutable Properties header")]
    MalformedImmutableProperties,
    #[error("unknown key id {}", .key_id.get())]
    UnknownKeyId { key_id: KeyId },
    #[error("AEAD authentication failed for key id {}", .key_id.get())]
    AuthenticationFailed { key_id: KeyId },
    #[error("malformed decrypted plaintext or Encrypted Properties List")]
    MalformedPlaintext,
}
