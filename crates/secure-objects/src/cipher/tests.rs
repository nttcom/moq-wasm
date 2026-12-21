use moqt::object::Location;
use moqt::{TrackName, TrackNamespace};

use crate::framing::{FullTrackName, ObjectMetadata};
use crate::keys::{CipherSuite, KeyId, NamespaceKeySet, TrackBaseKey};

fn decode_hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
        .collect()
}

fn vector_track() -> FullTrackName {
    FullTrackName::new(
        TrackNamespace::from(["example.com", "meeting-123"]),
        TrackName::from("video"),
    )
    .unwrap()
}

fn vector_base_key() -> TrackBaseKey {
    TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, b"sixteen byte key").unwrap()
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

fn keys_for(key_id: KeyId, base_key: &TrackBaseKey) -> NamespaceKeySet {
    let mut keys = NamespaceKeySet::receive_only();
    keys.add_key(key_id, base_key.clone());
    keys
}

mod accounting;
mod errors;
mod vectors;
