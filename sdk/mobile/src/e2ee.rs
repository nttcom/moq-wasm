//! End-to-end encryption keys (MoQT draft-18 only). Key bytes go in and never
//! come back out.

use std::{fmt, sync::Arc};

use moq_wasm::e2ee::{
    CipherSuite, KeyError, KeyId, KeyRotationNeeded as RustKeyRotationNeeded, NamespaceKeys,
    TrackBaseKey,
};
use tokio::sync::{Mutex, broadcast, watch};

use crate::errors::MoqError;
use crate::runtime::Closer;

/// The keys of encrypted broadcasts, AES-128-GCM with 16-byte keys. Changes
/// reach every broadcast and player that was given the ring.
///
/// Rotate by calling `add_key` on every endpoint, then `set_send_key` on the
/// sender.
#[derive(uniffi::Object)]
pub struct KeyRing {
    keys: NamespaceKeys,
    added: watch::Sender<()>,
}

impl KeyRing {
    pub(crate) fn keys(&self) -> NamespaceKeys {
        self.keys.clone()
    }

    /// Changes each time `add_key` adds a key.
    pub(crate) fn added(&self) -> watch::Receiver<()> {
        self.added.subscribe()
    }
}

impl fmt::Debug for KeyRing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("KeyRing")
    }
}

#[uniffi::export]
impl KeyRing {
    /// A ring that encrypts with `key` and decrypts what was encrypted with it.
    #[uniffi::constructor]
    pub fn with_send_key(key_id: u64, key: Vec<u8>) -> Result<Arc<Self>, MoqError> {
        Ok(Arc::new(Self {
            keys: NamespaceKeys::new(KeyId::new(key_id), base_key(&key)?),
            added: watch::Sender::new(()),
        }))
    }

    /// A ring without keys, for a viewer that adds them with `add_key`.
    #[uniffi::constructor]
    pub fn receive_only() -> Arc<Self> {
        Arc::new(Self {
            keys: NamespaceKeys::receive_only(),
            added: watch::Sender::new(()),
        })
    }

    /// Adds or replaces a key without changing the send key.
    pub fn add_key(&self, key_id: u64, key: Vec<u8>) -> Result<(), MoqError> {
        self.keys.add_key(KeyId::new(key_id), base_key(&key)?);
        self.added.send_replace(());
        Ok(())
    }

    /// Encrypts with the key `key_id`, which must be in the ring.
    pub fn set_send_key(&self, key_id: u64) -> Result<(), MoqError> {
        self.keys
            .set_send_key(KeyId::new(key_id))
            .map_err(key_error)
    }

    /// Removes a retired key; fails for the send key and an unknown id.
    pub fn remove_key(&self, key_id: u64) -> Result<(), MoqError> {
        self.keys.remove_key(KeyId::new(key_id)).map_err(key_error)
    }

    /// Reports the keys that are close to their AEAD limit, from now on.
    pub fn rotation_watch(&self) -> Arc<KeyRotationWatch> {
        Arc::new(KeyRotationWatch {
            receiver: Mutex::new(self.keys.key_rotation_needed()),
            closer: Closer::new(),
        })
    }
}

/// A signal of a `KeyRotationWatch`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum KeyRotationNeeded {
    /// The key `key_id` reached 75 % of its AEAD limit on a track: rotate it.
    Key {
        key_id: u64,
        namespace: Vec<String>,
        track: String,
    },
    /// The reader fell behind and signals were lost: rotate the current send
    /// key.
    Lagged,
}

/// The rotation signals of a `KeyRing`, read with `next`. It does not keep the
/// ring alive.
#[derive(uniffi::Object)]
pub struct KeyRotationWatch {
    receiver: Mutex<broadcast::Receiver<RustKeyRotationNeeded>>,
    closer: Closer,
}

#[uniffi::export]
impl KeyRotationWatch {
    /// The next signal, or `None` once the ring and every broadcast and player
    /// using it are dropped or after `close`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next(&self) -> Option<KeyRotationNeeded> {
        self.closer.unless_closed(self.read()).await
    }

    /// Ends the stream: a pending `next` returns `None`.
    pub fn close(&self) {
        self.closer.close();
    }
}

impl KeyRotationWatch {
    async fn read(&self) -> Option<KeyRotationNeeded> {
        let mut receiver = self.receiver.lock().await;
        match receiver.recv().await {
            Ok(event) => Some(KeyRotationNeeded::Key {
                key_id: event.key_id.get(),
                namespace: event.namespace_fields(),
                track: event.track_name(),
            }),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(KeyRotationNeeded::Lagged),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

fn base_key(bytes: &[u8]) -> Result<TrackBaseKey, MoqError> {
    TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, bytes).map_err(key_error)
}

fn key_error(error: KeyError) -> MoqError {
    MoqError::invalid_argument(error.to_string())
}

#[cfg(test)]
mod tests {
    use moq_wasm::e2ee::FullTrackName;
    use moq_wasm::{TrackName, TrackNamespace};

    use super::*;

    #[tokio::test]
    async fn a_reader_that_fell_behind_is_told() {
        // Arrange: a channel that holds one signal, sent two
        let (sender, receiver) = broadcast::channel(1);
        let watch = KeyRotationWatch {
            receiver: Mutex::new(receiver),
            closer: Closer::new(),
        };
        let signal = |key_id| RustKeyRotationNeeded {
            key_id: KeyId::new(key_id),
            track: FullTrackName::new(
                TrackNamespace::from(["room".to_string()].as_slice()),
                TrackName::from("video"),
            )
            .unwrap(),
        };
        sender.send(signal(1)).unwrap();
        sender.send(signal(2)).unwrap();

        // Act
        let (lost, kept) = (watch.next().await, watch.next().await);

        // Assert
        assert_eq!(lost, Some(KeyRotationNeeded::Lagged));
        assert_eq!(
            kept,
            Some(KeyRotationNeeded::Key {
                key_id: 2,
                namespace: vec!["room".to_string()],
                track: "video".to_string(),
            })
        );
    }
}
