use anyhow::Context;
use bytes::{Buf, Bytes, BytesMut};

use crate::modules::extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariantType {
    Odd(Bytes),
    Even(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyValuePair {
    pub key: u64,
    pub value: VariantType,
}

impl KeyValuePair {
    pub(crate) fn decode(bytes: &mut impl Buf) -> anyhow::Result<Self> {
        let key = bytes.try_get_varint().context("KeyValuePair key")?;
        if key % 2 == 0 {
            let value = bytes.try_get_varint().context("KeyValuePair value")?;
            Ok(Self {
                key,
                value: VariantType::Even(value),
            })
        } else {
            let length = bytes.try_get_varint().context("KeyValuePair length")?;
            // copy_to_bytes panics when the buffer is shorter than the
            // peer-controlled length, so reject truncated input first. Compare
            // as u64: `length as usize` truncates on 32-bit targets (wasm32).
            if (bytes.remaining() as u64) < length {
                anyhow::bail!(
                    "KeyValuePair value truncated: length {} > remaining {}",
                    length,
                    bytes.remaining()
                );
            }
            let value = bytes.copy_to_bytes(length as usize);
            Ok(Self {
                key,
                value: VariantType::Odd(value),
            })
        }
    }

    pub(crate) fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut buf = BytesMut::new();
        buf.put_varint(self.key)?;
        match &self.value {
            VariantType::Odd(value) => {
                buf.put_varint(value.len() as u64)?;
                buf.extend_from_slice(value);
            }
            VariantType::Even(value) => {
                buf.put_varint(*value)?;
            }
        }
        Ok(buf)
    }

    pub(crate) fn even(key: u64, value: u64) -> Self {
        Self {
            key,
            value: VariantType::Even(value),
        }
    }
}

#[cfg(test)]
mod tests {
    mod success {

        use crate::modules::moqt::control_plane::control_messages::key_value_pair::{
            KeyValuePair, VariantType,
        };
        use bytes::Bytes;

        #[test]
        fn packetize_and_depacketize_even_key() {
            let kv_pair = KeyValuePair {
                key: 0x3c,
                value: VariantType::Even(10),
            };

            let buf = kv_pair.encode().unwrap();
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized = KeyValuePair::decode(&mut buf).unwrap();

            assert_eq!(kv_pair.key, depacketized.key);
            match depacketized.value {
                VariantType::Even(v) => assert_eq!(v, 10),
                _ => panic!("Expected VariantType::Even"),
            }
        }

        #[test]
        fn packetize_and_depacketize_odd_key() {
            let kv_pair = KeyValuePair {
                key: 0x0b,
                value: VariantType::Odd(Bytes::from(vec![0x01, 0x02, 0x03])),
            };

            let buf = kv_pair.encode().unwrap();
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized = KeyValuePair::decode(&mut buf).unwrap();

            assert_eq!(kv_pair.key, depacketized.key);
            match depacketized.value {
                VariantType::Odd(v) => assert_eq!(v, vec![0x01, 0x02, 0x03]),
                _ => panic!("Expected VariantType::Odd"),
            }
        }

        #[test]
        fn packetize_check_bytes_even_key() {
            let kv_pair = KeyValuePair {
                key: 0x3c,
                value: VariantType::Even(10),
            };

            let buf = kv_pair.encode().unwrap();

            let expected_bytes = vec![0x3c, 0x0a];
            assert_eq!(buf.as_ref(), expected_bytes.as_slice());
        }

        #[test]
        fn packetize_check_bytes_odd_key() {
            let kv_pair = KeyValuePair {
                key: 0x0b,
                value: VariantType::Odd(Bytes::from(vec![0x01, 0x02, 0x03])),
            };

            let buf = kv_pair.encode().unwrap();

            let expected_bytes = vec![0x0b, 0x03, 0x01, 0x02, 0x03];
            assert_eq!(buf.as_ref(), expected_bytes.as_slice());
        }
    }

    mod failure {
        use crate::modules::moqt::control_plane::control_messages::key_value_pair::KeyValuePair;

        #[test]
        fn depacketize_odd_key_value_truncated() {
            let bytes = [0x0b_u8, 0x03, 0x01];
            let mut buf = std::io::Cursor::new(&bytes[..]);

            assert!(KeyValuePair::decode(&mut buf).is_err());
        }

        #[test]
        fn depacketize_odd_key_length_without_value() {
            let bytes = [0x0b_u8, 0x03];
            let mut buf = std::io::Cursor::new(&bytes[..]);

            assert!(KeyValuePair::decode(&mut buf).is_err());
        }

        #[test]
        fn depacketize_odd_key_length_beyond_32_bits() {
            // Arrange: key (0x0b, odd) + 8-byte varint length 2^32 + 1 and 1 byte of value
            let bytes = [
                0x0b_u8, 0xC0, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0xAA,
            ];
            let mut buf = std::io::Cursor::new(&bytes[..]);
            // Act / Assert
            assert!(KeyValuePair::decode(&mut buf).is_err());
        }

        #[test]
        fn depacketize_even_key_without_value() {
            let bytes = [0x3c_u8];
            let mut buf = std::io::Cursor::new(&bytes[..]);

            assert!(KeyValuePair::decode(&mut buf).is_err());
        }
    }
}
