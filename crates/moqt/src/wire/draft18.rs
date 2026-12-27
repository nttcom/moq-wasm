//! Draft-18 wire codecs shared with `secure-objects` (draft-ietf-moq-secure-objects-01).

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::modules::moqt::{
    control_plane::control_messages::key_value_pair::KeyValuePair,
    names::{TrackName, TrackNamespace},
    version::draft18::codec,
};

/// Writes `value` as the shortest draft-18 §1.4.1 variable-length integer.
pub fn put_vi64(buf: &mut impl BufMut, value: u64) {
    codec::put_vi64(buf, value);
}

/// Reads a draft-18 §1.4.1 variable-length integer, failing on truncated input.
pub fn get_vi64(buf: &mut impl Buf) -> anyhow::Result<u64> {
    codec::get_vi64(buf).map_err(Into::into)
}

/// Encodes Key-Value-Pairs as draft-18 §1.4.3 delta-encoded pairs, stable-sorting
/// by ascending key the way the draft-18 §12.7 object encoder does.
pub fn encode_properties(properties: &[KeyValuePair]) -> anyhow::Result<Bytes> {
    let mut pairs = properties.to_vec();
    pairs.sort_by_key(|pair| pair.key);
    let mut buf = BytesMut::new();
    codec::put_key_value_pairs(&mut buf, &pairs)?;
    Ok(buf.freeze())
}

/// Decodes draft-18 §1.4.3 Key-Value-Pairs from `bytes`, failing on truncated or
/// malformed trailing bytes.
pub fn decode_properties(bytes: Bytes) -> anyhow::Result<Vec<KeyValuePair>> {
    let mut buf = bytes;
    let pairs = codec::get_key_value_pairs(&mut buf)?;
    anyhow::ensure!(buf.is_empty(), "trailing bytes after key-value pairs");
    Ok(pairs)
}

/// Serializes a Track Namespace and Track Name as draft-18 §2.4.1 requires,
/// matching draft-ietf-moq-secure-objects-01 §3.3.1.
///
/// Returns an error when a namespace field is empty or the full track name
/// exceeds the draft-18 §2.4.1 limits.
pub fn encode_full_track_name(
    namespace: &TrackNamespace,
    track_name: &TrackName,
) -> anyhow::Result<Bytes> {
    let mut buf = BytesMut::new();
    codec::put_full_track_name(&mut buf, namespace, track_name)?;
    Ok(buf.freeze())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::{decode_properties, encode_full_track_name, encode_properties, get_vi64, put_vi64};
    use crate::object::{KeyValuePair, VariantType};
    use crate::{TrackName, TrackNamespace};

    fn decode_hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn vi64_round_trips_in_its_shortest_form() {
        // Arrange
        let mut buf = Vec::new();

        // Act
        put_vi64(&mut buf, 300);
        let encoded = buf.clone();
        let decoded = get_vi64(&mut buf.as_slice()).unwrap();

        // Assert
        assert_eq!(encoded, [0x81, 0x2c]);
        assert_eq!(decoded, 300);
        assert!(get_vi64(&mut &encoded[..1]).is_err());
    }

    #[test]
    fn properties_round_trip() {
        // Arrange
        let pairs = vec![
            KeyValuePair {
                key: 0x10,
                value: VariantType::Even(300),
            },
            KeyValuePair {
                key: 0x02,
                value: VariantType::Even(7),
            },
            KeyValuePair {
                key: 0x0D,
                value: VariantType::Odd(Bytes::from_static(b"cfg")),
            },
            KeyValuePair {
                key: 0x0D,
                value: VariantType::Odd(Bytes::new()),
            },
        ];

        // Act
        let encoded = encode_properties(&pairs).unwrap();
        let decoded = decode_properties(encoded.clone()).unwrap();

        // Assert: keys ascend 0x02, 0x0D, 0x0D, 0x10 and the delta encoding is shortest
        assert_eq!(
            decoded,
            vec![
                KeyValuePair {
                    key: 0x02,
                    value: VariantType::Even(7),
                },
                KeyValuePair {
                    key: 0x0D,
                    value: VariantType::Odd(Bytes::from_static(b"cfg")),
                },
                KeyValuePair {
                    key: 0x0D,
                    value: VariantType::Odd(Bytes::new()),
                },
                KeyValuePair {
                    key: 0x10,
                    value: VariantType::Even(300),
                },
            ]
        );
        assert_eq!(&encoded[..3], &[0x02, 0x07, 0x0b]);
    }

    #[test]
    fn decode_properties_rejects_trailing_and_truncated_bytes() {
        // Arrange
        let valid = encode_properties(&[KeyValuePair {
            key: 0x02,
            value: VariantType::Even(7),
        }])
        .unwrap();
        let mut with_trailing = valid.to_vec();
        with_trailing.push(0x00);

        // Act / Assert
        assert!(decode_properties(Bytes::from(with_trailing)).is_err());
        assert!(decode_properties(Bytes::from_static(&[0x02])).is_err());
    }

    #[test]
    fn encode_full_track_name_matches_appendix_b1() {
        // Arrange
        let vectors = [
            (
                TrackNamespace::from(["example.com"]),
                "audio",
                "010b6578616d706c652e636f6d05617564696f",
            ),
            (
                TrackNamespace::from(["example.com", "meeting-123"]),
                "video",
                "020b6578616d706c652e636f6d0b6d656574696e672d31323305766964656f",
            ),
            (
                TrackNamespace::from(["example.com", "meeting-123", "floor-1"]),
                "slides",
                "030b6578616d706c652e636f6d0b6d656574696e672d31323307666c6f6f722d3106736c69646573",
            ),
        ];

        // Act / Assert
        for (namespace, track_name, expected) in vectors {
            assert_eq!(
                encode_full_track_name(&namespace, &track_name.into()).unwrap(),
                Bytes::from(decode_hex(expected)),
                "{namespace} / {track_name}"
            );
        }
    }

    #[test]
    fn encode_full_track_name_rejects_empty_namespace_field() {
        // Arrange
        let namespace = TrackNamespace::from(["example.com", ""]);
        let track_name = TrackName::from("video");

        // Act
        let result = encode_full_track_name(&namespace, &track_name);

        // Assert
        assert!(result.is_err());
    }
}
