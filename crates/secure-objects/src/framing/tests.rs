use bytes::{BufMut, Bytes, BytesMut};
use moqt::object::{ExtensionHeaders, KeyValuePair, Location, VariantType};
use moqt::wire::draft18;
use moqt::{TrackName, TrackNamespace};

use super::{FullTrackName, ObjectMetadata, ProtectedObject};
use crate::cipher::{self, TrackMaterial};
use crate::keys::{KeyId, NamespaceKeySet, TrackBaseKey};

mod proptest;
mod unit;

fn base_key(byte: u8) -> TrackBaseKey {
    TrackBaseKey::Aes128GcmSha256_128([byte; 16])
}

fn track() -> FullTrackName {
    FullTrackName::new(
        TrackNamespace::from(["example.com", "meeting-123"]),
        TrackName::from("video"),
    )
    .unwrap()
}

fn metadata(group_id: u64, object_id: u64, publisher_priority: u8) -> ObjectMetadata {
    ObjectMetadata {
        location: Location {
            group_id,
            object_id,
        },
        publisher_priority,
    }
}

fn keys_for(key_id: KeyId, key: &TrackBaseKey) -> NamespaceKeySet {
    let mut keys = NamespaceKeySet::receive_only();
    keys.add_key(key_id, key.clone());
    keys
}

fn plaintext_with_inner(payload: &[u8], inner: &[u8]) -> Bytes {
    let mut buf = BytesMut::new();
    draft18::put_vi64(&mut buf, payload.len() as u64);
    buf.put_slice(payload);
    if !inner.is_empty() {
        draft18::put_vi64(&mut buf, 0x0A);
        draft18::put_vi64(&mut buf, inner.len() as u64);
        buf.put_slice(inner);
    }
    buf.freeze()
}

fn seal_plaintext_with_immutable(
    track: &FullTrackName,
    key_id: KeyId,
    base_key: &TrackBaseKey,
    metadata: ObjectMetadata,
    plaintext: Bytes,
) -> ProtectedObject {
    let immutable_bytes = draft18::encode_properties(&[KeyValuePair {
        key: 0x02,
        value: VariantType::Even(key_id.get()),
    }])
    .unwrap();
    let extension_headers = ExtensionHeaders::new(vec![KeyValuePair {
        key: 0x0B,
        value: VariantType::Odd(immutable_bytes.clone()),
    }]);
    let object_id = u32::try_from(metadata.location.object_id).unwrap();
    let aad = cipher::build_aad(
        metadata.location.group_id,
        object_id,
        metadata.publisher_priority,
        &immutable_bytes,
    );
    let material = TrackMaterial::derive(track, key_id, base_key);
    let nonce = material.nonce(metadata.location.group_id, object_id);
    let payload = material.seal(&nonce, &aad, &plaintext).unwrap();
    ProtectedObject {
        extension_headers,
        payload,
    }
}
