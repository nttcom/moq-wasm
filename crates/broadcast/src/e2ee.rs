use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::Result;
use bytes::Bytes;
use moqt::{
    TrackName, TrackNamespace, Version, client, executor,
    object::{ExtensionHeaders, Location, ObjectStatus},
    publish::{GroupBoundary, OutgoingObject, WriteOutcome},
};
use secure_objects::{
    DerivedTrackKey, FullTrackName, InvalidTrackName, KeyError, KeyId, KeyUsage, NamespaceKeySet,
    ObjectMetadata, PlainObject, ProtectError, ProtectResult, ProtectedObject, TrackBaseKey,
    UnprotectError, UnprotectedObject,
};

const DROPS_CAP_PER_TRACK: usize = 64;
const ROTATION_CHANNEL_CAPACITY: usize = 16;
const LAST_OBJECT_IN_GROUP: u64 = u32::MAX as u64;

type DecryptionFailureMark = (Option<KeyId>, std::mem::Discriminant<UnprotectError>);

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum E2eeError {
    #[error("end-to-end encryption requires MoQT draft-18; the session negotiated {0:?}")]
    UnsupportedMoqtVersion(Version),
    #[error("an end-to-end encrypted broadcast does not accept GroupBoundary::At")]
    GroupBoundaryAt,
    #[error("with_keys must be called before the broadcast registers a track")]
    TracksRegistered,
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

impl KeyRotationNeeded {
    /// Namespace fields as text; invalid UTF-8 is replaced.
    pub fn namespace_fields(&self) -> Vec<String> {
        self.track
            .namespace()
            .fields()
            .iter()
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect()
    }

    /// Track name as text; invalid UTF-8 is replaced.
    pub fn track_name(&self) -> String {
        String::from_utf8_lossy(self.track.track_name().as_bytes()).into_owned()
    }
}

pub fn ensure_draft18(version: Version) -> Result<(), E2eeError> {
    if version == Version::Draft18 {
        Ok(())
    } else {
        Err(E2eeError::UnsupportedMoqtVersion(version))
    }
}

/// Wall-clock microseconds, clamped to >= 1 so an E2EE track never starts at group 0.
pub(crate) fn first_group_id() -> u64 {
    (executor::system_time().as_micros() as u64).max(1)
}

struct KeyState {
    keys: NamespaceKeySet,
    usage: HashMap<(FullTrackName, KeyId), Arc<KeyUsage>>,
    derived: HashMap<(FullTrackName, KeyId), Arc<DerivedTrackKey>>,
    unknown_key_drops: HashMap<FullTrackName, Drops<KeyId>>,
    decryption_failure_drops: HashMap<FullTrackName, Drops<DecryptionFailureMark>>,
    rotation_needed: tokio::sync::broadcast::Sender<KeyRotationNeeded>,
    send_key_changes: tokio::sync::watch::Sender<()>,
}

impl KeyState {
    fn forget_key(&mut self, key_id: KeyId) {
        self.derived.retain(|(_, id), _| *id != key_id);
        self.usage.retain(|(_, id), _| *id != key_id);
        for drops in self.unknown_key_drops.values_mut() {
            drops.counts.remove(&key_id);
        }
        for drops in self.decryption_failure_drops.values_mut() {
            drops.counts.retain(|(id, _), _| *id != Some(key_id));
        }
        self.decryption_failure_drops
            .retain(|_, drops| !drops.counts.is_empty() || drops.overflow > 0);
    }
}

struct Drops<K> {
    counts: HashMap<K, u64>,
    overflow: u64,
}

impl<K> Default for Drops<K> {
    fn default() -> Self {
        Self {
            counts: HashMap::new(),
            overflow: 0,
        }
    }
}

impl<K: Eq + Hash> Drops<K> {
    fn record(&mut self, mark: K) -> bool {
        if let Some(count) = self.counts.get_mut(&mark) {
            *count = count.saturating_add(1);
            return false;
        }
        if self.counts.len() < DROPS_CAP_PER_TRACK {
            self.counts.insert(mark, 1);
            true
        } else {
            self.overflow = self.overflow.saturating_add(1);
            false
        }
    }
}

/// Shared key set for one or more namespaces; clones observe key updates.
#[derive(Clone)]
pub struct NamespaceKeys {
    state: Arc<RwLock<KeyState>>,
}

impl NamespaceKeys {
    pub fn new(send_key_id: KeyId, key: TrackBaseKey) -> Self {
        Self::from_key_set(NamespaceKeySet::new(send_key_id, key))
    }

    pub fn receive_only() -> Self {
        Self::from_key_set(NamespaceKeySet::receive_only())
    }

    fn from_key_set(keys: NamespaceKeySet) -> Self {
        let (rotation_needed, _) = tokio::sync::broadcast::channel(ROTATION_CHANNEL_CAPACITY);
        let (send_key_changes, _) = tokio::sync::watch::channel(());
        Self {
            state: Arc::new(RwLock::new(KeyState {
                keys,
                usage: HashMap::new(),
                derived: HashMap::new(),
                unknown_key_drops: HashMap::new(),
                decryption_failure_drops: HashMap::new(),
                rotation_needed,
                send_key_changes,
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
    /// Replacing key material resets its [`KeyUsage`] counter; re-adding the same key keeps it.
    pub fn add_key(&self, key_id: KeyId, key: TrackBaseKey) {
        let mut state = self.write_state();
        let unchanged = state
            .keys
            .get(key_id)
            .is_some_and(|existing| key_material_eq(existing, &key));
        if unchanged {
            return;
        }
        let active = state
            .keys
            .send_key()
            .is_some_and(|(active_id, _)| active_id == key_id);
        state.forget_key(key_id);
        state.keys.add_key(key_id, key);
        if active {
            state.send_key_changes.send_replace(());
        }
    }

    /// Switches the active send key; fails if `key_id` is not in the set.
    pub fn set_send_key(&self, key_id: KeyId) -> Result<(), KeyError> {
        let mut state = self.write_state();
        let previous = state.keys.send_key().map(|(key_id, _)| key_id);
        state.keys.set_send_key(key_id)?;
        if previous != Some(key_id) {
            state.send_key_changes.send_replace(());
        }
        Ok(())
    }

    /// Removes a retired key; fails if it is the active send key or absent.
    pub fn remove_key(&self, key_id: KeyId) -> Result<(), KeyError> {
        let mut state = self.write_state();
        state.keys.remove_key(key_id)?;
        state.forget_key(key_id);
        Ok(())
    }

    pub fn key_rotation_needed(&self) -> tokio::sync::broadcast::Receiver<KeyRotationNeeded> {
        self.read_state().rotation_needed.subscribe()
    }

    /// Wakes when what this key set encrypts with changes: a new active send
    /// key ID, or new key material for the active send key.
    pub(crate) fn send_key_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.read_state().send_key_changes.subscribe()
    }

    pub(crate) fn protect(
        &self,
        track: &FullTrackName,
        metadata: ObjectMetadata,
        plain: &PlainObject,
    ) -> Result<ProtectResult, ProtectError> {
        let (key_id, cached) = {
            let state = self.read_state();
            let (key_id, _) = state.keys.send_key().ok_or(ProtectError::NoSendKey)?;
            (key_id, cached_derived(&state, track, key_id))
        };
        let (derived, key_id) = match cached {
            Some(derived) => (derived, key_id),
            None => {
                let mut state = self.write_state();
                let (key_id, _) = state.keys.send_key().ok_or(ProtectError::NoSendKey)?;
                let derived =
                    derived_for(&mut state, track, key_id).ok_or(ProtectError::NoSendKey)?;
                (derived, key_id)
            }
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
        let key_id = match secure_objects::key_id(&protected.extension_headers) {
            Ok(key_id) => key_id,
            Err(error) => {
                self.warn_decryption_failure(track, None, &error);
                return Err(error);
            }
        };
        let cached = {
            let state = self.read_state();
            cached_derived(&state, track, key_id)
        };
        let derived = match cached {
            Some(derived) => Some(derived),
            None => {
                let mut state = self.write_state();
                derived_for(&mut state, track, key_id)
            }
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
        match derived.unprotect(metadata, protected) {
            Ok(unprotected) => Ok(unprotected),
            Err(error) => {
                self.warn_decryption_failure(track, Some(key_id), &error);
                Err(error)
            }
        }
    }

    fn warn_decryption_failure(
        &self,
        track: &FullTrackName,
        key_id: Option<KeyId>,
        error: &UnprotectError,
    ) {
        if !self.record_decryption_failure(track, key_id, error) {
            return;
        }
        tracing::warn!(
            %error,
            track_namespace = %track.namespace(),
            track_name = %track.track_name(),
            key_id = key_id.map(KeyId::get),
            "discarded object that could not be decrypted"
        );
    }

    fn record_decryption_failure(
        &self,
        track: &FullTrackName,
        key_id: Option<KeyId>,
        error: &UnprotectError,
    ) -> bool {
        let mut state = self.write_state();
        let drops = state
            .decryption_failure_drops
            .entry(track.clone())
            .or_default();
        let mark = (key_id, std::mem::discriminant(error));
        drops.record(mark)
    }

    fn record_unknown_key(&self, track: &FullTrackName, key_id: KeyId) -> bool {
        let mut state = self.write_state();
        let drops = state.unknown_key_drops.entry(track.clone()).or_default();
        drops.record(key_id)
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

fn cached_derived(
    state: &KeyState,
    track: &FullTrackName,
    key_id: KeyId,
) -> Option<Arc<DerivedTrackKey>> {
    state.derived.get(&(track.clone(), key_id)).cloned()
}

#[derive(Clone)]
pub struct TrackDecryption {
    keys: NamespaceKeys,
    track: FullTrackName,
}

impl TrackDecryption {
    /// Builds a decryptor for `(namespace, track_name)` when `keys` is present;
    /// `None` leaves the track plaintext. Requires MoQT draft-18 with keys.
    pub fn for_track(
        keys: Option<&NamespaceKeys>,
        version: Version,
        namespace: TrackNamespace,
        track_name: TrackName,
    ) -> Result<Option<Self>, E2eeError> {
        let Some(keys) = keys else {
            return Ok(None);
        };
        ensure_draft18(version)?;
        Ok(Some(Self {
            keys: keys.clone(),
            track: FullTrackName::new(namespace, track_name)?,
        }))
    }

    /// Decrypts `object` and flattens its LOC headers. Callers should drop `Err`
    /// objects without resetting the stream; each decryption failure warns once
    /// per `(track, key_id, kind)`. Status objects other than Normal (e.g., End
    /// of Group and End of Track) carry no payload and are not encrypted
    /// (draft-ietf-moq-secure-objects-01 §6.5), so they pass through unchanged;
    /// an empty Normal object is authenticated like any other.
    pub fn try_unprotect(
        &self,
        object: client::ReceivedObject,
    ) -> Result<client::ReceivedObject, UnprotectError> {
        if object
            .status
            .is_some_and(|status| status != ObjectStatus::Normal)
        {
            return Ok(object);
        }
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
        let unprotected = self.keys.unprotect(&self.track, metadata, &protected)?;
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

    /// Passes `object` through without a decryptor; `None` when decryption fails.
    pub fn decrypt(
        decryption: Option<&Self>,
        object: client::ReceivedObject,
    ) -> Option<client::ReceivedObject> {
        match decryption {
            Some(decryption) => decryption.try_unprotect(object).ok(),
            None => Some(object),
        }
    }

    /// Reads from `next` until an object decrypts, skipping objects that fail
    /// decryption (`decryption: None` passes every object through). Returns
    /// `Ok(None)` once `next` returns `Ok(None)`, and the first error `next`
    /// returns without reading further.
    pub async fn next_decrypted<E, Fut>(
        decryption: Option<&Self>,
        mut next: impl FnMut() -> Fut,
    ) -> Result<Option<client::ReceivedObject>, E>
    where
        Fut: Future<Output = Result<Option<client::ReceivedObject>, E>>,
    {
        loop {
            match next().await? {
                Some(object) => {
                    if let Some(object) = Self::decrypt(decryption, object) {
                        return Ok(Some(object));
                    }
                }
                None => return Ok(None),
            }
        }
    }
}

/// Track writer returned by [`crate::Broadcast::publish_track`]; encrypts when
/// the broadcast has keys and rolls over to a new group before `u32::MAX`.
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

    /// Starts a new group when `new_group` is true or `object_id` reached
    /// `u32::MAX`. Returns the group ID if a subscriber took it, else `None`.
    pub async fn write(
        &self,
        payload: Bytes,
        new_group: bool,
        extension_headers: ExtensionHeaders,
    ) -> Result<Option<u64>> {
        let stored = self.last_object_id_plus_one.load(Ordering::Acquire);
        let group = next_boundary(stored.checked_sub(1), new_group);
        let outcome = self
            .context
            .write_track_object(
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

    /// Sends `payload` as its own group. Returns the group ID if a subscriber
    /// took it, else `None`.
    pub async fn write_group(&self, payload: Bytes) -> Result<Option<u64>> {
        let outcome = self
            .context
            .write_track_group(&self.track_name, payload)
            .await?;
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

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use bytes::Bytes;
    use mediapack::{
        AudioConfig,
        loc::{
            self, AUDIO_LEVEL_ID, LocExtension, LocObject, TIMESCALE_ID, TIMESTAMP_ID,
            VIDEO_CONFIG_ID,
        },
        vp8::Vp8Config,
    };
    use moqt::{
        TrackName, Version,
        client::{self, GroupStartOptions, PublishTrackOptions, ReceivedObject, SubscribeOptions},
        fetch::{Fetch, FetchOption},
        object::{ExtensionHeaders, KeyValuePair, Location, ObjectStatus, VariantType},
        publish::{GroupBoundary, OutgoingObject, Retention},
        subscribe::SubscribeOption,
        wire::draft18,
    };
    use msf::{Catalog, KnownPackaging, Track};
    use secure_objects::{
        CipherSuite, FullTrackName, KeyId, ObjectMetadata, PlainObject, TrackBaseKey,
        UnprotectError,
    };

    use super::*;
    use crate::{
        Broadcast, BroadcastReader, CatalogReader,
        broadcast::{AudioDelivery, AudioTrackInfo, VIDEO_TRACK_NAME, VideoTrackInfo},
        cmaf_video::CmafVideo,
        following::{
            CatalogStream, DEFAULT_DELIVERY_TIMEOUT, EventTimelineFollower, TrackFollower,
            TrackStart,
        },
        namespace_path::parse_namespace_path,
        selection::{TrackChoice, VideoChoice},
        test_support::{
            FakePublisher, FakeRelay, TEST_TIMEOUT, capture_logs, connect, video_sample, vp8_config,
        },
    };

    const NAMESPACE: &str = "live/cam";
    const CAPTURE_US: u64 = 1_700_000_000_000_000;

    fn base_key(byte: u8) -> TrackBaseKey {
        TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, &[byte; 16]).unwrap()
    }

    fn keys_with_send_key(id: u64, byte: u8) -> NamespaceKeys {
        NamespaceKeys::new(KeyId::new(id), base_key(byte))
    }

    fn namespace() -> Vec<String> {
        vec!["live".into(), "cam".into()]
    }

    fn full_track_name(namespace: &str, track: &str) -> FullTrackName {
        FullTrackName::new(parse_namespace_path(namespace), TrackName::from(track)).unwrap()
    }

    fn track_decryption(keys: &NamespaceKeys, namespace: &str, track: &str) -> TrackDecryption {
        TrackDecryption::for_track(
            Some(keys),
            Version::Draft18,
            parse_namespace_path(namespace),
            TrackName::from(track),
        )
        .unwrap()
        .unwrap()
    }

    fn metadata(group_id: u64, object_id: u64) -> ObjectMetadata {
        ObjectMetadata {
            location: Location {
                group_id,
                object_id,
            },
            publisher_priority: 128,
        }
    }

    fn received_object(
        group_id: u64,
        object_id: u64,
        extension_headers: ExtensionHeaders,
        payload: Bytes,
    ) -> ReceivedObject {
        ReceivedObject {
            group_id,
            subgroup_id: 0,
            object_id,
            publisher_priority: 128,
            status: None,
            extension_headers,
            payload,
        }
    }

    fn immutable_property_keys(headers: &ExtensionHeaders) -> Vec<u64> {
        let Some(block) = headers.key_value_pairs.iter().find(|pair| pair.key == 0x0B) else {
            return Vec::new();
        };
        let VariantType::Odd(bytes) = &block.value else {
            return Vec::new();
        };
        draft18::decode_properties(bytes.clone())
            .unwrap()
            .into_iter()
            .map(|property| property.key)
            .collect()
    }

    fn key_id_in_headers(headers: &ExtensionHeaders) -> Option<u64> {
        let block = headers
            .key_value_pairs
            .iter()
            .find(|pair| pair.key == 0x0B)?;
        let VariantType::Odd(bytes) = &block.value else {
            return None;
        };
        draft18::decode_properties(bytes.clone())
            .ok()?
            .into_iter()
            .find_map(|property| {
                if property.key == 0x02 {
                    match property.value {
                        VariantType::Even(value) => Some(value),
                        _ => None,
                    }
                } else {
                    None
                }
            })
    }

    fn video_track_info() -> VideoTrackInfo {
        VideoTrackInfo {
            label: "Video".to_string(),
            codec: "avc1.42e01e".to_string(),
            width: 640,
            height: 360,
            config: mediapack::VideoConfig::Vp8(Vp8Config {
                width: 640,
                height: 360,
            }),
            bitrate: None,
            framerate: None,
            still_frame_repeat: None,
            cmaf: true,
            switching_set: VIDEO_TRACK_NAME.to_string(),
            source: VIDEO_TRACK_NAME.to_string(),
            source_audio: Some("audio".to_string()),
            source_audio_delivery: AudioDelivery::Subgroup,
            source_audio_dred: false,
        }
    }

    fn audio_track_info() -> AudioTrackInfo {
        AudioTrackInfo {
            label: "Audio".to_string(),
            config: AudioConfig::Opus {
                sample_rate: 48_000,
                channels: 1,
            },
            cmaf: false,
            switching_set: VIDEO_TRACK_NAME.to_string(),
            source: VIDEO_TRACK_NAME.to_string(),
            delivery: AudioDelivery::Subgroup,
            dred: false,
        }
    }

    async fn encrypted_broadcast(
        relay: &FakeRelay,
        keys: &NamespaceKeys,
    ) -> (Arc<client::Session>, Broadcast) {
        let session = relay.connect().await;
        let broadcast = Broadcast::with_keys(&session, namespace(), keys.clone()).unwrap();
        (session, broadcast)
    }

    async fn client_session(publisher: &FakePublisher) -> Arc<client::Session> {
        Arc::new(client::Session::new(
            Arc::into_inner(connect(&publisher.url).await)
                .expect("the test holds the only reference"),
        ))
    }

    async fn wait_subscribed(publisher: &FakePublisher, track_name: &str) {
        let mut subscribed = publisher
            .origin
            .subscribed(
                &parse_namespace_path(NAMESPACE),
                &TrackName::from(track_name),
            )
            .await;
        tokio::time::timeout(TEST_TIMEOUT, async {
            while !*subscribed.borrow_and_update() {
                subscribed.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn publish_wire_objects(
        publisher: &FakePublisher,
        track_name: &str,
        retention: Retention,
        objects: &[moqt::TrackObject],
    ) {
        let ns = parse_namespace_path(NAMESPACE);
        let track = TrackName::from(track_name);
        publisher
            .origin
            .ensure_track(&ns, &track, 0, retention)
            .await
            .unwrap();
        let mut current_group = None;
        for object in objects {
            let group = if current_group == Some(object.group_id) {
                GroupBoundary::Within
            } else {
                GroupBoundary::At(object.group_id)
            };
            current_group = Some(object.group_id);
            publisher
                .origin
                .write(
                    &ns,
                    &track,
                    OutgoingObject {
                        group,
                        extension_headers: object.extension_headers.clone(),
                        payload: object.payload.clone(),
                    },
                )
                .await
                .unwrap();
        }
    }

    fn follow_start() -> TrackStart {
        TrackStart::LargestObject {
            priority: SubscribeOptions::default().priority,
            delivery_timeout: Some(DEFAULT_DELIVERY_TIMEOUT),
        }
    }

    #[tokio::test]
    async fn with_keys_rejects_draft14_and_accepts_draft18() {
        // Arrange
        let draft14 = FakeRelay::spawn("e2ee-draft14");
        let session14 = draft14.connect().await;
        let keys = keys_with_send_key(1, 1);

        // Act
        let refused = Broadcast::with_keys(&session14, namespace(), keys.clone());

        // Assert
        assert!(matches!(
            refused,
            Err(E2eeError::UnsupportedMoqtVersion(Version::Draft14))
        ));

        // Arrange
        let draft18 = FakeRelay::spawn_draft18("e2ee-draft18");
        let session18 = draft18.connect().await;

        // Act
        let accepted = Broadcast::with_keys(&session18, namespace(), keys);

        // Assert
        assert!(accepted.is_ok(), "{:?}", accepted.err());
    }

    #[test]
    fn key_rotation_names_replace_invalid_utf8() {
        // Arrange
        let track = FullTrackName::new(
            TrackNamespace::from_fields([&b"cam\xff"[..]]),
            TrackName::from(&b"video\xfe"[..]),
        )
        .unwrap();
        let event = KeyRotationNeeded {
            key_id: KeyId::new(1),
            track,
        };

        // Act
        let fields = event.namespace_fields();
        let name = event.track_name();

        // Assert
        assert_eq!(fields, vec!["cam\u{fffd}"]);
        assert_eq!(name, "video\u{fffd}");
    }

    #[test]
    fn status_object_passes_through_track_decryption_unchanged() {
        // Arrange
        let decryption = track_decryption(&keys_with_send_key(1, 1), NAMESPACE, VIDEO_TRACK_NAME);
        let status_object = ReceivedObject {
            group_id: 3,
            subgroup_id: 0,
            object_id: 7,
            publisher_priority: 128,
            status: Some(ObjectStatus::EndOfGroup),
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::new(),
        };

        // Act
        let received = decryption.try_unprotect(status_object.clone()).ok();

        // Assert
        assert_eq!(received, Some(status_object));
    }

    #[test]
    fn empty_normal_object_does_not_pass_through_track_decryption() {
        // Arrange
        let decryption = track_decryption(&keys_with_send_key(1, 1), NAMESPACE, VIDEO_TRACK_NAME);
        let object = ReceivedObject {
            group_id: 3,
            subgroup_id: 0,
            object_id: 7,
            publisher_priority: 128,
            status: Some(ObjectStatus::Normal),
            extension_headers: loc::to_extension_headers(&[LocExtension::varint(
                AUDIO_LEVEL_ID,
                42,
            )]),
            payload: Bytes::new(),
        };

        // Act
        let result = decryption.try_unprotect(object);

        // Assert
        assert!(matches!(result, Err(UnprotectError::MissingKeyId)));

        // Arrange: a valid Key ID header with an empty payload still fails authentication.
        let track = full_track_name(NAMESPACE, VIDEO_TRACK_NAME);
        let protected = keys_with_send_key(1, 1)
            .protect(
                &track,
                metadata(3, 7),
                &PlainObject::plain(Bytes::from_static(b"x")),
            )
            .unwrap()
            .object;
        let object = ReceivedObject {
            group_id: 3,
            subgroup_id: 0,
            object_id: 7,
            publisher_priority: 128,
            status: Some(ObjectStatus::Normal),
            extension_headers: protected.extension_headers,
            payload: Bytes::new(),
        };

        // Act
        let result = decryption.try_unprotect(object);

        // Assert
        assert!(matches!(
            result,
            Err(UnprotectError::AuthenticationFailed { key_id }) if key_id == KeyId::new(1)
        ));
    }

    #[tokio::test]
    async fn next_decrypted_skips_objects_that_fail_to_decrypt() {
        // Arrange
        let keys = keys_with_send_key(1, 1);
        let track = full_track_name(NAMESPACE, VIDEO_TRACK_NAME);
        let decryption = track_decryption(&keys, NAMESPACE, VIDEO_TRACK_NAME);
        let plaintext =
            received_object(1, 0, ExtensionHeaders::default(), Bytes::from_static(b"x"));
        let protected = keys
            .protect(
                &track,
                metadata(1, 1),
                &PlainObject::plain(Bytes::from_static(b"data")),
            )
            .unwrap()
            .object;
        let encrypted = received_object(1, 1, protected.extension_headers, protected.payload);
        let mut objects = [Ok(Some(plaintext)), Ok(Some(encrypted)), Ok(None)].into_iter();

        // Act
        let object = TrackDecryption::next_decrypted::<(), _>(Some(&decryption), || {
            std::future::ready(objects.next().unwrap())
        })
        .await
        .unwrap();

        // Assert
        let object = object.expect("the encrypted object decrypts");
        assert_eq!(object.object_id, 1);
        assert_eq!(object.payload, Bytes::from_static(b"data"));
    }

    #[tokio::test]
    async fn next_decrypted_passes_objects_through_without_decryption() {
        // Arrange
        let plaintext =
            received_object(1, 0, ExtensionHeaders::default(), Bytes::from_static(b"x"));
        let mut objects = [Ok(Some(plaintext))].into_iter();

        // Act
        let object = TrackDecryption::next_decrypted::<(), _>(None, || {
            std::future::ready(objects.next().unwrap())
        })
        .await
        .unwrap();

        // Assert
        let object = object.expect("the object passes through");
        assert_eq!(object.object_id, 0);
        assert_eq!(object.payload, Bytes::from_static(b"x"));
    }

    #[tokio::test]
    async fn next_decrypted_returns_the_reader_error() {
        // Arrange
        let keys = keys_with_send_key(1, 1);
        let decryption = track_decryption(&keys, NAMESPACE, VIDEO_TRACK_NAME);
        let mut objects = [Err("reset")].into_iter();

        // Act
        let result = TrackDecryption::next_decrypted(Some(&decryption), || {
            std::future::ready(objects.next().unwrap())
        })
        .await;

        // Assert
        assert!(matches!(result, Err("reset")));
    }

    #[test]
    fn try_unprotect_reports_why_an_object_is_dropped() {
        // Arrange
        let track = full_track_name(NAMESPACE, VIDEO_TRACK_NAME);
        let decryption = track_decryption(&keys_with_send_key(1, 1), NAMESPACE, VIDEO_TRACK_NAME);
        let plaintext =
            received_object(1, 0, ExtensionHeaders::default(), Bytes::from_static(b"x"));

        // Act
        let missing = decryption.try_unprotect(plaintext.clone());

        // Assert
        assert!(matches!(missing, Err(UnprotectError::MissingKeyId)));
        assert_eq!(TrackDecryption::decrypt(Some(&decryption), plaintext), None);

        // Arrange
        let producer = keys_with_send_key(1, 1);
        let protected = producer
            .protect(
                &track,
                metadata(1, 0),
                &PlainObject::plain(Bytes::from_static(b"x")),
            )
            .unwrap()
            .object;
        let wrong_decryption =
            track_decryption(&keys_with_send_key(1, 2), NAMESPACE, VIDEO_TRACK_NAME);
        let object = received_object(1, 0, protected.extension_headers, protected.payload);

        // Act
        let failed = wrong_decryption.try_unprotect(object);

        // Assert
        assert!(matches!(
            failed,
            Err(UnprotectError::AuthenticationFailed { key_id }) if key_id == KeyId::new(1)
        ));

        // Arrange
        let producer = keys_with_send_key(2, 2);
        let protected = producer
            .protect(
                &track,
                metadata(1, 1),
                &PlainObject::plain(Bytes::from_static(b"x")),
            )
            .unwrap()
            .object;
        let object = received_object(1, 1, protected.extension_headers, protected.payload);

        // Act
        let unknown = decryption.try_unprotect(object);

        // Assert
        assert!(matches!(
            unknown,
            Err(UnprotectError::UnknownKeyId { key_id }) if key_id == KeyId::new(2)
        ));
    }

    #[tokio::test]
    async fn unprotect_restores_flat_loc_headers_and_hides_protected_properties_on_wire() {
        // Arrange
        let keys = keys_with_send_key(7, 7);
        let track = full_track_name(NAMESPACE, "video");
        let extensions = vec![
            LocExtension::varint(TIMESTAMP_ID, CAPTURE_US),
            LocExtension::varint(TIMESCALE_ID, 1_000_000),
            LocExtension::varint(AUDIO_LEVEL_ID, 42),
            LocExtension::bytes(VIDEO_CONFIG_ID, Bytes::from_static(&[1, 2, 3])),
        ];
        let plain = PlainObject::from_loc(
            loc::to_extension_headers(&extensions),
            Bytes::from_static(b"payload"),
        );
        let mut protected = keys
            .protect(&track, metadata(CAPTURE_US, 3), &plain)
            .unwrap()
            .object;

        // Assert: wire 0x0B carries Key ID and immutable timing only
        assert_eq!(
            immutable_property_keys(&protected.extension_headers),
            vec![0x02, 0x08, 0x10]
        );
        assert_eq!(key_id_in_headers(&protected.extension_headers), Some(7));
        assert!(
            protected
                .extension_headers
                .key_value_pairs
                .iter()
                .all(|pair| pair.key != AUDIO_LEVEL_ID && pair.key != VIDEO_CONFIG_ID)
        );

        // A relay appends a mutable AUDIO_LEVEL that must not shadow the decrypted one
        protected
            .extension_headers
            .key_value_pairs
            .push(KeyValuePair {
                key: AUDIO_LEVEL_ID,
                value: VariantType::Even(1),
            });

        // Act
        let decrypted = track_decryption(&keys, NAMESPACE, "video")
            .try_unprotect(received_object(
                CAPTURE_US,
                3,
                protected.extension_headers.clone(),
                protected.payload.clone(),
            ))
            .unwrap();

        // Assert: flat headers restore the decrypted LOC properties and drop Key ID
        assert!(decrypted_headers_have_no_key_id(
            &decrypted.extension_headers
        ));
        let loc = LocObject {
            extensions: loc::from_extension_headers(&decrypted.extension_headers),
            payload: Bytes::new(),
        };
        assert_eq!(
            loc.timestamp(),
            Some(mediapack::Timestamp::from_micros(CAPTURE_US))
        );
        assert_eq!(loc.audio_level().map(|level| level.level), Some(42));
        assert_eq!(loc.video_config(), Some(Bytes::from_static(&[1, 2, 3])));
        assert_eq!(decrypted.payload, Bytes::from_static(b"payload"));
    }

    fn decrypted_headers_have_no_key_id(headers: &ExtensionHeaders) -> bool {
        headers
            .key_value_pairs
            .iter()
            .all(|pair| pair.key != 0x02 && pair.key != 0x0B)
    }

    #[tokio::test]
    async fn unknown_key_warns_once_and_counts_later_drops() {
        // Arrange
        let producer = keys_with_send_key(2, 2);
        let receiver = NamespaceKeys::receive_only();
        receiver.add_key(KeyId::new(1), base_key(1));
        let track = full_track_name(NAMESPACE, "video");
        let protected = producer
            .protect(
                &track,
                metadata(10, 0),
                &PlainObject::plain(Bytes::from_static(b"data")),
            )
            .unwrap()
            .object;
        let object = received_object(10, 0, protected.extension_headers, protected.payload);
        let (logs, _guard) = capture_logs(tracing::Level::WARN);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");

        // Act
        let first = decryption.try_unprotect(object.clone());
        let second = decryption.try_unprotect(object);

        // Assert
        assert!(matches!(
            first,
            Err(UnprotectError::UnknownKeyId { key_id }) if key_id == KeyId::new(2)
        ));
        assert!(matches!(
            second,
            Err(UnprotectError::UnknownKeyId { key_id }) if key_id == KeyId::new(2)
        ));
        assert_eq!(receiver.unknown_key_drop_count(&track, KeyId::new(2)), 2);
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object with unknown key id").count(),
            1,
            "{text}"
        );
        assert!(text.contains("key_id=2"), "{text}");
    }

    #[tokio::test]
    async fn wrong_key_warns_once_per_failure_kind_and_key_id() {
        // Arrange
        let producer = keys_with_send_key(1, 1);
        let receiver = keys_with_send_key(1, 2);
        let track = full_track_name(NAMESPACE, "video");
        let protected = producer
            .protect(
                &track,
                metadata(10, 0),
                &PlainObject::plain(Bytes::from_static(b"data")),
            )
            .unwrap()
            .object;
        let object = received_object(10, 0, protected.extension_headers, protected.payload);
        let (logs, _guard) = capture_logs(tracing::Level::WARN);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");

        // Act
        let first = decryption.try_unprotect(object.clone());
        let second = decryption.try_unprotect(object);

        // Assert
        assert!(matches!(
            first,
            Err(UnprotectError::AuthenticationFailed { key_id }) if key_id == KeyId::new(1)
        ));
        assert!(matches!(
            second,
            Err(UnprotectError::AuthenticationFailed { key_id }) if key_id == KeyId::new(1)
        ));
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object that could not be decrypted")
                .count(),
            1,
            "{text}"
        );
        assert!(text.contains("key_id=1"), "{text}");
    }

    #[tokio::test]
    async fn plaintext_object_with_keys_warns_once() {
        // Arrange
        let receiver = keys_with_send_key(1, 1);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");
        let plaintext =
            received_object(10, 0, ExtensionHeaders::default(), Bytes::from_static(b"x"));
        let (logs, _guard) = capture_logs(tracing::Level::WARN);

        // Act
        let first = decryption.try_unprotect(plaintext.clone());
        let second = decryption.try_unprotect(plaintext);

        // Assert
        assert!(matches!(first, Err(UnprotectError::MissingKeyId)));
        assert!(matches!(second, Err(UnprotectError::MissingKeyId)));
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object that could not be decrypted")
                .count(),
            1,
            "{text}"
        );
        assert!(!text.contains("key_id="), "{text}");
    }

    #[tokio::test]
    async fn an_authentication_failure_warns_after_64_unknown_keys() {
        // Arrange
        let receiver = keys_with_send_key(1, 1);
        let track = full_track_name(NAMESPACE, "video");
        let (logs, _guard) = capture_logs(tracing::Level::WARN);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");
        for id in 0..64u64 {
            let producer = keys_with_send_key(id + 100, 1);
            let protected = producer
                .protect(
                    &track,
                    metadata(1, id),
                    &PlainObject::plain(Bytes::from_static(b"x")),
                )
                .unwrap()
                .object;
            assert!(
                decryption
                    .try_unprotect(received_object(
                        1,
                        id,
                        protected.extension_headers,
                        protected.payload
                    ))
                    .is_err()
            );
        }
        let producer = keys_with_send_key(1, 2);
        let protected = producer
            .protect(
                &track,
                metadata(1, 64),
                &PlainObject::plain(Bytes::from_static(b"y")),
            )
            .unwrap()
            .object;

        // Act
        let result = decryption.try_unprotect(received_object(
            1,
            64,
            protected.extension_headers,
            protected.payload,
        ));

        // Assert
        assert!(matches!(
            result,
            Err(UnprotectError::AuthenticationFailed { key_id }) if key_id == KeyId::new(1)
        ));
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object with unknown key id").count(),
            64,
            "{text}"
        );
        assert_eq!(
            text.matches("discarded object that could not be decrypted")
                .count(),
            1,
            "{text}"
        );
    }

    #[tokio::test]
    async fn replacing_or_removing_a_key_forgets_decryption_failure_marks() {
        // Arrange
        let producer = keys_with_send_key(1, 1);
        let receiver = NamespaceKeys::receive_only();
        receiver.add_key(KeyId::new(1), base_key(2));
        let track = full_track_name(NAMESPACE, "video");
        let protected = producer
            .protect(
                &track,
                metadata(10, 0),
                &PlainObject::plain(Bytes::from_static(b"data")),
            )
            .unwrap()
            .object;
        let object = received_object(10, 0, protected.extension_headers, protected.payload);
        let (logs, _guard) = capture_logs(tracing::Level::WARN);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");
        assert!(decryption.try_unprotect(object.clone()).is_err());

        // Act: replace the key, fail again, then remove and re-add it and fail again
        receiver.add_key(KeyId::new(1), base_key(3));
        assert!(decryption.try_unprotect(object.clone()).is_err());
        receiver.remove_key(KeyId::new(1)).unwrap();
        receiver.add_key(KeyId::new(1), base_key(4));
        let result = decryption.try_unprotect(object);

        // Assert
        assert!(matches!(
            result,
            Err(UnprotectError::AuthenticationFailed { key_id }) if key_id == KeyId::new(1)
        ));
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object that could not be decrypted")
                .count(),
            3,
            "{text}"
        );
    }

    fn object_under(keys: &NamespaceKeys, object_id: u64) -> client::ReceivedObject {
        let protected = keys
            .protect(
                &full_track_name(NAMESPACE, "video"),
                metadata(10, object_id),
                &PlainObject::plain(Bytes::from_static(b"data")),
            )
            .unwrap()
            .object;
        received_object(
            10,
            object_id,
            protected.extension_headers,
            protected.payload,
        )
    }

    #[test]
    fn a_removed_key_stops_decrypting_and_only_a_spare_key_can_be_removed() {
        // Arrange: the receiver has decrypted with its spare key once
        let receiver = keys_with_send_key(2, 2);
        receiver.add_key(KeyId::new(1), base_key(1));
        let object = object_under(&keys_with_send_key(1, 1), 0);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");
        assert!(decryption.try_unprotect(object.clone()).is_ok());

        // Act
        let send_key = receiver.remove_key(KeyId::new(2));
        let absent = receiver.remove_key(KeyId::new(9));
        let spare = receiver.remove_key(KeyId::new(1));

        // Assert
        assert!(send_key.is_err());
        assert!(absent.is_err());
        assert!(spare.is_ok());
        assert!(matches!(
            decryption.try_unprotect(object),
            Err(UnprotectError::UnknownKeyId { key_id }) if key_id == KeyId::new(1)
        ));
    }

    #[test]
    fn only_new_key_material_restarts_the_usage_count() {
        // Arrange: one more object reaches the rotation threshold
        let track = full_track_name(NAMESPACE, "video");
        let suite = CipherSuite::Aes128GcmSha256_128;
        let payload = Bytes::from_static(b"12345678");
        let threshold = suite.max_encrypted_blocks() / 4 * 3;
        let almost = threshold - suite.encrypted_blocks(1 + payload.len());
        let re_added = keys_with_send_key(1, 1);
        let replaced = keys_with_send_key(1, 1);
        for keys in [&re_added, &replaced] {
            keys.seed_usage_for_test(&track, KeyId::new(1), almost);
        }

        // Act
        re_added.add_key(KeyId::new(1), base_key(1));
        replaced.add_key(KeyId::new(1), base_key(2));
        let [re_added, replaced] = [re_added, replaced].map(|keys| {
            keys.protect(&track, metadata(1, 0), &PlainObject::plain(payload.clone()))
                .unwrap()
                .key_rotation_needed
        });

        // Assert
        assert!(re_added);
        assert!(!replaced);
    }

    #[test]
    fn removing_a_key_keeps_the_decryption_failure_marks_of_other_keys() {
        // Arrange: both keys of the receiver fail to authenticate once
        let receiver = NamespaceKeys::receive_only();
        receiver.add_key(KeyId::new(1), base_key(9));
        receiver.add_key(KeyId::new(2), base_key(9));
        let first = object_under(&keys_with_send_key(1, 1), 0);
        let second = object_under(&keys_with_send_key(2, 2), 1);
        let (logs, _guard) = capture_logs(tracing::Level::WARN);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");
        assert!(decryption.try_unprotect(first).is_err());
        assert!(decryption.try_unprotect(second.clone()).is_err());

        // Act
        receiver.remove_key(KeyId::new(1)).unwrap();
        assert!(decryption.try_unprotect(second).is_err());

        // Assert: the second key is not warned about again
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object that could not be decrypted")
                .count(),
            2,
            "{text}"
        );
    }

    #[tokio::test]
    async fn unknown_key_warnings_stop_at_64_keys_per_track() {
        // Arrange
        let receiver = NamespaceKeys::receive_only();
        let track = full_track_name(NAMESPACE, "video");
        let (logs, _guard) = capture_logs(tracing::Level::WARN);
        let decryption = track_decryption(&receiver, NAMESPACE, "video");

        // Act
        for id in 0..70u64 {
            let producer = keys_with_send_key(id + 100, 1);
            let protected = producer
                .protect(
                    &track,
                    metadata(1, id),
                    &PlainObject::plain(Bytes::from_static(b"x")),
                )
                .unwrap()
                .object;
            let object = received_object(1, id, protected.extension_headers, protected.payload);
            assert!(decryption.try_unprotect(object).is_err());
        }

        // Assert
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object with unknown key id").count(),
            64,
            "{text}"
        );
        assert_eq!(receiver.unknown_key_overflow_count(&track), 6);
    }

    #[tokio::test]
    async fn encrypted_broadcast_debug_logs_omit_the_catalog() {
        // Arrange: a DEBUG log subscriber installed before the broadcast is created
        let (logs, _guard) = capture_logs(tracing::Level::DEBUG);
        let mut relay = FakeRelay::spawn_draft18("e2ee-catalog-log");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;

        // Act
        broadcast
            .update_audio_catalog("audio", audio_track_info())
            .await
            .unwrap();
        relay.received_catalogs().await;

        // Assert: the catalog JSON is not logged, while the catalog sent line remains
        let text = logs.text();
        assert!(text.contains("catalog sent"), "{text}");
        assert!(!text.contains("\"tracks\""), "{text}");
    }

    #[tokio::test]
    async fn encrypted_broadcast_serves_catalog_and_audio_to_broadcast_reader() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-reader");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast
            .update_audio_catalog("audio", audio_track_info())
            .await
            .unwrap();
        let catalogs = relay.received_catalogs().await;
        let catalog_object = catalogs
            .into_iter()
            .max_by_key(|object| object.group_id)
            .expect("a catalog must arrive");

        // Act: the wire catalog decrypts with the shared keys
        let decrypted_catalog = track_decryption(&keys, NAMESPACE, msf::CATALOG_TRACK_NAME)
            .try_unprotect(catalog_object.clone().into())
            .unwrap();
        let catalog = Catalog::parse(&decrypted_catalog.payload).unwrap();

        // Assert: the relay only saw Key ID and ciphertext
        assert!(secure_objects::key_id(&catalog_object.extension_headers).is_ok());
        assert_eq!(
            key_id_in_headers(&catalog_object.extension_headers),
            Some(1)
        );
        assert!(!String::from_utf8_lossy(&catalog_object.payload).contains("tracks"));
        assert!(catalog.tracks.iter().any(|track| track.name == "audio"));

        // Act: the audio wire object carries the encrypted AUDIO_LEVEL
        let extensions = vec![
            LocExtension::varint(TIMESTAMP_ID, CAPTURE_US),
            LocExtension::varint(AUDIO_LEVEL_ID, 42),
        ];
        broadcast
            .send_object(
                "audio",
                OutgoingObject {
                    group: GroupBoundary::Next,
                    extension_headers: loc::to_extension_headers(&extensions),
                    payload: Bytes::from_static(b"opus"),
                },
            )
            .await
            .unwrap();
        let wire = relay.first_track_object("audio").await;
        assert_eq!(key_id_in_headers(&wire.extension_headers), Some(1));
        assert!(
            wire.extension_headers
                .key_value_pairs
                .iter()
                .all(|pair| pair.key != AUDIO_LEVEL_ID)
        );

        // Arrange: a draft-18 publisher serves the relay's ciphertext unchanged
        let publisher = FakePublisher::spawn_draft18("e2ee-reader-subscriber");
        let ns = parse_namespace_path(NAMESPACE);
        let audio_track = TrackName::from("audio");
        publisher
            .origin
            .ensure_track(&ns, &audio_track, 0, Retention::For(TEST_TIMEOUT))
            .await
            .unwrap();
        publish_wire_objects(
            &publisher,
            "catalog",
            Retention::NewestOnly,
            &[catalog_object],
        )
        .await;
        let session = client_session(&publisher).await;
        let mut reader = tokio::time::timeout(
            TEST_TIMEOUT,
            BroadcastReader::run_with_subscriber(
                session.subscriber(),
                NAMESPACE,
                TrackChoice {
                    video: VideoChoice::Off,
                    ..TrackChoice::default()
                },
                Some(keys.clone()),
            ),
        )
        .await
        .expect("the catalog resolves")
        .unwrap();

        // Act: publish the captured audio object after the reader subscribed
        publisher
            .origin
            .write(
                &ns,
                &audio_track,
                OutgoingObject {
                    group: GroupBoundary::At(wire.group_id),
                    extension_headers: wire.extension_headers,
                    payload: wire.payload,
                },
            )
            .await
            .unwrap();
        let sample = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                if let mediapack::MediaEvent::Audio(sample) =
                    reader.next_event().await.expect("the track ends")
                {
                    return sample;
                }
            }
        })
        .await
        .expect("the audio arrives");

        // Assert
        assert_eq!(sample.data, Bytes::from_static(b"opus"));
        assert_eq!(sample.audio_level.map(|level| level.level), Some(42));
    }

    #[tokio::test]
    async fn encrypted_broadcast_catalog_is_read_by_following_catalog_stream() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-follow-catalog");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast
            .update_audio_catalog("audio", audio_track_info())
            .await
            .unwrap();
        let catalogs = relay.received_catalogs().await;
        let wire = catalogs
            .into_iter()
            .max_by_key(|object| object.group_id)
            .expect("a catalog must arrive");
        assert!(secure_objects::key_id(&wire.extension_headers).is_ok());

        // Arrange: a draft-18 publisher serves the relay's ciphertext unchanged
        let publisher = FakePublisher::spawn_draft18("e2ee-follow-catalog-reader");
        publish_wire_objects(&publisher, "catalog", Retention::NewestOnly, &[wire]).await;
        let session = client_session(&publisher).await;

        // Act
        let mut stream = CatalogStream::open(&session, &namespace(), None, Some(keys))
            .await
            .unwrap();
        let catalog = tokio::time::timeout(TEST_TIMEOUT, stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Assert
        assert!(catalog.tracks.iter().any(|track| track.name == "audio"));
    }

    #[tokio::test]
    async fn a_send_key_change_resends_the_catalog_under_the_new_key() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-rotation-catalog");
        let keys = NamespaceKeys::new(KeyId::new(1), base_key(1));
        keys.add_key(KeyId::new(2), base_key(2));
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        let first = relay.received_catalogs().await;
        assert!(
            first
                .iter()
                .any(|object| key_id_in_headers(&object.extension_headers) == Some(1))
        );

        // Act: the sender switches to key 2 and a receiver holds only key 2
        keys.set_send_key(KeyId::new(2)).unwrap();
        let resent = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let object = relay
                    .catalog_objects
                    .recv()
                    .await
                    .expect("the catalog channel stays open");
                if key_id_in_headers(&object.extension_headers) == Some(2) {
                    return object;
                }
            }
        })
        .await
        .expect("a catalog sealed with the new send key must arrive");
        let receiver = NamespaceKeys::receive_only();
        receiver.add_key(KeyId::new(2), base_key(2));
        let publisher = FakePublisher::spawn_draft18("e2ee-rotation-catalog-reader");
        publish_wire_objects(&publisher, "catalog", Retention::NewestOnly, &[resent]).await;
        let session = client_session(&publisher).await;
        let mut stream = CatalogStream::open(&session, &namespace(), None, Some(receiver))
            .await
            .unwrap();

        // Assert
        let catalog = tokio::time::timeout(TEST_TIMEOUT, stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            catalog
                .tracks
                .iter()
                .any(|track| track.name == VIDEO_TRACK_NAME)
        );
    }

    #[tokio::test]
    async fn send_key_changes_reports_only_a_new_active_key() {
        // Arrange
        let keys = NamespaceKeys::new(KeyId::new(1), base_key(1));
        let mut changes = keys.send_key_changes();

        // Act / Assert: a spare key, the same bytes, and the same send key stay quiet
        keys.add_key(KeyId::new(2), base_key(2));
        assert!(!changes.has_changed().unwrap());
        keys.add_key(KeyId::new(1), base_key(1));
        assert!(!changes.has_changed().unwrap());
        keys.set_send_key(KeyId::new(1)).unwrap();
        assert!(!changes.has_changed().unwrap());

        // Act / Assert: another send key, then new bytes for the active key
        keys.set_send_key(KeyId::new(2)).unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        keys.set_send_key(KeyId::new(2)).unwrap();
        assert!(!changes.has_changed().unwrap());
        keys.add_key(KeyId::new(2), base_key(3));
        assert!(changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn encrypted_broadcast_media_is_read_by_following_track_follower() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-follow-track");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        relay.received_catalogs().await;
        let extensions = vec![
            LocExtension::varint(TIMESTAMP_ID, CAPTURE_US),
            LocExtension::bytes(VIDEO_CONFIG_ID, Bytes::from_static(&[1, 2, 3])),
        ];
        broadcast
            .send_object(
                VIDEO_TRACK_NAME,
                OutgoingObject {
                    group: GroupBoundary::Next,
                    extension_headers: loc::to_extension_headers(&extensions),
                    payload: Bytes::from_static(b"frame"),
                },
            )
            .await
            .unwrap();
        let wire = tokio::time::timeout(TEST_TIMEOUT, relay.video_objects.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(key_id_in_headers(&wire.extension_headers), Some(1));
        assert!(
            wire.extension_headers
                .key_value_pairs
                .iter()
                .all(|pair| pair.key != VIDEO_CONFIG_ID)
        );

        // Arrange: replay the captured ciphertext to a draft-18 publisher
        let publisher = FakePublisher::spawn_draft18("e2ee-follow-track-reader");
        let ns = parse_namespace_path(NAMESPACE);
        let track = TrackName::from(VIDEO_TRACK_NAME);
        publisher
            .origin
            .ensure_track(&ns, &track, 0, Retention::For(TEST_TIMEOUT))
            .await
            .unwrap();
        let session = client_session(&publisher).await;
        let mut follower =
            TrackFollower::new(session, namespace(), VIDEO_TRACK_NAME, follow_start())
                .with_keys(keys)
                .unwrap();

        // Act: subscribe, then publish the captured ciphertext
        let object = tokio::time::timeout(TEST_TIMEOUT, async {
            let write = async {
                wait_subscribed(&publisher, VIDEO_TRACK_NAME).await;
                publisher
                    .origin
                    .write(
                        &ns,
                        &track,
                        OutgoingObject {
                            group: GroupBoundary::At(wire.group_id),
                            extension_headers: wire.extension_headers.clone(),
                            payload: wire.payload.clone(),
                        },
                    )
                    .await
                    .unwrap();
            };
            tokio::join!(follower.next(), write).0
        })
        .await
        .expect("the object arrives");

        // Assert
        assert_eq!(object.payload, Bytes::from_static(b"frame"));
        let loc = LocObject {
            extensions: loc::from_extension_headers(&object.extension_headers),
            payload: Bytes::new(),
        };
        assert_eq!(
            loc.timestamp(),
            Some(mediapack::Timestamp::from_micros(CAPTURE_US))
        );
        assert_eq!(loc.video_config(), Some(Bytes::from_static(&[1, 2, 3])));
    }

    #[tokio::test]
    async fn encrypted_broadcast_event_timeline_is_read_by_following_event_timeline_follower() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-follow-events");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        let retention = Retention::For(TEST_TIMEOUT);
        broadcast
            .offer_event_timeline(
                Track::new("events", KnownPackaging::EventTimeline, true),
                128,
                retention,
            )
            .await
            .unwrap();
        let writer = broadcast
            .publish_track(
                "events",
                PublishTrackOptions {
                    retention,
                    ..PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        writer
            .write(Bytes::from_static(b"[]"), true, ExtensionHeaders::default())
            .await
            .unwrap();
        writer
            .write(
                Bytes::from_static(br#"[{"T":1,"data":"a"}]"#),
                false,
                ExtensionHeaders::default(),
            )
            .await
            .unwrap();
        let wire_objects = relay.track_objects("events", 2).await;
        assert!(
            wire_objects
                .iter()
                .all(|object| key_id_in_headers(&object.extension_headers) == Some(1))
        );
        assert!(
            wire_objects
                .iter()
                .all(|object| !String::from_utf8_lossy(&object.payload).contains("data"))
        );

        // Arrange: replay ciphertext to a draft-18 publisher
        let publisher = FakePublisher::spawn_draft18("e2ee-follow-events-reader");
        publish_wire_objects(&publisher, "events", retention, &wire_objects).await;
        let session = client_session(&publisher).await;
        let mut follower = EventTimelineFollower::new(
            session,
            namespace(),
            "events",
            GroupStartOptions::default().priority,
            None,
        )
        .with_keys(keys)
        .unwrap();

        // Act
        let record = tokio::time::timeout(TEST_TIMEOUT, follower.next())
            .await
            .unwrap();

        // Assert
        assert_eq!(record, serde_json::json!({"T": 1, "data": "a"}));
    }

    #[tokio::test]
    async fn an_offered_priority_change_decrypts_on_an_open_subscription() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-offer-priority-live");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        let retention = Retention::For(TEST_TIMEOUT);
        broadcast
            .offer_event_timeline(
                Track::new("events", KnownPackaging::EventTimeline, true),
                200,
                retention,
            )
            .await
            .unwrap();
        broadcast
            .offer_event_timeline(
                Track::new("events", KnownPackaging::EventTimeline, true),
                100,
                retention,
            )
            .await
            .unwrap();
        let payload = Bytes::from_static(br#"[{"T":2}]"#);

        // Act
        broadcast
            .send_object(
                "events",
                OutgoingObject::plain(GroupBoundary::Next, payload.clone()),
            )
            .await
            .unwrap();
        let object = relay.first_track_object("events").await;
        let received = track_decryption(&keys, NAMESPACE, "events")
            .try_unprotect(object.into())
            .unwrap();

        // Assert
        assert_eq!(received.publisher_priority, 100);
        assert_eq!(received.payload, payload);
    }

    #[tokio::test]
    async fn an_offered_priority_change_decrypts_on_fetched_objects() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-offer-priority-fetch");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        let retention = Retention::For(TEST_TIMEOUT);
        broadcast
            .offer_event_timeline(
                Track::new("events", KnownPackaging::EventTimeline, true),
                200,
                retention,
            )
            .await
            .unwrap();
        for (group, payload) in [
            (GroupBoundary::Next, &b"a"[..]),
            (GroupBoundary::Within, &b"b"[..]),
        ] {
            broadcast
                .send_object(
                    "events",
                    OutgoingObject::plain(group, Bytes::copy_from_slice(payload)),
                )
                .await
                .unwrap();
        }
        broadcast
            .offer_event_timeline(
                Track::new("events", KnownPackaging::EventTimeline, true),
                100,
                retention,
            )
            .await
            .unwrap();
        let relay_session = relay.session().await;

        // Act
        let objects = tokio::time::timeout(TEST_TIMEOUT, async {
            let mut subscriber = relay_session.subscriber();
            let handle = subscriber
                .fetch(
                    parse_namespace_path(NAMESPACE),
                    TrackName::from("events"),
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    Location {
                        group_id: u64::MAX,
                        object_id: 0,
                    },
                    FetchOption::default(),
                )
                .await
                .unwrap();
            let mut receiver = subscriber.accept_fetch_receiver(&handle).await.unwrap();
            let mut objects = Vec::new();
            while let Fetch::Object(object) = receiver.receive().await.unwrap() {
                objects.push(object);
            }
            objects
        })
        .await
        .expect("the FETCH must be answered");

        // Assert
        assert_eq!(objects.len(), 2);
        for object in objects {
            assert_eq!(
                track_decryption(&keys, NAMESPACE, "events")
                    .try_unprotect(object.into())
                    .unwrap()
                    .publisher_priority,
                200
            );
        }
    }

    #[tokio::test]
    async fn encrypted_send_group_protects_its_payload() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-send-group");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast
            .offer_event_timeline(
                Track::new("events", KnownPackaging::EventTimeline, true),
                128,
                Retention::For(TEST_TIMEOUT),
            )
            .await
            .unwrap();
        relay.received_catalogs().await;
        let payload = Bytes::from_static(br#"[{"T":2}]"#);

        // Act
        broadcast
            .send_group("events", payload.clone())
            .await
            .unwrap();
        let wire = relay.first_track_object("events").await;

        // Assert
        assert_eq!(key_id_in_headers(&wire.extension_headers), Some(1));
        let decrypted = track_decryption(&keys, NAMESPACE, "events")
            .try_unprotect(wire.into())
            .unwrap();
        assert_eq!(decrypted.payload, payload);
    }

    #[tokio::test]
    async fn sequential_publishers_with_the_same_key_do_not_reuse_locations() {
        // Arrange
        let keys = keys_with_send_key(1, 1);
        let mut first_relay = FakeRelay::spawn_draft18("e2ee-sequential-a");
        let (_first_session, first_broadcast) = encrypted_broadcast(&first_relay, &keys).await;
        first_broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        first_broadcast
            .send_object(
                VIDEO_TRACK_NAME,
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"a")),
            )
            .await
            .unwrap();
        let first_catalog = first_relay
            .received_catalogs()
            .await
            .into_iter()
            .max_by_key(|object| object.group_id)
            .expect("a catalog must arrive");
        let first_video = tokio::time::timeout(TEST_TIMEOUT, first_relay.video_objects.recv())
            .await
            .unwrap()
            .unwrap();

        // Act: a second publisher session with the same key and namespace
        let mut second_relay = FakeRelay::spawn_draft18("e2ee-sequential-b");
        let (_second_session, second_broadcast) = encrypted_broadcast(&second_relay, &keys).await;
        second_broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        second_broadcast
            .send_object(
                VIDEO_TRACK_NAME,
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"b")),
            )
            .await
            .unwrap();
        let second_catalog = second_relay
            .received_catalogs()
            .await
            .into_iter()
            .max_by_key(|object| object.group_id)
            .expect("a catalog must arrive");
        let second_video = tokio::time::timeout(TEST_TIMEOUT, second_relay.video_objects.recv())
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_ne!(first_catalog.group_id, 0);
        assert_ne!(second_catalog.group_id, first_catalog.group_id);
        assert_ne!(first_video.group_id, 0);
        assert!(
            second_video.group_id > first_video.group_id,
            "{} <= {}",
            second_video.group_id,
            first_video.group_id
        );
        assert!(
            (first_catalog.group_id, first_catalog.object_id)
                != (second_catalog.group_id, second_catalog.object_id)
        );
        assert!(
            (first_video.group_id, first_video.object_id)
                != (second_video.group_id, second_video.object_id)
        );
    }

    #[tokio::test]
    async fn public_send_object_rejects_at_while_aligned_send_encrypts_it() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-at");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        relay.received_catalogs().await;
        let group_id = CAPTURE_US;

        // Act: public send_object refuses At
        let refused = broadcast
            .send_object(
                VIDEO_TRACK_NAME,
                OutgoingObject::plain(GroupBoundary::At(group_id), Bytes::from_static(b"frame")),
            )
            .await;

        // Assert
        let error = refused.expect_err("At is rejected on an encrypted broadcast");
        assert!(
            matches!(
                error.downcast_ref::<E2eeError>(),
                Some(E2eeError::GroupBoundaryAt)
            ),
            "{error:?}"
        );

        // Act: the internal aligned send accepts the aligned group ID
        broadcast
            .send_aligned_object(
                VIDEO_TRACK_NAME,
                OutgoingObject::plain(GroupBoundary::At(group_id), Bytes::from_static(b"frame")),
            )
            .await
            .unwrap();
        let wire = tokio::time::timeout(TEST_TIMEOUT, relay.video_objects.recv())
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(wire.group_id, group_id);
        let decrypted = track_decryption(&keys, NAMESPACE, VIDEO_TRACK_NAME)
            .try_unprotect(wire.into())
            .unwrap();
        assert_eq!(decrypted.payload, Bytes::from_static(b"frame"));

        // Arrange: a plaintext broadcast still accepts At
        let plain_relay = FakeRelay::spawn("e2ee-plain-at");
        let plain_session = plain_relay.connect().await;
        let plain = Broadcast::new(&plain_session, namespace());

        // Act / Assert
        assert!(
            plain
                .send_object(
                    VIDEO_TRACK_NAME,
                    OutgoingObject::plain(GroupBoundary::At(7), Bytes::from_static(b"frame")),
                )
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn broadcast_track_writer_rolls_over_past_u32_max() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-rollover");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast.announce().await.unwrap();
        let writer = broadcast
            .publish_track(
                "events",
                PublishTrackOptions {
                    publish: true,
                    ..PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        writer.set_last_object_id(u64::from(u32::MAX));

        // Act: the next Within write opens a new group
        let first_group = writer
            .write(Bytes::from_static(b"a"), false, ExtensionHeaders::default())
            .await
            .unwrap();
        let second_group = writer
            .write(Bytes::from_static(b"b"), false, ExtensionHeaders::default())
            .await
            .unwrap();
        let objects = relay.track_objects("events", 2).await;

        // Assert
        assert!(first_group.is_some());
        assert_eq!(second_group, first_group);
        let group_id = first_group.unwrap();
        assert_ne!(group_id, 0);
        assert_eq!(
            objects
                .iter()
                .map(|object| (object.group_id, object.object_id))
                .collect::<Vec<_>>(),
            vec![(group_id, 0), (group_id, 1)]
        );
        let decryption = track_decryption(&keys, NAMESPACE, "events");
        for (object, expected) in objects.into_iter().zip([b"a".as_slice(), b"b".as_slice()]) {
            let decrypted = decryption.try_unprotect(object.into()).unwrap();
            assert_eq!(decrypted.payload, Bytes::copy_from_slice(expected));
        }
    }

    #[tokio::test]
    async fn write_group_returns_the_group_each_payload_reaches_the_relay_in() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-write-group");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast.announce().await.unwrap();
        let writer = broadcast
            .publish_track(
                "events",
                PublishTrackOptions {
                    publish: true,
                    ..PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();

        // Act
        let first = writer.write_group(Bytes::from_static(b"a")).await.unwrap();
        let second = writer.write_group(Bytes::from_static(b"b")).await.unwrap();
        let mut groups: Vec<_> = relay
            .track_objects("events", 2)
            .await
            .iter()
            .map(|object| Some(object.group_id))
            .collect();

        // Assert
        groups.sort();
        assert_eq!(groups, [first, second]);
    }

    #[tokio::test]
    async fn a_broadcast_with_keys_decrypts_another_track() {
        // Arrange
        let relay = FakeRelay::spawn_draft18("e2ee-track-decryption");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        let object = object_under(&keys, 0);

        // Act
        let decryption = broadcast
            .track_decryption(parse_namespace_path(NAMESPACE), TrackName::from("video"))
            .unwrap()
            .expect("the broadcast has keys");

        // Assert
        assert_eq!(
            decryption.try_unprotect(object).unwrap().payload,
            Bytes::from_static(b"data")
        );
    }

    #[tokio::test]
    async fn a_write_after_end_does_not_revive_the_track() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-writer-after-end");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        let writer = broadcast
            .publish_track(
                "events",
                PublishTrackOptions {
                    retention: Retention::For(TEST_TIMEOUT),
                    ..PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        writer.end().await.unwrap();

        // Act
        writer
            .write(
                Bytes::from_static(b"[]"),
                false,
                ExtensionHeaders::default(),
            )
            .await
            .unwrap();
        let relay_session = relay.session().await;
        let subscribed = tokio::time::timeout(
            TEST_TIMEOUT,
            relay_session.subscriber().subscribe(
                parse_namespace_path(NAMESPACE),
                TrackName::from("events"),
                SubscribeOption::default(),
            ),
        )
        .await
        .expect("the SUBSCRIBE must be answered");

        // Assert
        assert!(
            subscribed.is_err(),
            "the ended track must not accept SUBSCRIBE"
        );
    }

    #[tokio::test]
    async fn broadcast_track_writer_writes_do_not_grow_the_stream_ledger() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-writer-ledger");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast.announce().await.unwrap();
        let writer = broadcast
            .publish_track(
                "events",
                PublishTrackOptions {
                    publish: true,
                    retention: Retention::For(TEST_TIMEOUT),
                    ..PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        let mut reader = relay.track_reader("events").await;
        writer
            .write(Bytes::from_static(b"a"), true, ExtensionHeaders::default())
            .await
            .unwrap();
        tokio::time::timeout(TEST_TIMEOUT, reader.next_object())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Act
        for payload in [b"b", b"c", b"d"] {
            writer
                .write(
                    Bytes::copy_from_slice(payload),
                    false,
                    ExtensionHeaders::default(),
                )
                .await
                .unwrap();
        }
        let streams = broadcast.streams();

        // Assert
        assert!(
            streams.iter().all(|record| record.track_name != "events"),
            "{streams:?}"
        );
    }

    #[tokio::test]
    async fn dropping_the_session_ends_a_publish_track_writers_waits() {
        // Arrange
        let relay = FakeRelay::spawn_draft18("e2ee-writer-drop-session");
        let session = relay.connect().await;
        let broadcast = Broadcast::new(&session, namespace());
        let options = PublishTrackOptions {
            on_demand: true,
            ..PublishTrackOptions::default()
        };
        let writer = broadcast.publish_track("events", options).await.unwrap();
        let on_demand = broadcast.publish_track("demand", options).await.unwrap();
        assert!(
            !tokio::time::timeout(TEST_TIMEOUT, on_demand.demand_change())
                .await
                .unwrap()
                .unwrap()
        );

        // Act: drop the broadcast and the last session handle
        drop(broadcast);
        drop(session);
        let (subscribed, demand) = tokio::time::timeout(TEST_TIMEOUT, async {
            tokio::join!(writer.next_subscriber(), on_demand.demand_change())
        })
        .await
        .expect("the writer must not keep the session alive");

        // Assert
        assert!(!subscribed);
        assert!(demand.is_err(), "{demand:?}");
    }

    #[tokio::test]
    async fn key_usage_survives_cache_rebuild_and_signals_rotation_once_at_75_percent() {
        // Arrange
        let keys = keys_with_send_key(1, 1);
        let track = full_track_name(NAMESPACE, "video");
        let suite = CipherSuite::Aes128GcmSha256_128;
        let payload = Bytes::from_static(b"12345678");
        let needed = suite.encrypted_blocks(1 + payload.len());
        let threshold = suite.max_encrypted_blocks() / 4 * 3;
        keys.seed_usage_for_test(&track, KeyId::new(1), threshold - 2 * needed);
        let mut rotations = keys.key_rotation_needed();
        let (logs, _guard) = capture_logs(tracing::Level::WARN);

        // Act
        let before = keys
            .protect(&track, metadata(1, 0), &PlainObject::plain(payload.clone()))
            .unwrap();
        keys.clear_derived_cache();
        let crossing = keys
            .protect(&track, metadata(1, 1), &PlainObject::plain(payload.clone()))
            .unwrap();
        let after = keys
            .protect(&track, metadata(1, 2), &PlainObject::plain(payload))
            .unwrap();

        // Assert
        assert!(!before.key_rotation_needed);
        assert!(crossing.key_rotation_needed);
        assert!(!after.key_rotation_needed);
        let event = rotations.try_recv().unwrap();
        assert_eq!(
            event,
            KeyRotationNeeded {
                key_id: KeyId::new(1),
                track: track.clone()
            }
        );
        assert!(rotations.try_recv().is_err());
        let text = logs.text();
        assert_eq!(
            text.matches("AEAD encryption limit approaching; key rotation needed")
                .count(),
            1,
            "{text}"
        );
        assert!(text.contains("key_id=1"), "{text}");
    }

    #[tokio::test]
    async fn key_rotation_encrypts_in_flight_objects_under_the_new_key_id() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-rotation");
        let keys = NamespaceKeys::new(KeyId::new(1), base_key(1));
        keys.add_key(KeyId::new(2), base_key(2));
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        relay.received_catalogs().await;

        // Act
        broadcast
            .send_object(
                VIDEO_TRACK_NAME,
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"one")),
            )
            .await
            .unwrap();
        broadcast
            .send_object(
                VIDEO_TRACK_NAME,
                OutgoingObject::plain(GroupBoundary::Within, Bytes::from_static(b"two")),
            )
            .await
            .unwrap();
        keys.set_send_key(KeyId::new(2)).unwrap();
        broadcast
            .send_object(
                VIDEO_TRACK_NAME,
                OutgoingObject::plain(GroupBoundary::Within, Bytes::from_static(b"three")),
            )
            .await
            .unwrap();
        let mut wire = Vec::new();
        for _ in 0..3 {
            wire.push(
                tokio::time::timeout(TEST_TIMEOUT, relay.video_objects.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }

        // Assert
        let receiver = NamespaceKeys::receive_only();
        receiver.add_key(KeyId::new(1), base_key(1));
        receiver.add_key(KeyId::new(2), base_key(2));
        let decryption = track_decryption(&receiver, NAMESPACE, VIDEO_TRACK_NAME);
        let key_ids: Vec<_> = wire
            .iter()
            .map(|object| key_id_in_headers(&object.extension_headers))
            .collect();
        let payloads: Vec<_> = wire
            .into_iter()
            .map(|object| decryption.try_unprotect(object.into()).unwrap().payload)
            .collect();
        assert_eq!(key_ids, vec![Some(1), Some(1), Some(2)]);
        assert_eq!(
            payloads,
            vec![
                Bytes::from_static(b"one"),
                Bytes::from_static(b"two"),
                Bytes::from_static(b"three"),
            ]
        );
    }

    #[tokio::test]
    async fn unknown_key_drop_keeps_the_followed_stream_open() {
        // Arrange
        let publisher = FakePublisher::spawn_draft18("e2ee-follow-unknown-key");
        let ns = parse_namespace_path(NAMESPACE);
        let track_name = TrackName::from(VIDEO_TRACK_NAME);
        publisher
            .origin
            .ensure_track(&ns, &track_name, 42, Retention::For(TEST_TIMEOUT))
            .await
            .unwrap();
        let session = client_session(&publisher).await;
        let receiver = NamespaceKeys::receive_only();
        receiver.add_key(KeyId::new(1), base_key(1));
        let producer2 = keys_with_send_key(2, 2);
        let producer1 = keys_with_send_key(1, 1);
        let track = full_track_name(NAMESPACE, VIDEO_TRACK_NAME);
        let unknown = producer2
            .protect(
                &track,
                metadata(42, 0),
                &PlainObject::plain(Bytes::from_static(b"unknown")),
            )
            .unwrap()
            .object;
        let known = producer1
            .protect(
                &track,
                metadata(42, 1),
                &PlainObject::plain(Bytes::from_static(b"known")),
            )
            .unwrap()
            .object;
        let later = producer1
            .protect(
                &track,
                metadata(42, 2),
                &PlainObject::plain(Bytes::from_static(b"later")),
            )
            .unwrap()
            .object;
        let mut follower =
            TrackFollower::new(session, namespace(), VIDEO_TRACK_NAME, follow_start())
                .with_keys(receiver.clone())
                .unwrap();
        let (logs, _guard) = capture_logs(tracing::Level::WARN);

        // Act
        let first = tokio::time::timeout(TEST_TIMEOUT, async {
            let write = async {
                wait_subscribed(&publisher, VIDEO_TRACK_NAME).await;
                for (group, object) in [
                    (GroupBoundary::Next, unknown),
                    (GroupBoundary::Within, known),
                    (GroupBoundary::Within, later),
                ] {
                    publisher
                        .origin
                        .write(
                            &ns,
                            &track_name,
                            OutgoingObject {
                                group,
                                extension_headers: object.extension_headers,
                                payload: object.payload,
                            },
                        )
                        .await
                        .unwrap();
                }
            };
            tokio::join!(follower.next(), write).0
        })
        .await
        .expect("the known object arrives");
        let second = tokio::time::timeout(TEST_TIMEOUT, follower.next())
            .await
            .expect("the stream is not reset");

        // Assert
        assert_eq!(first.payload, Bytes::from_static(b"known"));
        assert_eq!(second.payload, Bytes::from_static(b"later"));
        assert_eq!(receiver.unknown_key_drop_count(&track, KeyId::new(2)), 1);
        let text = logs.text();
        assert_eq!(
            text.matches("discarded object with unknown key id").count(),
            1,
            "{text}"
        );
    }

    #[tokio::test]
    async fn encrypted_cmaf_fragments_are_protected_on_the_wire() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("e2ee-cmaf");
        let keys = keys_with_send_key(1, 1);
        let (_session, broadcast) = encrypted_broadcast(&relay, &keys).await;
        broadcast.announce().await.unwrap();
        broadcast
            .publish_track(
                "video_cmaf",
                PublishTrackOptions {
                    publish: true,
                    ..PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        let sample1 = video_sample(0, true);
        let sample2 = video_sample(40_000, false);
        let mut expected = CmafVideo::new(vp8_config(), "video");
        expected
            .push(&sample1, GroupBoundary::Next, mediapack::Timestamp::ZERO)
            .unwrap();
        let expected_first = expected
            .push(&sample2, GroupBoundary::Within, mediapack::Timestamp::ZERO)
            .unwrap()
            .unwrap();
        let expected_second = expected.finish().unwrap().unwrap();

        // Act
        let mut cmaf = CmafVideo::new(vp8_config(), "video");
        cmaf.send(
            &broadcast,
            &sample1,
            GroupBoundary::Next,
            mediapack::Timestamp::ZERO,
        )
        .await
        .unwrap();
        cmaf.send(
            &broadcast,
            &sample2,
            GroupBoundary::Within,
            mediapack::Timestamp::ZERO,
        )
        .await
        .unwrap();
        cmaf.send_held(&broadcast).await.unwrap();
        let wire = relay.track_objects("video_cmaf", 2).await;

        // Assert
        assert!(
            wire.iter()
                .all(|object| key_id_in_headers(&object.extension_headers) == Some(1))
        );
        let decryption = track_decryption(&keys, NAMESPACE, "video_cmaf");
        let payloads: Vec<_> = wire
            .into_iter()
            .map(|object| decryption.try_unprotect(object.into()).unwrap().payload)
            .collect();
        assert_eq!(
            payloads,
            vec![expected_first.payload, expected_second.payload]
        );
    }

    #[tokio::test]
    async fn catalog_reader_with_keys_decrypts_the_catalog() {
        // Arrange
        let keys = keys_with_send_key(1, 1);
        let track = full_track_name(NAMESPACE, msf::CATALOG_TRACK_NAME);
        let payload = Bytes::from(Catalog::new(Vec::new(), 7).to_json());
        let protected = keys
            .protect(&track, metadata(42, 0), &PlainObject::plain(payload))
            .unwrap()
            .object;
        let publisher = FakePublisher::spawn_draft18("e2ee-catalog-reader");
        let ns = parse_namespace_path(NAMESPACE);
        let catalog_track = TrackName::from(msf::CATALOG_TRACK_NAME);
        publisher
            .origin
            .ensure_track(&ns, &catalog_track, 42, Retention::NewestOnly)
            .await
            .unwrap();
        publisher
            .origin
            .write(
                &ns,
                &catalog_track,
                OutgoingObject {
                    group: GroupBoundary::Next,
                    extension_headers: protected.extension_headers,
                    payload: protected.payload,
                },
            )
            .await
            .unwrap();
        let session = client_session(&publisher).await;

        // Act
        let mut reader =
            CatalogReader::open_with_subscriber(session.subscriber(), NAMESPACE, Some(keys))
                .await
                .unwrap();
        let catalog = tokio::time::timeout(TEST_TIMEOUT, reader.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(catalog, Catalog::new(Vec::new(), 7));
    }

    #[tokio::test]
    async fn with_keys_subscribers_reject_draft14() {
        // Arrange
        let keys = keys_with_send_key(1, 1);
        let relay = FakeRelay::spawn("e2ee-sub-draft14");
        let session = relay.connect().await;

        // Act
        let catalog = CatalogReader::open_with_subscriber(
            session.subscriber(),
            NAMESPACE,
            Some(keys.clone()),
        )
        .await;
        let reader = BroadcastReader::run_with_subscriber(
            session.subscriber(),
            NAMESPACE,
            TrackChoice::default(),
            Some(keys.clone()),
        )
        .await;

        // Assert
        assert_draft14_rejected(catalog);
        assert_draft14_rejected(reader);

        // Arrange: following on a draft-14 publisher
        let publisher = FakePublisher::spawn("e2ee-follow-draft14");
        let follow_session = client_session(&publisher).await;

        // Act / Assert
        let follower = TrackFollower::new(
            follow_session.clone(),
            namespace(),
            "status",
            follow_start(),
        );
        assert!(matches!(
            follower.with_keys(keys.clone()),
            Err(E2eeError::UnsupportedMoqtVersion(Version::Draft14))
        ));
        let timeline = EventTimelineFollower::new(
            follow_session.clone(),
            namespace(),
            "events",
            GroupStartOptions::default().priority,
            None,
        );
        assert!(matches!(
            timeline.with_keys(keys.clone()),
            Err(E2eeError::UnsupportedMoqtVersion(Version::Draft14))
        ));
        let catalog_stream =
            CatalogStream::open(&follow_session, &namespace(), None, Some(keys)).await;
        assert!(matches!(
            catalog_stream,
            Err(E2eeError::UnsupportedMoqtVersion(Version::Draft14))
        ));
    }

    fn assert_draft14_rejected<T>(result: anyhow::Result<T>) {
        let Err(error) = result else {
            panic!("draft-14 must be rejected");
        };
        assert!(
            matches!(
                error.downcast_ref::<E2eeError>(),
                Some(E2eeError::UnsupportedMoqtVersion(Version::Draft14))
            ),
            "{error:?}"
        );
    }

    #[test]
    fn encryption_inside_write_transform_stays_short_for_typical_objects() {
        // Arrange
        let keys = keys_with_send_key(1, 1);
        let track = full_track_name(NAMESPACE, "video");
        let rounds = 20;

        for size in [80usize, 100 * 1024, 2 * 1024 * 1024] {
            let payload = Bytes::from(vec![0u8; size]);
            let plain = PlainObject::plain(payload);
            let mut elapsed = Vec::with_capacity(rounds);
            for index in 0..rounds {
                let start = Instant::now();
                // Act
                keys.protect(&track, metadata(CAPTURE_US, index as u64), &plain)
                    .unwrap();
                elapsed.push(start.elapsed());
            }
            elapsed.sort();
            let median = elapsed[rounds / 2];
            eprintln!(
                "protect {size:>8} bytes: median {median:?}, max {:?}",
                elapsed[rounds - 1]
            );

            // Assert: generous bound; the build closure holds the origin lock this long
            assert!(median < Duration::from_secs(1));
        }
    }

    mod properties {
        use proptest::prelude::*;

        use super::super::*;

        fn object_id() -> impl Strategy<Value = Option<u64>> {
            prop_oneof![
                Just(None),
                Just(Some(0)),
                (u64::from(u32::MAX) - 2..=u64::from(u32::MAX) + 2).prop_map(Some),
                Just(Some(u64::MAX)),
            ]
        }

        proptest! {
            #[test]
            fn rollover_opens_a_new_group_before_object_ids_exceed_u32_max(
                start in object_id(),
                writes in prop::collection::vec(any::<bool>(), 1..64),
            ) {
                // Arrange
                let mut last = start;
                for new_group in writes {
                    // Act
                    let boundary = next_boundary(last, new_group);
                    match (boundary, last) {
                        (GroupBoundary::Next, _) => {
                            if !new_group {
                                prop_assert!(last.is_some_and(|id| id >= u64::from(u32::MAX)));
                            }
                            last = Some(0);
                        }
                        (GroupBoundary::Within, Some(id)) => {
                            // Assert
                            let next = id + 1;
                            prop_assert!(next <= u64::from(u32::MAX));
                            last = Some(next);
                        }
                        (GroupBoundary::Within, None) => {}
                        (GroupBoundary::At(_), _) => prop_assert!(false, "writers never emit At"),
                    }
                }
            }
        }
    }
}
