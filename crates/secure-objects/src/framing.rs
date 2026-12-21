use bytes::Bytes;
use moqt::object::{ExtensionHeaders, KeyValuePair, VariantType};
use moqt::wire::draft18;

use crate::error::InvalidTrackName;
use crate::keys::KeyId;

pub(crate) mod wire;

const KEY_ID_PROPERTY: u64 = 0x02;
const TIMESCALE_PROPERTY: u64 = 0x08;
const ENCRYPTED_PROPERTIES: u64 = 0x0A;
const IMMUTABLE_PROPERTIES: u64 = 0x0B;
const AUDIO_LEVEL_PROPERTY: u64 = 0x0C;
const VIDEO_CONFIG_PROPERTY: u64 = 0x0D;
const TIMESTAMP_PROPERTY: u64 = 0x10;
const PADDING_PROPERTY: u64 = 0x32;

/// Keys authenticated, encrypted, or reserved by Secure Objects.
///
/// Dropped from mutable headers so a relay cannot shadow authenticated or
/// decrypted values (LOC readers take the first matching key).
const PROTECTED_PROPERTY_KEYS: [u64; 8] = [
    KEY_ID_PROPERTY,
    TIMESCALE_PROPERTY,
    ENCRYPTED_PROPERTIES,
    IMMUTABLE_PROPERTIES,
    AUDIO_LEVEL_PROPERTY,
    VIDEO_CONFIG_PROPERTY,
    TIMESTAMP_PROPERTY,
    PADDING_PROPERTY,
];

fn is_protected_property(key: u64) -> bool {
    PROTECTED_PROPERTY_KEYS.contains(&key)
}

/// Validated MoQT Track Namespace and Track Name, pre-serialized for HKDF labels.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FullTrackName {
    namespace: moqt::TrackNamespace,
    track_name: moqt::TrackName,
    serialized: Bytes,
}

impl FullTrackName {
    /// Fails if any namespace field is empty or the full track name exceeds draft-18 §2.4.1 limits.
    pub fn new(
        namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
    ) -> Result<Self, InvalidTrackName> {
        let serialized = draft18::encode_full_track_name(&namespace, &track_name)
            .map_err(|_| InvalidTrackName)?;
        Ok(Self {
            namespace,
            track_name,
            serialized,
        })
    }

    pub fn namespace(&self) -> &moqt::TrackNamespace {
        &self.namespace
    }

    pub fn track_name(&self) -> &moqt::TrackName {
        &self.track_name
    }

    pub(crate) fn serialized(&self) -> &Bytes {
        &self.serialized
    }
}

/// Object location and publisher priority authenticated by the AAD (draft §3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectMetadata {
    pub location: moqt::object::Location,
    pub publisher_priority: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainObject {
    pub mutable_headers: ExtensionHeaders,
    pub immutable_properties: Vec<KeyValuePair>,
    pub encrypted_properties: Vec<KeyValuePair>,
    pub payload: Bytes,
}

impl PlainObject {
    pub fn plain(payload: Bytes) -> Self {
        Self {
            mutable_headers: ExtensionHeaders::default(),
            immutable_properties: Vec::new(),
            encrypted_properties: Vec::new(),
            payload,
        }
    }

    /// Partitions flat LOC headers per LOC §3.1.
    pub fn from_loc(headers: ExtensionHeaders, payload: Bytes) -> Self {
        let partitioned = partition_loc_headers(headers);
        Self {
            mutable_headers: partitioned.mutable,
            immutable_properties: partitioned.immutable,
            encrypted_properties: partitioned.encrypted,
            payload,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedObject {
    pub extension_headers: ExtensionHeaders,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectResult {
    pub object: ProtectedObject,
    /// `true` once per `(FullTrackName, KeyId)` when billed blocks cross 75% of the limit.
    pub key_rotation_needed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnprotectedObject {
    pub key_id: KeyId,
    pub payload: Bytes,
    pub mutable_headers: ExtensionHeaders,
    /// Decoded from `0x0B`, excluding Key ID (`0x02`).
    pub immutable_properties: Vec<KeyValuePair>,
    /// Decoded from `0x0A`, excluding any trailing Padding (`0x32`).
    pub encrypted_properties: Vec<KeyValuePair>,
}

impl UnprotectedObject {
    /// Merges mutable, immutable, and encrypted properties into flat
    /// `ExtensionHeaders`, dropping mutable pairs whose keys are protected.
    pub fn into_flat_extension_headers(self) -> (ExtensionHeaders, Bytes) {
        let mut pairs: Vec<KeyValuePair> = self
            .mutable_headers
            .key_value_pairs
            .into_iter()
            .filter(|pair| !is_protected_property(pair.key))
            .collect();
        pairs.extend(self.immutable_properties);
        pairs.extend(self.encrypted_properties);
        (ExtensionHeaders::new(pairs), self.payload)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PartitionedHeaders {
    pub(crate) mutable: ExtensionHeaders,
    pub(crate) immutable: Vec<KeyValuePair>,
    pub(crate) encrypted: Vec<KeyValuePair>,
}

pub(crate) fn partition_loc_headers(headers: ExtensionHeaders) -> PartitionedHeaders {
    let mut partitioned = PartitionedHeaders::default();
    for pair in headers.key_value_pairs {
        match pair.key {
            AUDIO_LEVEL_PROPERTY | VIDEO_CONFIG_PROPERTY => partitioned.encrypted.push(pair),
            TIMESCALE_PROPERTY | TIMESTAMP_PROPERTY => partitioned.immutable.push(pair),
            key if is_protected_property(key) => {}
            _ => partitioned.mutable.key_value_pairs.push(pair),
        }
    }
    partitioned
}

/// Returns `true` if `headers` contains an `0x0B` Immutable Properties block carrying Key ID (`0x02`).
pub fn has_key_id(headers: &ExtensionHeaders) -> bool {
    headers.key_value_pairs.iter().any(|pair| {
        pair.key == IMMUTABLE_PROPERTIES
            && matches!(&pair.value, VariantType::Odd(bytes) if
                draft18::decode_properties(bytes.clone()).is_ok_and(|properties| {
                    properties.iter().any(|property| {
                        property.key == KEY_ID_PROPERTY
                            && matches!(&property.value, VariantType::Even(_))
                    })
                })
            )
    })
}

#[cfg(test)]
mod tests;
