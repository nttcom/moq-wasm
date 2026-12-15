use crate::modules::extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt};
use crate::modules::moqt::control_plane::control_messages::util;
use anyhow::Context;
use bytes::BytesMut;

use crate::modules::moqt::names::TrackNamespace;

#[derive(Debug, Clone, PartialEq)]
pub struct PublishNamespaceCancel {
    pub track_namespace: TrackNamespace,
    pub error_code: u64,
    pub error_reason: String,
}

impl PublishNamespaceCancel {
    pub fn new(track_namespace: TrackNamespace, error_code: u64, error_reason: String) -> Self {
        Self {
            track_namespace,
            error_code,
            error_reason,
        }
    }

    pub fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let track_namespace = util::get_track_namespace(buf).context("track namespace")?;
        let error_code = buf.try_get_varint().context("error code")?;
        let error_reason = util::get_reason_phrase(buf).context("error reason")?;

        Ok(Self {
            track_namespace,
            error_code,
            error_reason,
        })
    }

    pub fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut payload = BytesMut::new();
        util::put_track_namespace(&mut payload, &self.track_namespace)?;
        payload.put_varint(self.error_code)?;
        util::put_reason_phrase(&mut payload, &self.error_reason)?;
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    mod success {
        use super::super::PublishNamespaceCancel;
        use crate::modules::moqt::names::TrackNamespace;

        #[test]
        fn packetize() {
            let message = PublishNamespaceCancel::new(
                TrackNamespace::from(["room"]),
                1,
                "expired".to_string(),
            );

            let buf = message.encode().unwrap();

            let expected = [
                1, 4, 114, 111, 111, 109, 1, 7, 101, 120, 112, 105, 114, 101, 100,
            ];
            assert_eq!(buf.as_ref(), expected.as_slice());
        }

        #[test]
        fn depacketize() {
            let message = PublishNamespaceCancel::new(
                TrackNamespace::from(["room", "member"]),
                1,
                "expired".to_string(),
            );
            let buf = message.encode().unwrap();

            let mut cursor = std::io::Cursor::new(&buf[..]);
            let decoded = PublishNamespaceCancel::decode(&mut cursor).unwrap();

            assert_eq!(decoded, message);
        }
    }
}
