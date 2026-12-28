use bytes::{Buf, TryGetError};

pub trait BufGetExt {
    fn try_get_varint(&mut self) -> Result<u64, TryGetError>;
}
impl<T: Buf> BufGetExt for T {
    fn try_get_varint(&mut self) -> Result<u64, TryGetError> {
        if let Some(head) = self.chunk().first() {
            let def_head = *head;
            match def_head >> 6 {
                0 => self.try_get_u8().map(u64::from),
                1 => self.try_get_u16().map(|v| (v & 0x3FFF) as u64),
                2 => self.try_get_u32().map(|v| (v & 0x3FFF_FFFF) as u64),
                3 => self.try_get_u64().map(|v| v & 0x3FFF_FFFF_FFFF_FFFF),
                _ => unreachable!(),
            }
        } else {
            Err(TryGetError {
                requested: 1,
                available: self.remaining(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    mod success {
        use crate::modules::extensions::buf_get_ext::BufGetExt;
        use bytes::BytesMut;

        #[test]
        fn try_get_varint_1_byte() {
            let bytes = BytesMut::from(&[3, 4, 5, 6][..]);
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert_eq!(result, Ok(3));
        }

        #[test]
        fn try_get_varint_2_bytes() {
            let bytes = BytesMut::from(&[70, 5, 15, 27][..]);
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert_eq!(result, Ok(1541));
        }

        #[test]
        fn try_get_varint_4_bytes() {
            let bytes = BytesMut::from(&[128, 2, 0, 0, 8, 5][..]);
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert_eq!(result, Ok(131072));
        }

        #[test]
        fn try_get_varint_8_bytes() {
            let bytes = BytesMut::from(&[240, 0, 0, 0, 0, 0, 0, 14, 9][..]);
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert_eq!(result, Ok(3458764513820540942));
        }
    }
    mod failure {
        use bytes::BytesMut;

        use crate::modules::extensions::buf_get_ext::BufGetExt;

        #[test]
        fn try_get_varint_failed() {
            let bytes = BytesMut::new();
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert!(result.is_err());
        }

        #[test]
        fn try_get_varint_2_bytes_failed() {
            let bytes = BytesMut::from(&[64][..]);
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert!(result.is_err());
        }

        #[test]
        fn try_get_varint_4_bytes_failed() {
            let bytes = BytesMut::from(&[128, 0][..]);
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert!(result.is_err());
        }

        #[test]
        fn try_get_varint_8_bytes_failed() {
            let bytes = BytesMut::from(&[255, 0][..]);
            let mut bytes = std::io::Cursor::new(&bytes[..]);
            let result = bytes.try_get_varint();
            assert!(result.is_err());
        }
    }
}
