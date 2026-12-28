use bytes::{Buf, BufMut, Bytes, BytesMut};
use moqt::object::{ExtensionHeaders, KeyValuePair, VariantType};
use moqt::wire::draft18;

use super::{
    AUDIO_LEVEL_PROPERTY, ENCRYPTED_PROPERTIES, IMMUTABLE_PROPERTIES, KEY_ID_PROPERTY,
    MAX_ENCRYPTED_PROPERTIES_LENGTH, ObjectMetadata, PADDING_PROPERTY, PlainObject,
    ProtectedObject, TIMESCALE_PROPERTY, TIMESTAMP_PROPERTY, UnprotectedObject,
    VIDEO_CONFIG_PROPERTY, is_protected_property,
};
use crate::cipher::{self, TrackMaterial};
use crate::error::{ProtectError, UnprotectError};
use crate::keys::KeyId;

pub(crate) struct PreparedProtect {
    pub(crate) object_id: u32,
    pub(crate) extension_headers: ExtensionHeaders,
    pub(crate) aad: Bytes,
    pub(crate) plaintext: Bytes,
}

pub(crate) fn prepare_protect(
    key_id: KeyId,
    metadata: ObjectMetadata,
    plain: &PlainObject,
) -> Result<PreparedProtect, ProtectError> {
    let object_id = u32::try_from(metadata.location.object_id).map_err(|_| {
        ProtectError::ObjectIdOutOfRange {
            object_id: metadata.location.object_id,
        }
    })?;
    for pair in &plain.mutable_headers.key_value_pairs {
        validate_mutable_header(pair)?;
    }
    for pair in &plain.immutable_properties {
        validate_immutable_property(pair)?;
    }
    for pair in &plain.encrypted_properties {
        validate_encrypted_property(pair)?;
    }

    let mut immutable_pairs = Vec::with_capacity(plain.immutable_properties.len() + 1);
    immutable_pairs.push(KeyValuePair {
        key: KEY_ID_PROPERTY,
        value: VariantType::Even(key_id.get()),
    });
    immutable_pairs.extend(plain.immutable_properties.iter().cloned());
    let immutable_bytes = encode_properties_checked(&immutable_pairs)?;
    let aad = cipher::build_aad(
        metadata.location.group_id,
        object_id,
        metadata.publisher_priority,
        &immutable_bytes,
    );

    let mut headers = plain.mutable_headers.clone();
    headers.key_value_pairs.push(KeyValuePair {
        key: IMMUTABLE_PROPERTIES,
        value: VariantType::Odd(immutable_bytes),
    });
    let plaintext = encode_plaintext(&plain.payload, &plain.encrypted_properties)?;
    Ok(PreparedProtect {
        object_id,
        extension_headers: headers,
        aad,
        plaintext,
    })
}

fn encode_plaintext(
    payload: &Bytes,
    encrypted_properties: &[KeyValuePair],
) -> Result<Bytes, ProtectError> {
    let mut buf = BytesMut::new();
    draft18::put_vi64(&mut buf, payload.len() as u64);
    buf.put_slice(payload);
    if !encrypted_properties.is_empty() {
        let inner = encode_properties_checked(encrypted_properties)?;
        if inner.len() > MAX_ENCRYPTED_PROPERTIES_LENGTH {
            return Err(ProtectError::InvalidProperty {
                key: ENCRYPTED_PROPERTIES,
                reason: "Encrypted Properties List longer than 128 KiB",
            });
        }
        draft18::put_vi64(&mut buf, ENCRYPTED_PROPERTIES);
        draft18::put_vi64(&mut buf, inner.len() as u64);
        buf.put_slice(&inner);
    }
    Ok(buf.freeze())
}

fn encode_properties_checked(pairs: &[KeyValuePair]) -> Result<Bytes, ProtectError> {
    for pair in pairs {
        validate_value_kind(pair)?;
    }
    // Invariant: parity and odd value length are validated above, and encode_properties sorts keys.
    Ok(draft18::encode_properties(pairs).expect("validated key-value pairs encode"))
}

fn validate_value_kind(pair: &KeyValuePair) -> Result<(), ProtectError> {
    match (&pair.value, pair.key % 2) {
        (VariantType::Even(_), 0) => Ok(()),
        (VariantType::Odd(bytes), 1) if bytes.len() <= usize::from(u16::MAX) => Ok(()),
        (VariantType::Odd(_), 1) => Err(ProtectError::InvalidProperty {
            key: pair.key,
            reason: "value longer than 2^16-1 bytes",
        }),
        _ => Err(ProtectError::InvalidProperty {
            key: pair.key,
            reason: "value kind does not match key parity",
        }),
    }
}

fn validate_immutable_property(pair: &KeyValuePair) -> Result<(), ProtectError> {
    let reason = match pair.key {
        KEY_ID_PROPERTY => Some("Key ID property is added by protect"),
        ENCRYPTED_PROPERTIES | IMMUTABLE_PROPERTIES => {
            Some("container property cannot be in Immutable Properties")
        }
        AUDIO_LEVEL_PROPERTY | VIDEO_CONFIG_PROPERTY => {
            Some("LOC property belongs in Encrypted Properties")
        }
        PADDING_PROPERTY => Some("Padding property belongs in Encrypted Properties"),
        key if key < KEY_ID_PROPERTY => {
            Some("immutable property key must not precede Key ID (0x02)")
        }
        _ => None,
    };
    if let Some(reason) = reason {
        return Err(ProtectError::InvalidProperty {
            key: pair.key,
            reason,
        });
    }
    validate_value_kind(pair)
}

fn validate_encrypted_property(pair: &KeyValuePair) -> Result<(), ProtectError> {
    let reason = match pair.key {
        KEY_ID_PROPERTY | TIMESCALE_PROPERTY | TIMESTAMP_PROPERTY => {
            Some("LOC property belongs in Immutable Properties")
        }
        ENCRYPTED_PROPERTIES | IMMUTABLE_PROPERTIES => {
            Some("container property cannot be in Encrypted Properties")
        }
        PADDING_PROPERTY => Some("Padding property is not emitted by protect"),
        _ => None,
    };
    if let Some(reason) = reason {
        return Err(ProtectError::InvalidProperty {
            key: pair.key,
            reason,
        });
    }
    validate_value_kind(pair)
}

fn validate_mutable_header(pair: &KeyValuePair) -> Result<(), ProtectError> {
    if is_protected_property(pair.key) {
        return Err(ProtectError::InvalidProperty {
            key: pair.key,
            reason: "protected property cannot be a mutable header",
        });
    }
    validate_value_kind(pair)
}

pub(crate) struct UnprotectInputs {
    pub(crate) object_id: u32,
    pub(crate) key_id: KeyId,
    pub(crate) aad: Bytes,
    pub(crate) immutable_properties: Vec<KeyValuePair>,
    pub(crate) mutable_headers: ExtensionHeaders,
}

pub(crate) fn parse_immutable_properties(
    headers: &ExtensionHeaders,
) -> Result<(KeyId, Bytes, Vec<KeyValuePair>), UnprotectError> {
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
    let mut immutable_properties = Vec::with_capacity(properties.len());
    for property in properties {
        if property.key == KEY_ID_PROPERTY {
            let VariantType::Even(value) = property.value else {
                return Err(UnprotectError::MalformedImmutableProperties);
            };
            if key_id.is_none() {
                key_id = Some(KeyId::new(value));
            }
        } else {
            immutable_properties.push(property);
        }
    }
    let key_id = key_id.ok_or(UnprotectError::MissingKeyId)?;
    Ok((key_id, immutable_bytes.clone(), immutable_properties))
}

pub(crate) fn parse_unprotect(
    metadata: ObjectMetadata,
    protected: &ProtectedObject,
) -> Result<UnprotectInputs, UnprotectError> {
    let object_id = u32::try_from(metadata.location.object_id).map_err(|_| {
        UnprotectError::ObjectIdOutOfRange {
            object_id: metadata.location.object_id,
        }
    })?;
    let (key_id, immutable_bytes, immutable_properties) =
        parse_immutable_properties(&protected.extension_headers)?;
    let aad = cipher::build_aad(
        metadata.location.group_id,
        object_id,
        metadata.publisher_priority,
        &immutable_bytes,
    );
    let mutable_headers = ExtensionHeaders::new(
        protected
            .extension_headers
            .key_value_pairs
            .iter()
            .filter(|pair| !is_protected_property(pair.key))
            .cloned()
            .collect(),
    );
    Ok(UnprotectInputs {
        object_id,
        key_id,
        aad,
        immutable_properties,
        mutable_headers,
    })
}

pub(crate) fn decrypt(
    inputs: UnprotectInputs,
    metadata: ObjectMetadata,
    protected: &ProtectedObject,
    material: &TrackMaterial,
) -> Result<UnprotectedObject, UnprotectError> {
    let nonce = material.nonce(metadata.location.group_id, inputs.object_id);
    let plaintext = material
        .open(&nonce, &inputs.aad, &protected.payload)
        .map_err(|_| UnprotectError::AuthenticationFailed {
            key_id: inputs.key_id,
        })?;
    let (payload, encrypted_properties) = decode_plaintext(plaintext)?;
    Ok(UnprotectedObject {
        key_id: inputs.key_id,
        payload,
        mutable_headers: inputs.mutable_headers,
        immutable_properties: inputs.immutable_properties,
        encrypted_properties,
    })
}

fn decode_plaintext(plaintext: Bytes) -> Result<(Bytes, Vec<KeyValuePair>), UnprotectError> {
    let mut buf = plaintext;
    let payload_len =
        draft18::get_vi64(&mut buf).map_err(|_| UnprotectError::MalformedPlaintext)?;
    if payload_len > buf.remaining() as u64 {
        return Err(UnprotectError::MalformedPlaintext);
    }
    let payload = buf.copy_to_bytes(payload_len as usize);
    if buf.is_empty() {
        return Ok((payload, Vec::new()));
    }
    let property_type =
        draft18::get_vi64(&mut buf).map_err(|_| UnprotectError::MalformedPlaintext)?;
    if property_type != ENCRYPTED_PROPERTIES {
        return Err(UnprotectError::MalformedPlaintext);
    }
    let inner_len = draft18::get_vi64(&mut buf).map_err(|_| UnprotectError::MalformedPlaintext)?;
    if inner_len > MAX_ENCRYPTED_PROPERTIES_LENGTH as u64 || inner_len > buf.remaining() as u64 {
        return Err(UnprotectError::MalformedPlaintext);
    }
    let inner = buf.copy_to_bytes(inner_len as usize);
    if !buf.is_empty() {
        return Err(UnprotectError::MalformedPlaintext);
    }
    let encrypted_properties = decode_encrypted_properties(inner)?;
    Ok((payload, encrypted_properties))
}

fn decode_encrypted_properties(inner: Bytes) -> Result<Vec<KeyValuePair>, UnprotectError> {
    let mut buf = inner;
    let mut previous_key = 0u64;
    let mut properties = Vec::new();
    while buf.has_remaining() {
        let delta = draft18::get_vi64(&mut buf).map_err(|_| UnprotectError::MalformedPlaintext)?;
        let key = previous_key
            .checked_add(delta)
            .ok_or(UnprotectError::MalformedPlaintext)?;
        if key == PADDING_PROPERTY {
            if buf.remaining() < 2 {
                return Err(UnprotectError::MalformedPlaintext);
            }
            let padding_len = usize::from(buf.get_u16());
            if buf.remaining() < padding_len {
                return Err(UnprotectError::MalformedPlaintext);
            }
            buf.advance(padding_len);
            if buf.has_remaining() {
                return Err(UnprotectError::MalformedPlaintext);
            }
            break;
        }
        let value = if key.is_multiple_of(2) {
            VariantType::Even(
                draft18::get_vi64(&mut buf).map_err(|_| UnprotectError::MalformedPlaintext)?,
            )
        } else {
            let len =
                draft18::get_vi64(&mut buf).map_err(|_| UnprotectError::MalformedPlaintext)?;
            if len > u64::from(u16::MAX) || len > buf.remaining() as u64 {
                return Err(UnprotectError::MalformedPlaintext);
            }
            VariantType::Odd(buf.copy_to_bytes(len as usize))
        };
        properties.push(KeyValuePair { key, value });
        previous_key = key;
    }
    Ok(properties)
}
