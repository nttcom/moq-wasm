//! Key identifiers, cipher-suite parameters, key sets, and AEAD block accounting.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use zeroize::Zeroize;

use crate::error::KeyError;

/// Secure Object Key ID (draft-ietf-moq-secure-objects-01 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyId(u64);

impl KeyId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Cipher suite from draft-ietf-moq-secure-objects-01 §7.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CipherSuite {
    /// `AES_128_GCM_SHA256_128` (draft §7.2, required for v1).
    Aes128GcmSha256_128 = 0x0004,
}

impl CipherSuite {
    pub const fn id(self) -> u16 {
        self as u16
    }

    pub const fn key_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256_128 => 16,
        }
    }

    pub const fn nonce_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256_128 => 12,
        }
    }

    pub const fn tag_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256_128 => 16,
        }
    }

    /// AES-GCM block-cipher invocation limit per `moq_key` (`draft-irtf-cfrg-aead-limits`).
    pub const fn max_encrypted_blocks(self) -> u64 {
        1 << 36
    }

    /// Number of 16-byte AES blocks billed for an encoded Secure Objects plaintext of
    /// `plaintext_len` bytes: `ceil((plaintext_len + 16) / 16) + 1`.
    pub const fn encrypted_blocks(self, plaintext_len: usize) -> u64 {
        (plaintext_len as u64).div_ceil(16) + 2
    }

    pub(crate) const fn rotation_threshold_blocks(self) -> u64 {
        self.max_encrypted_blocks() / 4 * 3
    }
}

/// A cipher suite and its exact-length base key.
///
/// `Debug` prints `[REDACTED]` and `Drop` zeroizes the key bytes.
#[derive(Clone)]
#[non_exhaustive]
pub enum TrackBaseKey {
    /// `AES_128_GCM_SHA256_128` key material.
    Aes128GcmSha256_128([u8; 16]),
}

impl TrackBaseKey {
    pub fn from_bytes(suite: CipherSuite, bytes: &[u8]) -> Result<Self, KeyError> {
        let expected = suite.key_len();
        if bytes.len() != expected {
            return Err(KeyError::InvalidKeyLength {
                suite,
                expected,
                actual: bytes.len(),
            });
        }
        match suite {
            CipherSuite::Aes128GcmSha256_128 => {
                let mut key = [0u8; 16];
                key.copy_from_slice(bytes);
                Ok(Self::Aes128GcmSha256_128(key))
            }
        }
    }

    pub const fn suite(&self) -> CipherSuite {
        match self {
            Self::Aes128GcmSha256_128(_) => CipherSuite::Aes128GcmSha256_128,
        }
    }
}

impl fmt::Debug for TrackBaseKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TrackBaseKey")
            .field(&format_args!("[REDACTED]"))
            .finish()
    }
}

impl Drop for TrackBaseKey {
    fn drop(&mut self) {
        match self {
            Self::Aes128GcmSha256_128(bytes) => bytes.zeroize(),
        }
    }
}

/// Per-namespace key set (draft-ietf-moq-secure-objects-01 §3.2).
///
/// Invariant: whenever `send_key_id` is `Some(id)`, `id` is present in `keys`.
#[derive(Clone, Debug)]
pub struct NamespaceKeySet {
    keys: BTreeMap<KeyId, TrackBaseKey>,
    send_key_id: Option<KeyId>,
}

impl NamespaceKeySet {
    /// Publisher (or bidirectional) key set with a guaranteed-present send key.
    pub fn new(send_key_id: KeyId, key: TrackBaseKey) -> Self {
        let mut keys = BTreeMap::new();
        keys.insert(send_key_id, key);
        Self {
            keys,
            send_key_id: Some(send_key_id),
        }
    }

    /// Receive-only key set with no send key.
    pub fn receive_only() -> Self {
        Self {
            keys: BTreeMap::new(),
            send_key_id: None,
        }
    }

    /// Adds or replaces a decryption key without changing the active send key.
    pub fn add_key(&mut self, key_id: KeyId, key: TrackBaseKey) {
        self.keys.insert(key_id, key);
    }

    /// Switches the active send key to an already-present `key_id`.
    pub fn set_send_key(&mut self, key_id: KeyId) -> Result<(), KeyError> {
        if self.keys.contains_key(&key_id) {
            self.send_key_id = Some(key_id);
            Ok(())
        } else {
            Err(KeyError::UnknownKeyId(key_id))
        }
    }

    /// Removes a retired key; refuses to remove the active send key.
    pub fn remove_key(&mut self, key_id: KeyId) -> Result<(), KeyError> {
        if self.send_key_id == Some(key_id) {
            return Err(KeyError::ActiveSendKey(key_id));
        }
        if self.keys.remove(&key_id).is_some() {
            Ok(())
        } else {
            Err(KeyError::UnknownKeyId(key_id))
        }
    }

    pub fn send_key(&self) -> Option<(KeyId, &TrackBaseKey)> {
        self.send_key_id
            .and_then(|key_id| self.keys.get(&key_id).map(|key| (key_id, key)))
    }

    pub fn get(&self, key_id: KeyId) -> Option<&TrackBaseKey> {
        self.keys.get(&key_id)
    }
}

/// Shared AEAD encryption block accounting for one `(FullTrackName, KeyId)`.
#[derive(Debug, Default)]
pub struct KeyUsage {
    pub(crate) encrypted_blocks: AtomicU64,
    pub(crate) rotation_signaled: AtomicBool,
}

impl KeyUsage {
    pub const fn new() -> Self {
        Self {
            encrypted_blocks: AtomicU64::new(0),
            rotation_signaled: AtomicBool::new(false),
        }
    }

    /// Reserves `blocks` when the total stays within `max_blocks`; returns the new total.
    pub(crate) fn reserve(&self, blocks: u64, max_blocks: u64) -> Option<u64> {
        self.encrypted_blocks
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                let next = current.checked_add(blocks)?;
                (next <= max_blocks).then_some(next)
            })
            .ok()
            .map(|previous| previous + blocks)
    }

    pub(crate) fn release(&self, blocks: u64) {
        self.encrypted_blocks.fetch_sub(blocks, Ordering::AcqRel);
    }

    /// Flips the 75% rotation signal once; returns `true` only for the call that flipped it.
    pub(crate) fn signal_rotation_once(&self, total_blocks: u64, threshold: u64) -> bool {
        total_blocks >= threshold && !self.rotation_signaled.swap(true, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests;
