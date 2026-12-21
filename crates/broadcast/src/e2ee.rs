use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::Result;
use bytes::Bytes;
use moqt::{
    Version, client, executor,
    object::{ExtensionHeaders, Location, VariantType},
    publish::{GroupBoundary, OutgoingObject, WriteOutcome},
    wire::draft18,
};
use secure_objects::{
    DerivedTrackKey, FullTrackName, InvalidTrackName, KeyError, KeyId, KeyUsage, NamespaceKeySet,
    ObjectMetadata, PlainObject, ProtectError, ProtectResult, ProtectedObject, TrackBaseKey,
    UnprotectError, UnprotectedObject,
};

const IMMUTABLE_PROPERTIES: u64 = 0x0B;
const KEY_ID_PROPERTY: u64 = 0x02;
const UNKNOWN_KEY_CAP_PER_TRACK: usize = 64;
const ROTATION_CHANNEL_CAPACITY: usize = 16;
const LAST_OBJECT_IN_GROUP: u64 = u32::MAX as u64;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum E2eeError {
    #[error("end-to-end encryption requires MoQT draft-18; the session negotiated {0:?}")]
    UnsupportedMoqtVersion(Version),
    #[error("an end-to-end encrypted broadcast does not accept GroupBoundary::At")]
    GroupBoundaryAt,
    #[error(transparent)]
    InvalidTrackName(#[from] InvalidTrackName),
    #[error(transparent)]
    Protect(#[from] ProtectError),
    #[error(transparent)]
    Subscribe(#[from] client::RequestError),
}

/// One signal per `(track, key_id)` when its encrypted-block count reaches 75%
/// of the AEAD limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRotationNeeded {
    pub key_id: KeyId,
    pub track: FullTrackName,
}

pub(crate) fn ensure_draft18(version: Version) -> Result<(), E2eeError> {
    if version == Version::Draft18 {
        Ok(())
    } else {
        Err(E2eeError::UnsupportedMoqtVersion(version))
    }
}

/// Wall-clock microseconds, clamped above zero so an E2EE track's first group
/// never starts at group 0.
pub(crate) fn first_group_id() -> u64 {
    (executor::system_time().as_micros() as u64).max(1)
}

struct KeyState {
    keys: NamespaceKeySet,
    usage: HashMap<(FullTrackName, KeyId), Arc<KeyUsage>>,
    derived: HashMap<(FullTrackName, KeyId), Arc<DerivedTrackKey>>,
    unknown_key_drops: HashMap<FullTrackName, UnknownKeyDrops>,
    rotation_needed: tokio::sync::broadcast::Sender<KeyRotationNeeded>,
}

#[derive(Default)]
struct UnknownKeyDrops {
    counts: HashMap<KeyId, u64>,
    overflow: u64,
}

/// Cloneable shared key container for one or more namespaces.
///
/// Per-key [`KeyUsage`] counters live beside the derived-key cache, so
/// rebuilding a cached [`DerivedTrackKey`] reattaches the same counter and
/// never resets its encrypted-block count.
#[derive(Clone)]
pub struct NamespaceKeys {
    state: Arc<RwLock<KeyState>>,
}

impl NamespaceKeys {
    /// Creates a key set with an active send key.
    pub fn new(send_key_id: KeyId, key: TrackBaseKey) -> Self {
        Self::from_key_set(NamespaceKeySet::new(send_key_id, key))
    }

    /// Creates a receive-only key set with no send key.
    pub fn receive_only() -> Self {
        Self::from_key_set(NamespaceKeySet::receive_only())
    }

    fn from_key_set(keys: NamespaceKeySet) -> Self {
        let (rotation_needed, _) = tokio::sync::broadcast::channel(ROTATION_CHANNEL_CAPACITY);
        Self {
            state: Arc::new(RwLock::new(KeyState {
                keys,
                usage: HashMap::new(),
                derived: HashMap::new(),
                unknown_key_drops: HashMap::new(),
                rotation_needed,
            })),
        }
    }

    fn read_state(&self) -> RwLockReadGuard<'_, KeyState> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, KeyState> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds or replaces a key without changing the active send key.
    ///
    /// Replacing key material drops the derived key and its [`KeyUsage`]
    /// counter for that Key ID; adding the same key again keeps them.
    pub fn add_key(&self, key_id: KeyId, key: TrackBaseKey) {
        let mut state = self.write_state();
        let unchanged = state
            .keys
            .get(key_id)
            .is_some_and(|existing| key_material_eq(existing, &key));
        if unchanged {
            return;
        }
        state.derived.retain(|(_, id), _| *id != key_id);
        state.usage.retain(|(_, id), _| *id != key_id);
        state.keys.add_key(key_id, key);
    }

    /// Switches the active send key to a Key ID already in the set.
    pub fn set_send_key(&self, key_id: KeyId) -> Result<(), KeyError> {
        self.write_state().keys.set_send_key(key_id)
    }

    /// Removes a retired key; fails if it is the active send key or absent.
    pub fn remove_key(&self, key_id: KeyId) -> Result<(), KeyError> {
        let mut state = self.write_state();
        state.keys.remove_key(key_id)?;
        state.derived.retain(|(_, id), _| *id != key_id);
        state.usage.retain(|(_, id), _| *id != key_id);
        Ok(())
    }

    /// Receives one [`KeyRotationNeeded`] event per `(track, key_id)` that
    /// crosses 75% of the AEAD limit.
    pub fn key_rotation_needed(&self) -> tokio::sync::broadcast::Receiver<KeyRotationNeeded> {
        self.read_state().rotation_needed.subscribe()
    }

    pub(crate) fn protect(
        &self,
        track: &FullTrackName,
        metadata: ObjectMetadata,
        plain: &PlainObject,
    ) -> Result<ProtectResult, ProtectError> {
        let (derived, key_id) = {
            let mut state = self.write_state();
            let (key_id, _) = state.keys.send_key().ok_or(ProtectError::NoSendKey)?;
            let derived = derived_for(&mut state, track, key_id).ok_or(ProtectError::NoSendKey)?;
            (derived, key_id)
        };
        let result = derived.protect(metadata, plain)?;
        if result.key_rotation_needed {
            tracing::warn!(
                track_namespace = %track.namespace(),
                track_name = %track.track_name(),
                key_id = key_id.get(),
                "AEAD encryption limit approaching; key rotation needed"
            );
            let state = self.read_state();
            let _ = state.rotation_needed.send(KeyRotationNeeded {
                key_id,
                track: track.clone(),
            });
        }
        Ok(result)
    }

    pub(crate) fn unprotect(
        &self,
        track: &FullTrackName,
        metadata: ObjectMetadata,
        protected: &ProtectedObject,
    ) -> Result<UnprotectedObject, UnprotectError> {
        if u32::try_from(metadata.location.object_id).is_err() {
            return Err(UnprotectError::ObjectIdOutOfRange {
                object_id: metadata.location.object_id,
            });
        }
        let key_id = object_key_id(&protected.extension_headers)?;
        let derived = {
            let mut state = self.write_state();
            derived_for(&mut state, track, key_id)
        };
        let Some(derived) = derived else {
            if self.record_unknown_key(track, key_id) {
                tracing::warn!(
                    track_namespace = %track.namespace(),
                    track_name = %track.track_name(),
                    key_id = key_id.get(),
                    "discarded object with unknown key id"
                );
            }
            return Err(UnprotectError::UnknownKeyId { key_id });
        };
        derived.unprotect(metadata, protected)
    }

    fn record_unknown_key(&self, track: &FullTrackName, key_id: KeyId) -> bool {
        let mut state = self.write_state();
        let drops = state.unknown_key_drops.entry(track.clone()).or_default();
        if let Some(count) = drops.counts.get_mut(&key_id) {
            *count = count.saturating_add(1);
            return false;
        }
        if drops.counts.len() < UNKNOWN_KEY_CAP_PER_TRACK {
            drops.counts.insert(key_id, 1);
            true
        } else {
            drops.overflow = drops.overflow.saturating_add(1);
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_derived_cache(&self) {
        self.write_state().derived.clear();
    }

    #[cfg(test)]
    pub(crate) fn seed_usage_for_test(&self, track: &FullTrackName, key_id: KeyId, blocks: u64) {
        self.write_state().usage.insert(
            (track.clone(), key_id),
            Arc::new(KeyUsage::with_encrypted_blocks(blocks)),
        );
    }

    #[cfg(test)]
    pub(crate) fn unknown_key_drop_count(&self, track: &FullTrackName, key_id: KeyId) -> u64 {
        self.read_state()
            .unknown_key_drops
            .get(track)
            .and_then(|drops| drops.counts.get(&key_id))
            .copied()
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn unknown_key_overflow_count(&self, track: &FullTrackName) -> u64 {
        self.read_state()
            .unknown_key_drops
            .get(track)
            .map_or(0, |drops| drops.overflow)
    }
}

fn key_material_eq(left: &TrackBaseKey, right: &TrackBaseKey) -> bool {
    match (left, right) {
        (TrackBaseKey::Aes128GcmSha256_128(left), TrackBaseKey::Aes128GcmSha256_128(right)) => {
            left == right
        }
        _ => false,
    }
}

fn derived_for(
    state: &mut KeyState,
    track: &FullTrackName,
    key_id: KeyId,
) -> Option<Arc<DerivedTrackKey>> {
    let cache_key = (track.clone(), key_id);
    if let Some(derived) = state.derived.get(&cache_key) {
        return Some(derived.clone());
    }
    let base_key = state.keys.get(key_id)?.clone();
    let usage = state
        .usage
        .entry(cache_key.clone())
        .or_insert_with(|| Arc::new(KeyUsage::new()))
        .clone();
    let derived = Arc::new(DerivedTrackKey::new(track, key_id, &base_key, usage));
    state.derived.insert(cache_key, derived.clone());
    Some(derived)
}

fn object_key_id(headers: &ExtensionHeaders) -> Result<KeyId, UnprotectError> {
    let mut immutable_blocks = headers
        .key_value_pairs
        .iter()
        .filter(|pair| pair.key == IMMUTABLE_PROPERTIES);
    let block = immutable_blocks
        .next()
        .ok_or(UnprotectError::MissingKeyId)?;
    if immutable_blocks.next().is_some() {
        return Err(UnprotectError::MalformedImmutableProperties);
    }
    let VariantType::Odd(immutable_bytes) = &block.value else {
        return Err(UnprotectError::MalformedImmutableProperties);
    };
    let properties = draft18::decode_properties(immutable_bytes.clone())
        .map_err(|_| UnprotectError::MalformedImmutableProperties)?;
    let mut key_id = None;
    for property in properties {
        if property.key == KEY_ID_PROPERTY {
            let VariantType::Even(value) = property.value else {
                return Err(UnprotectError::MalformedImmutableProperties);
            };
            if key_id.is_none() {
                key_id = Some(KeyId::new(value));
            }
        }
    }
    key_id.ok_or(UnprotectError::MissingKeyId)
}

/// Decrypts a received object and flattens its LOC headers.
///
/// Callers drop an `Err` object without resetting the stream. An unknown Key
/// ID is logged once per `(track, Key ID)`; later drops are only counted.
pub fn unprotect_received_object(
    track: &FullTrackName,
    keys: &NamespaceKeys,
    object: client::ReceivedObject,
) -> Result<client::ReceivedObject, UnprotectError> {
    let client::ReceivedObject {
        group_id,
        subgroup_id,
        object_id,
        publisher_priority,
        status,
        extension_headers,
        payload,
    } = object;
    let metadata = ObjectMetadata {
        location: Location {
            group_id,
            object_id,
        },
        publisher_priority,
    };
    let protected = ProtectedObject {
        extension_headers,
        payload,
    };
    let unprotected = keys.unprotect(track, metadata, &protected)?;
    let (extension_headers, payload) = unprotected.into_flat_extension_headers();
    Ok(client::ReceivedObject {
        group_id,
        subgroup_id,
        object_id,
        publisher_priority,
        status,
        extension_headers,
        payload,
    })
}

/// A writer for a track published through [`crate::Broadcast::publish_track`].
///
/// `write` and `write_group` send through the broadcast, encrypting when keys
/// are attached, and open a new group before an object ID would exceed
/// `u32::MAX`.
pub struct BroadcastTrackWriter {
    context: Arc<crate::relay_connection::BroadcastContext>,
    track_name: String,
    writer: client::TrackWriter,
    last_object_id_plus_one: AtomicU64,
}

impl BroadcastTrackWriter {
    pub(crate) fn new(
        context: Arc<crate::relay_connection::BroadcastContext>,
        track_name: String,
        writer: client::TrackWriter,
    ) -> Self {
        Self {
            context,
            track_name,
            writer,
            last_object_id_plus_one: AtomicU64::new(0),
        }
    }

    /// Writes one object, starting a new group when `new_group` is true or
    /// the open group reached `object_id == u32::MAX`. Returns the group ID
    /// when a subscriber took it, and `None` otherwise.
    pub async fn write(
        &self,
        payload: Bytes,
        new_group: bool,
        extension_headers: ExtensionHeaders,
    ) -> Result<Option<u64>> {
        let stored = self.last_object_id_plus_one.load(Ordering::Acquire);
        let group = next_boundary(stored.checked_sub(1), new_group);
        let (outcome, _) = self
            .context
            .send_object(
                &self.track_name,
                OutgoingObject {
                    group,
                    extension_headers,
                    payload,
                },
            )
            .await?;
        self.record_outcome(&outcome);
        Ok(sent_group(&outcome))
    }

    /// Sends `payload` as a group of its own. Returns the group ID when a
    /// subscriber took it, and `None` otherwise.
    pub async fn write_group(&self, payload: Bytes) -> Result<Option<u64>> {
        let (outcome, _) = self.context.send_group(&self.track_name, payload).await?;
        self.record_outcome(&outcome);
        Ok(sent_group(&outcome))
    }

    /// Resolves `true` once a SUBSCRIBE for the track is answered, and
    /// `false` once the session has ended.
    pub async fn next_subscriber(&self) -> bool {
        self.writer.next_subscriber().await
    }

    /// The track's Forward State 1 changes for a track published with
    /// `on_demand`; see `moqt::client::TrackWriter::demand_change`.
    pub async fn demand_change(&self) -> Result<bool> {
        self.writer.demand_change().await
    }

    /// Ends every subscription to the track with PUBLISH_DONE.
    pub async fn end(&self) -> Result<()> {
        self.writer.end().await
    }

    fn record_outcome(&self, outcome: &WriteOutcome) {
        let (WriteOutcome::Sent(placement) | WriteOutcome::Stopped(placement)) = outcome else {
            return;
        };
        self.last_object_id_plus_one.store(
            placement.location.object_id.saturating_add(1),
            Ordering::Release,
        );
    }

    #[cfg(test)]
    pub(crate) fn set_last_object_id(&self, object_id: u64) {
        self.last_object_id_plus_one
            .store(object_id.saturating_add(1), Ordering::Release);
    }
}

fn next_boundary(last_object_id: Option<u64>, new_group: bool) -> GroupBoundary {
    if new_group || last_object_id.is_some_and(|object_id| object_id >= LAST_OBJECT_IN_GROUP) {
        GroupBoundary::Next
    } else {
        GroupBoundary::Within
    }
}

fn sent_group(outcome: &WriteOutcome) -> Option<u64> {
    match outcome {
        WriteOutcome::Sent(placement) => Some(placement.location.group_id),
        _ => None,
    }
}

