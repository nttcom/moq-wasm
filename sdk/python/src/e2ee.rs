use std::sync::Arc;

use broadcast::{E2eeError, KeyRotationNeeded, NamespaceKeys, unprotect_received_object};
use moqt::{
    TrackName, TrackNamespace, Version,
    client::{self, ReceivedObject},
};
use pyo3::{exceptions::PyValueError, prelude::*};
use secure_objects::{CipherSuite, FullTrackName, KeyError, KeyId, TrackBaseKey};
use tokio::sync::{Mutex, broadcast::error::RecvError};

use crate::runtime::future_into_py;

pub(crate) fn version_name(version: Version) -> &'static str {
    match version {
        Version::Draft14 => "draft-14",
        Version::Draft18 => "draft-18",
        _ => "unknown",
    }
}

pub(crate) fn ensure_draft18(session: &client::Session) -> PyResult<()> {
    let version = session.version();
    if version == Version::Draft18 {
        Ok(())
    } else {
        Err(PyValueError::new_err(format!(
            "end-to-end encryption requires MoQT draft-18; the session negotiated {}",
            version_name(version)
        )))
    }
}

pub(crate) fn py_error(error: E2eeError) -> PyErr {
    match error {
        E2eeError::UnsupportedMoqtVersion(version) => PyValueError::new_err(format!(
            "end-to-end encryption requires MoQT draft-18; the session negotiated {}",
            version_name(version)
        )),
        error => anyhow::Error::from(error).into(),
    }
}

fn base_key(bytes: &[u8]) -> PyResult<TrackBaseKey> {
    TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, bytes)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

fn key_error(error: KeyError) -> PyErr {
    PyValueError::new_err(error.to_string())
}

fn namespace_fields(track: &FullTrackName) -> Vec<String> {
    track
        .namespace()
        .fields()
        .iter()
        .map(|field| String::from_utf8_lossy(field).into_owned())
        .collect()
}

fn track_name(track: &FullTrackName) -> String {
    String::from_utf8_lossy(track.track_name().as_bytes()).into_owned()
}

/// A key set for encrypting a local broadcast and decrypting remote objects.
/// Raw key bytes are copied into Rust memory and never read back.
#[pyclass(module = "moq_wasm")]
pub struct KeyRing {
    keys: NamespaceKeys,
}

impl KeyRing {
    pub(crate) fn keys(&self) -> NamespaceKeys {
        self.keys.clone()
    }
}

#[pymethods]
impl KeyRing {
    #[staticmethod]
    fn with_send_key(key_id: u64, key: Vec<u8>) -> PyResult<Self> {
        Ok(Self {
            keys: NamespaceKeys::new(KeyId::new(key_id), base_key(&key)?),
        })
    }

    #[staticmethod]
    fn receive_only() -> Self {
        Self {
            keys: NamespaceKeys::receive_only(),
        }
    }

    fn add_key(&self, key_id: u64, key: Vec<u8>) -> PyResult<()> {
        self.keys.add_key(KeyId::new(key_id), base_key(&key)?);
        Ok(())
    }

    fn set_send_key(&self, key_id: u64) -> PyResult<()> {
        self.keys
            .set_send_key(KeyId::new(key_id))
            .map_err(key_error)
    }

    fn remove_key(&self, key_id: u64) -> PyResult<()> {
        self.keys.remove_key(KeyId::new(key_id)).map_err(key_error)
    }

    fn rotation_watch(&self) -> KeyRotationWatch {
        KeyRotationWatch {
            receiver: Arc::new(Mutex::new(self.keys.key_rotation_needed())),
        }
    }
}

/// One subscriber to a `KeyRing`'s rotation signals; each `next()` resolves
/// with the next `(key_id, namespace, track_name)` or `None` once the ring is
/// dropped.
#[pyclass(module = "moq_wasm")]
pub struct KeyRotationWatch {
    receiver: Arc<Mutex<tokio::sync::broadcast::Receiver<KeyRotationNeeded>>>,
}

#[pymethods]
impl KeyRotationWatch {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let receiver = self.receiver.clone();
        future_into_py(py, async move {
            let mut receiver = receiver.lock().await;
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        return Ok(Some((
                            event.key_id.get(),
                            namespace_fields(&event.track),
                            track_name(&event.track),
                        )));
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return Ok(None),
                }
            }
        })
    }
}

/// Decrypts objects of one track with a shared key ring.
#[derive(Clone)]
pub(crate) struct Decryption {
    track: FullTrackName,
    keys: NamespaceKeys,
}

impl Decryption {
    fn new(keys: NamespaceKeys, namespace: &[String], name: &str) -> PyResult<Self> {
        let track = FullTrackName::new(TrackNamespace::from(namespace), TrackName::from(name))
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(Self { track, keys })
    }

    fn unprotect(&self, object: ReceivedObject) -> Option<ReceivedObject> {
        if object.status.is_some() {
            return Some(object);
        }
        unprotect_received_object(&self.track, &self.keys, object).ok()
    }
}

/// Builds the decryption for a subscription or FETCH when `keys` is given,
/// rejecting MoQT versions other than draft-18 and invalid track names.
pub(crate) fn decryption(
    keys: Option<&KeyRing>,
    session: &client::Session,
    namespace: &[String],
    name: &str,
) -> PyResult<Option<Decryption>> {
    let Some(keys) = keys else {
        return Ok(None);
    };
    ensure_draft18(session)?;
    Ok(Some(Decryption::new(keys.keys(), namespace, name)?))
}

pub(crate) fn decrypt(
    decryption: Option<&Decryption>,
    object: ReceivedObject,
) -> Option<ReceivedObject> {
    match decryption {
        Some(decryption) => decryption.unprotect(object),
        None => Some(object),
    }
}
