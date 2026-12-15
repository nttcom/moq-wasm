use crate::modules::moqt::control_plane::control_messages::util;
use anyhow::Context;
use bytes::BytesMut;

use crate::modules::moqt::names::TrackNamespace;

#[derive(Debug, Clone, PartialEq)]
pub struct PublishNamespaceDone {
    pub track_namespace: TrackNamespace,
}

impl PublishNamespaceDone {
    pub fn new(track_namespace: TrackNamespace) -> Self {
        Self { track_namespace }
    }

    pub fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let track_namespace_tuple = util::get_track_namespace(buf).context("track namespace")?;

        Ok(Self {
            track_namespace: track_namespace_tuple,
        })
    }

    pub fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut payload = BytesMut::new();
        util::put_track_namespace(&mut payload, &self.track_namespace)?;
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::PublishNamespaceDone;
    use crate::modules::moqt::names::TrackNamespace;

    #[test]
    fn encode() {
        let message = PublishNamespaceDone::new(TrackNamespace::from(["room", "member"]));
        let buf = message.encode().unwrap();

        let expected = [2, 4, 114, 111, 111, 109, 6, 109, 101, 109, 98, 101, 114];
        assert_eq!(buf.as_ref(), expected.as_slice());
    }

    #[test]
    fn decode() {
        let bytes = [2, 4, 114, 111, 111, 109, 6, 109, 101, 109, 98, 101, 114];
        let mut cursor = std::io::Cursor::new(bytes.as_slice());

        let message = PublishNamespaceDone::decode(&mut cursor).unwrap();

        assert_eq!(
            message,
            PublishNamespaceDone::new(TrackNamespace::from(["room", "member"]))
        );
    }
}
