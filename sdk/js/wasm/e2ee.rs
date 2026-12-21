use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use broadcast::{E2eeError, KeyRotationNeeded, NamespaceKeys, TrackDecryption};
use js_sys::Function;
use moqt::{
    TrackName, TrackNamespace, Version,
    client::{self, ReceivedObject},
};
use secure_objects::{CipherSuite, FullTrackName, KeyError, KeyId, TrackBaseKey};
use tokio::sync::{Mutex, Notify, broadcast::error::RecvError};
use wasm_bindgen::prelude::*;

use crate::js_error;

pub(crate) fn version_name(version: Version) -> &'static str {
    match version {
        Version::Draft14 => "draft-14",
        Version::Draft18 => "draft-18",
        _ => "unknown",
    }
}

pub(crate) fn ensure_draft18(session: &client::Session) -> Result<(), JsValue> {
    let version = session.version();
    if version == Version::Draft18 {
        Ok(())
    } else {
        Err(js_error(format!(
            "end-to-end encryption requires MoQT draft-18; the session negotiated {}",
            version_name(version)
        )))
    }
}

pub(crate) fn e2ee_error(error: E2eeError) -> JsValue {
    match error {
        E2eeError::UnsupportedMoqtVersion(version) => js_error(format!(
            "end-to-end encryption requires MoQT draft-18; the session negotiated {}",
            version_name(version)
        )),
        error => js_error(error.to_string()),
    }
}

fn base_key(bytes: &[u8]) -> Result<TrackBaseKey, JsValue> {
    TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, bytes)
        .map_err(|error| js_error(error.to_string()))
}

fn key_error(error: KeyError) -> JsValue {
    js_error(error.to_string())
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

/// Encryption/decryption key set; raw key bytes stay in wasm memory and are
/// never read back.
#[wasm_bindgen]
pub struct KeyRing {
    keys: NamespaceKeys,
}

impl KeyRing {
    pub(crate) fn keys(&self) -> NamespaceKeys {
        self.keys.clone()
    }
}

#[wasm_bindgen]
impl KeyRing {
    #[wasm_bindgen(js_name = withSendKey)]
    pub fn with_send_key(key_id: u64, key: Vec<u8>) -> Result<KeyRing, JsValue> {
        Ok(Self {
            keys: NamespaceKeys::new(KeyId::new(key_id), base_key(&key)?),
        })
    }

    #[wasm_bindgen(js_name = receiveOnly)]
    pub fn receive_only() -> Self {
        Self {
            keys: NamespaceKeys::receive_only(),
        }
    }

    #[wasm_bindgen(js_name = addKey)]
    pub fn add_key(&self, key_id: u64, key: Vec<u8>) -> Result<(), JsValue> {
        self.keys.add_key(KeyId::new(key_id), base_key(&key)?);
        Ok(())
    }

    #[wasm_bindgen(js_name = setSendKey)]
    pub fn set_send_key(&self, key_id: u64) -> Result<(), JsValue> {
        self.keys
            .set_send_key(KeyId::new(key_id))
            .map_err(key_error)
    }

    #[wasm_bindgen(js_name = removeKey)]
    pub fn remove_key(&self, key_id: u64) -> Result<(), JsValue> {
        self.keys.remove_key(KeyId::new(key_id)).map_err(key_error)
    }

    #[wasm_bindgen(js_name = rotationWatch)]
    pub fn rotation_watch(&self) -> KeyRotationWatch {
        KeyRotationWatch {
            receiver: Arc::new(Mutex::new(self.keys.key_rotation_needed())),
            closed: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }
}

/// One track whose encrypted blocks reached 75% of the AEAD limit.
#[wasm_bindgen]
pub struct KeyRotationEvent {
    #[wasm_bindgen(readonly, js_name = keyId)]
    pub key_id: u64,
    #[wasm_bindgen(getter_with_clone, readonly)]
    pub namespace: Vec<String>,
    #[wasm_bindgen(getter_with_clone, readonly, js_name = trackName)]
    pub track_name: String,
}

impl KeyRotationEvent {
    fn new(event: KeyRotationNeeded) -> Self {
        Self {
            key_id: event.key_id.get(),
            namespace: namespace_fields(&event.track),
            track_name: track_name(&event.track),
        }
    }
}

/// Rotation signals emitted after the watch is created; `next` resolves to
/// `undefined` once `close` is called or the key ring is dropped.
#[wasm_bindgen]
pub struct KeyRotationWatch {
    receiver: Arc<Mutex<tokio::sync::broadcast::Receiver<KeyRotationNeeded>>>,
    closed: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

#[wasm_bindgen]
impl KeyRotationWatch {
    pub async fn next(&self) -> Result<Option<KeyRotationEvent>, JsValue> {
        let mut receiver = self.receiver.lock().await;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Ok(None);
            }
            tokio::select! {
                _ = self.notify.notified() => return Ok(None),
                event = receiver.recv() => match event {
                    Ok(event) => return Ok(Some(KeyRotationEvent::new(event))),
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return Ok(None),
                }
            }
        }
    }

    #[wasm_bindgen(js_name = close)]
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_one();
    }
}

pub(crate) fn decryption(
    keys: Option<&KeyRing>,
    session: &client::Session,
    namespace: &[String],
    name: &str,
) -> Result<Option<TrackDecryption>, JsValue> {
    let Some(keys) = keys else {
        return Ok(None);
    };
    ensure_draft18(session)?;
    let decryption = TrackDecryption::new(
        keys.keys(),
        TrackNamespace::from(namespace),
        TrackName::from(name),
    )
    .map_err(|error| js_error(error.to_string()))?;
    Ok(Some(decryption))
}

pub(crate) fn decrypt(
    decryption: Option<&TrackDecryption>,
    object: ReceivedObject,
) -> Option<ReceivedObject> {
    match decryption {
        Some(decryption) => decryption.unprotect(object),
        None => Some(object),
    }
}

/// Calls the page's decryption outcome listener with a mapped reason, or
/// without arguments when an object decrypted or arrived in plaintext.
pub(crate) fn notify_decryption_outcome(listener: &Function, reason: Option<&str>) {
    let result = match reason {
        Some(reason) => listener
            .call1(&JsValue::NULL, &JsValue::from_str(reason))
            .map(|_| ()),
        None => listener.call0(&JsValue::NULL).map(|_| ()),
    };
    if let Err(error) = result {
        tracing::warn!(?error, "decryption outcome listener failed");
    }
}
