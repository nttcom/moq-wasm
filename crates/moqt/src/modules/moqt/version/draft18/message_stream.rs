use bytes::BytesMut;
use tokio_util::codec::Decoder;

use super::{
    Revision,
    codec::DecodeError,
    messages::{Message, decode_message, take_message},
};
use crate::modules::moqt::data_plane::stream::stream_receiver::StreamReceiver;

pub(crate) type MessageReceiver = StreamReceiver<1024, MessageDecoder>;

#[derive(Debug)]
pub(crate) struct MessageDecoder(pub(crate) Revision);

impl Decoder for MessageDecoder {
    type Item = Message;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match take_message(self.0, src) {
            Ok((message_type, payload)) => Ok(Some(decode_message(self.0, message_type, payload)?)),
            Err(DecodeError::NeedMoreData) => Ok(None),
            Err(violation) => Err(violation.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::codec::Decoder;

    use super::{MessageDecoder, Revision};
    use crate::modules::{
        moqt::version::draft18::messages::{SETUP, frame},
        test_support::wire_noise,
    };

    #[test]
    fn a_framed_message_of_every_type_decodes_or_is_refused() {
        for revision in [Revision::Draft18, Revision::Draft23] {
            for message_type in (0..=0x7f).chain([SETUP]) {
                for payload in wire_noise() {
                    // Arrange
                    let mut frame = frame(revision, message_type, &payload).unwrap();

                    // Act
                    let decoded = MessageDecoder(revision).decode(&mut frame);

                    // Assert: a malformed payload does not wait for more bytes
                    assert!(
                        matches!(decoded, Ok(Some(_))) && frame.is_empty() || decoded.is_err(),
                        "{revision:?} {message_type:#x} {payload:02x?}: {decoded:?}, {} bytes left",
                        frame.len()
                    );
                }
            }
        }
    }
}
