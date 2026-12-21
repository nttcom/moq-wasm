//! HKDF key/salt derivation, CTR/nonce formation, AAD, and AEAD operations
//! (draft-ietf-moq-secure-objects-01 §3.5–§3.8).

use std::fmt;
use std::sync::Arc;

use aes_gcm::{
    Aes128Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use bytes::{BufMut, Bytes, BytesMut};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroize;

use moqt::wire::draft18;

use crate::error::{ProtectError, UnprotectError};
use crate::framing::{
    self, FullTrackName, ObjectMetadata, PlainObject, ProtectResult, ProtectedObject,
    UnprotectedObject,
};
use crate::keys::{CipherSuite, KeyId, KeyUsage, TrackBaseKey};

const KEY_LABEL_PREFIX: &[u8] = b"MOQ 1.0 Secure Objects Secret key ";
const SALT_LABEL_PREFIX: &[u8] = b"MOQ 1.0 Secret salt ";

/// Cached AEAD key and 12-byte salt for one `(FullTrackName, KeyId)`.
pub(crate) struct TrackMaterial {
    cipher: Aes128Gcm,
    salt: [u8; 12],
}

impl Drop for TrackMaterial {
    fn drop(&mut self) {
        self.salt.zeroize();
    }
}

impl TrackMaterial {
    pub(crate) fn derive(track: &FullTrackName, key_id: KeyId, base_key: &TrackBaseKey) -> Self {
        let suite = base_key.suite();
        let TrackBaseKey::Aes128GcmSha256_128(base_key_bytes) = base_key;
        let mut secret = derive_secret(base_key_bytes);
        let key_label = key_label(track, suite, key_id);
        let salt_label = salt_label(track, suite, key_id);
        let (mut key, salt) = expand_key_and_salt(&secret, &key_label, &salt_label, suite);
        secret.zeroize();
        let cipher =
            Aes128Gcm::new_from_slice(&key).expect("AES-128-GCM key length is fixed at 16 bytes");
        key.zeroize();
        Self { cipher, salt }
    }

    pub(crate) fn nonce(&self, group_id: u64, object_id: u32) -> [u8; 12] {
        nonce(&self.salt, group_id, object_id)
    }

    pub(crate) fn seal(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Bytes, aes_gcm::Error> {
        self.cipher
            .encrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map(Bytes::from)
    }

    pub(crate) fn open(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        ciphertext: &[u8],
    ) -> Result<Bytes, aes_gcm::Error> {
        self.cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map(Bytes::from)
    }
}

pub(crate) fn derive_secret(track_base_key: &[u8]) -> [u8; 32] {
    let (prk, _) = Hkdf::<Sha256>::extract(Some(&[]), track_base_key);
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&prk);
    secret
}

pub(crate) fn key_label(track: &FullTrackName, suite: CipherSuite, key_id: KeyId) -> Bytes {
    let serialized = draft18::encode_full_track_name(&track.namespace, &track.track_name);
    let mut label = BytesMut::with_capacity(KEY_LABEL_PREFIX.len() + serialized.len() + 10);
    label.put_slice(KEY_LABEL_PREFIX);
    label.put_slice(&serialized);
    label.put_u16(suite.id());
    label.put_u64(key_id.get());
    label.freeze()
}

pub(crate) fn salt_label(track: &FullTrackName, suite: CipherSuite, key_id: KeyId) -> Bytes {
    let serialized = draft18::encode_full_track_name(&track.namespace, &track.track_name);
    let mut label = BytesMut::with_capacity(SALT_LABEL_PREFIX.len() + serialized.len() + 10);
    label.put_slice(SALT_LABEL_PREFIX);
    label.put_slice(&serialized);
    label.put_u16(suite.id());
    label.put_u64(key_id.get());
    label.freeze()
}

pub(crate) fn expand_key_and_salt(
    secret: &[u8; 32],
    key_label: &[u8],
    salt_label: &[u8],
    suite: CipherSuite,
) -> ([u8; 16], [u8; 12]) {
    let hkdf = Hkdf::<Sha256>::from_prk(secret).expect("HKDF-SHA256 PRK is 32 bytes");
    let mut key = [0u8; 16];
    let mut salt = [0u8; 12];
    let key_len = suite.key_len();
    let salt_len = suite.nonce_len();
    hkdf.expand(key_label, &mut key[..key_len])
        .expect("HKDF-SHA256 output length is within limits");
    hkdf.expand(salt_label, &mut salt[..salt_len])
        .expect("HKDF-SHA256 output length is within limits");
    (key, salt)
}

/// `CTR = group_id(u64 BE) || object_id(u32 BE)` (draft §3.6).
pub(crate) fn ctr(group_id: u64, object_id: u32) -> [u8; 12] {
    let mut ctr = [0u8; 12];
    ctr[..8].copy_from_slice(&group_id.to_be_bytes());
    ctr[8..].copy_from_slice(&object_id.to_be_bytes());
    ctr
}

/// `nonce = CTR XOR moq_salt` (draft §3.6, §3.8).
pub(crate) fn nonce(salt: &[u8; 12], group_id: u64, object_id: u32) -> [u8; 12] {
    let ctr = ctr(group_id, object_id);
    let mut nonce = [0u8; 12];
    for (index, byte) in nonce.iter_mut().enumerate() {
        *byte = salt[index] ^ ctr[index];
    }
    nonce
}

/// `SECURE_OBJECT_AAD = group_id(u64 BE) || object_id(u32 BE) ||
/// publisher_priority(u8) || serialized_immutable_properties` (draft §3.5).
pub(crate) fn build_aad(
    group_id: u64,
    object_id: u32,
    publisher_priority: u8,
    immutable_bytes: &[u8],
) -> Bytes {
    let mut aad = BytesMut::with_capacity(8 + 4 + 1 + immutable_bytes.len());
    aad.put_u64(group_id);
    aad.put_u32(object_id);
    aad.put_u8(publisher_priority);
    aad.put_slice(immutable_bytes);
    aad.freeze()
}

#[cfg(test)]
/// Raw AEAD seal for the Appendix B.4 vector test.
pub(crate) fn seal_raw(
    key: &[u8; 16],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, aes_gcm::Error> {
    let cipher =
        Aes128Gcm::new_from_slice(key).expect("AES-128-GCM key length is fixed at 16 bytes");
    cipher.encrypt(
        Nonce::from_slice(nonce),
        Payload {
            msg: plaintext,
            aad,
        },
    )
}

/// Cached derived key and salt for one `(FullTrackName, KeyId)`.
pub struct DerivedTrackKey {
    key_id: KeyId,
    suite: CipherSuite,
    material: TrackMaterial,
    usage: Arc<KeyUsage>,
}

impl fmt::Debug for DerivedTrackKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DerivedTrackKey")
            .field("key_id", &self.key_id)
            .field("suite", &self.suite)
            .finish_non_exhaustive()
    }
}

impl DerivedTrackKey {
    /// Derives the key and salt for `(track, key_id)` and shares `usage` for block accounting.
    pub fn new(
        track: &FullTrackName,
        key_id: KeyId,
        base_key: &TrackBaseKey,
        usage: Arc<KeyUsage>,
    ) -> Self {
        Self {
            key_id,
            suite: base_key.suite(),
            material: TrackMaterial::derive(track, key_id, base_key),
            usage,
        }
    }

    /// Protects an object and bills its encoded plaintext blocks to the shared [`KeyUsage`].
    pub fn protect(
        &self,
        metadata: ObjectMetadata,
        plain: &PlainObject,
    ) -> Result<ProtectResult, ProtectError> {
        let prepared = framing::wire::prepare_protect(self.key_id, metadata, plain)?;
        let needed = self.suite.encrypted_blocks(prepared.plaintext.len());
        let total = self
            .usage
            .reserve(needed, self.suite.max_encrypted_blocks())
            .ok_or(ProtectError::AeadLimitReached {
                key_id: self.key_id,
            })?;
        let nonce = self
            .material
            .nonce(metadata.location.group_id, prepared.object_id);
        let ciphertext = match self
            .material
            .seal(&nonce, &prepared.aad, &prepared.plaintext)
        {
            Ok(ciphertext) => ciphertext,
            Err(_) => {
                self.usage.release(needed);
                return Err(ProtectError::EncryptFailed);
            }
        };
        let key_rotation_needed = self
            .usage
            .signal_rotation_once(total, self.suite.rotation_threshold_blocks());
        Ok(ProtectResult {
            object: ProtectedObject {
                extension_headers: prepared.extension_headers,
                payload: ciphertext,
            },
            key_rotation_needed,
        })
    }

    /// Unprotects an object using the cached key and salt.
    pub fn unprotect(
        &self,
        metadata: ObjectMetadata,
        protected: &ProtectedObject,
    ) -> Result<UnprotectedObject, UnprotectError> {
        let inputs = framing::wire::parse_unprotect(metadata, protected)?;
        if inputs.key_id != self.key_id {
            return Err(UnprotectError::UnknownKeyId {
                key_id: inputs.key_id,
            });
        }
        framing::wire::decrypt(inputs, metadata, protected, &self.material)
    }
}

/// Pure one-shot protect (derives key/salt per call).
pub fn protect(
    track: &FullTrackName,
    key_id: KeyId,
    base_key: &TrackBaseKey,
    metadata: ObjectMetadata,
    plain: &PlainObject,
) -> Result<ProtectedObject, ProtectError> {
    let prepared = framing::wire::prepare_protect(key_id, metadata, plain)?;
    let material = TrackMaterial::derive(track, key_id, base_key);
    let nonce = material.nonce(metadata.location.group_id, prepared.object_id);
    let payload = material
        .seal(&nonce, &prepared.aad, &prepared.plaintext)
        .map_err(|_| ProtectError::EncryptFailed)?;
    Ok(ProtectedObject {
        extension_headers: prepared.extension_headers,
        payload,
    })
}

/// Pure one-shot unprotect (derives key/salt per call).
pub fn unprotect(
    track: &FullTrackName,
    keys: &crate::keys::NamespaceKeySet,
    metadata: ObjectMetadata,
    protected: &ProtectedObject,
) -> Result<UnprotectedObject, UnprotectError> {
    let inputs = framing::wire::parse_unprotect(metadata, protected)?;
    let base_key = keys
        .get(inputs.key_id)
        .ok_or(UnprotectError::UnknownKeyId {
            key_id: inputs.key_id,
        })?;
    let material = TrackMaterial::derive(track, inputs.key_id, base_key);
    framing::wire::decrypt(inputs, metadata, protected, &material)
}

#[cfg(test)]
mod tests;
