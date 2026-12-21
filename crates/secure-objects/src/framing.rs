//! Draft-18 Immutable / Encrypted Properties framing and LOC header partitioning.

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

/// Keys whose values Secure Objects authenticates, encrypts, or reserves.
///
/// Mutable headers carrying any of these keys are dropped because LOC readers
/// take the first matching key and a relay could otherwise shadow the
/// authenticated or decrypted value.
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

/// Full track name: the MoQT Track Namespace and Track Name bound into HKDF.
///
/// Validated and serialized once at construction so HKDF labels never re-encode
/// or fail per call.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FullTrackName {
    namespace: moqt::TrackNamespace,
    track_name: moqt::TrackName,
    serialized: Bytes,
}

impl FullTrackName {
    /// Validates and serializes the full track name for HKDF key/salt labels.
    ///
    /// Fails when a namespace field is empty or the full track name exceeds the
    /// draft-18 §2.4.1 limits.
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

    /// The MoQT Track Namespace bound into HKDF.
    pub fn namespace(&self) -> &moqt::TrackNamespace {
        &self.namespace
    }

    /// The MoQT Track Name bound into HKDF.
    pub fn track_name(&self) -> &moqt::TrackName {
        &self.track_name
    }

    pub(crate) fn serialized(&self) -> &Bytes {
        &self.serialized
    }
}

/// MoQT location and publisher priority authenticated by the AAD (draft §3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectMetadata {
    pub location: moqt::object::Location,
    pub publisher_priority: u8,
}

/// Plaintext object properties and payload before protection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainObject {
    pub mutable_headers: ExtensionHeaders,
    pub immutable_properties: Vec<KeyValuePair>,
    pub encrypted_properties: Vec<KeyValuePair>,
    pub payload: Bytes,
}

impl PlainObject {
    /// Constructs a `PlainObject` with no LOC properties.
    pub fn plain(payload: Bytes) -> Self {
        Self {
            mutable_headers: ExtensionHeaders::default(),
            immutable_properties: Vec::new(),
            encrypted_properties: Vec::new(),
            payload,
        }
    }

    /// Partitions flat LOC `ExtensionHeaders` per LOC §3.1 and bundles them with `payload`.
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

/// Protected object ready for MoQT object headers and payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedObject {
    pub extension_headers: ExtensionHeaders,
    pub payload: Bytes,
}

/// Result of [`crate::DerivedTrackKey::protect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectResult {
    pub object: ProtectedObject,
    /// `true` once per `(FullTrackName, KeyId)` when billed blocks cross 75% of the limit.
    pub key_rotation_needed: bool,
}

/// Decrypted object with its properties split back out of the wire framing.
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
    /// Merges mutable, immutable (without Key ID), and encrypted properties into
    /// flat `ExtensionHeaders` so existing LOC readers work unchanged. Mutable
    /// pairs whose keys are protected are dropped so they cannot shadow the
    /// authenticated or decrypted values.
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

/// Flat LOC headers split by their wire placement.
#[derive(Debug, Clone, Default)]
pub(crate) struct PartitionedHeaders {
    pub(crate) mutable: ExtensionHeaders,
    pub(crate) immutable: Vec<KeyValuePair>,
    pub(crate) encrypted: Vec<KeyValuePair>,
}

/// Splits flat LOC headers per LOC §3.1:
/// `0x0C` (Audio Level) and `0x0D` (Video Config) -> `encrypted`;
/// `0x08` (Timescale) and `0x10` (Timestamp) -> `immutable`;
/// all other pairs -> `mutable`.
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
