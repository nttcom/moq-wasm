use crate::modules::transport::{read_error::ReadError, transport_connection::BoxedReceiveStream};
use futures::StreamExt;
use thiserror::Error;
use tokio_util::codec::{Decoder, FramedRead};

use crate::modules::moqt::{
    control_plane::constants::TerminationErrorCode,
    data_plane::{
        codec::{tokio_reader::Reader, uni_stream_decoder::UniStreamDecoder},
        malformed_track_error::MalformedTrackError,
    },
    version::draft18::codec::{CloseCode, DecodeError},
};

pub(crate) type UniStreamReceiver = StreamReceiver<{ 64 * 1024 }, UniStreamDecoder>;

#[derive(Debug, Error, Clone)]
#[non_exhaustive]
pub enum StreamReceiveError {
    #[error("stream closed: {0}")]
    Closed(ReadError),
    #[error("failed to decode stream data: {0}")]
    Decode(String),
    /// The stream decoded but violates the protocol, e.g. an unknown Object
    /// Status (draft-14 §10.2.1.1). The caller should close the session.
    #[error("protocol violation: {0}")]
    ProtocolViolation(String),
    /// An object of the stream makes its track malformed; the object is not
    /// returned.
    #[error(transparent)]
    MalformedTrack(MalformedTrackError),
}

#[derive(Debug)]
pub struct StreamReceiver<const U: usize, D: Decoder> {
    framed_read: FramedRead<Reader, D>,
    decode_error: Option<DecodeError>,
}

impl<const U: usize, D: Decoder<Error = std::io::Error>> StreamReceiver<U, D> {
    pub(crate) fn new(receive_stream: BoxedReceiveStream, decoder: D) -> Self {
        let inner = Reader::new(receive_stream);
        let framed_read = FramedRead::with_capacity(inner, decoder, U);
        Self {
            framed_read,
            decode_error: None,
        }
    }

    /// The session close code a draft-18 decoder named, when the last
    /// receive failed because the peer broke a rule. A FIN inside an Object
    /// is only a SHOULD (§11.4) and names none.
    pub(crate) fn violation_code(&self) -> Option<TerminationErrorCode> {
        match self.decode_error {
            Some(DecodeError::Violation {
                code, close_code, ..
            }) if close_code != Some(CloseCode::TruncatedObject) => Some(code),
            _ => None,
        }
    }

    /// The draft-23 session close code of the last decode failure.
    pub(crate) fn close_code(&self) -> Option<CloseCode> {
        self.decode_error.as_ref().and_then(DecodeError::close_code)
    }

    /// The last decode failure was a length over this implementation's own
    /// limit, which breaks no rule of the draft.
    pub(crate) fn over_local_limit(&self) -> bool {
        matches!(self.decode_error, Some(DecodeError::LengthOverLimit(_)))
    }

    pub(crate) fn stop(&mut self, error_code: u64) {
        self.framed_read.get_mut().stop(error_code);
    }

    pub async fn receive(&mut self) -> Result<Option<D::Item>, StreamReceiveError> {
        let item = self.framed_read.next().await;
        match item {
            Some(Ok(item)) => Ok(Some(item)),
            Some(Err(error)) => match transport_error(&error) {
                Some(read_error) => Err(StreamReceiveError::Closed(read_error.clone())),
                None => {
                    self.decode_error = error
                        .get_ref()
                        .and_then(|inner| inner.downcast_ref::<DecodeError>())
                        .cloned();
                    Err(StreamReceiveError::Decode(error.to_string()))
                }
            },
            None => {
                tracing::debug!("Stream has ended");
                Ok(None)
            }
        }
    }
}

fn transport_error(error: &std::io::Error) -> Option<&ReadError> {
    error.get_ref()?.downcast_ref()
}

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use super::{StreamReceiveError, UniStreamReceiver};
    use crate::{
        modules::moqt::data_plane::object::subgroup::{SubgroupHeader, SubgroupId},
        modules::{
            moqt::data_plane::codec::uni_stream_decoder::UniStreamDecoder,
            transport::{
                read_error::ReadError, transport_receive_stream::MockTransportReceiveStream,
            },
        },
    };

    fn receiver_reading(result: Result<&'static [u8], ReadError>) -> UniStreamReceiver {
        let mut receive_stream = MockTransportReceiveStream::new();
        receive_stream
            .expect_poll_read()
            .returning(move |_, buf| Poll::Ready(result.clone().map(|bytes| buf.put_slice(bytes))));
        UniStreamReceiver::new(Box::new(receive_stream), UniStreamDecoder::new())
    }

    #[tokio::test]
    async fn connection_loss_is_reported_as_closed() {
        // Arrange
        let mut receiver = receiver_reading(Err(ReadError::ConnectionLost));

        // Act
        let result = receiver.receive().await;

        // Assert
        assert!(matches!(
            result,
            Err(StreamReceiveError::Closed(ReadError::ConnectionLost))
        ));
    }

    #[tokio::test]
    async fn stream_reset_is_reported_as_closed() {
        // Arrange
        let mut receiver = receiver_reading(Err(ReadError::Reset(0)));

        // Act
        let result = receiver.receive().await;

        // Assert
        assert!(matches!(
            result,
            Err(StreamReceiveError::Closed(ReadError::Reset(0)))
        ));
    }

    #[tokio::test]
    async fn unknown_stream_type_is_reported_as_decode_error() {
        // Arrange
        let mut receiver = receiver_reading(Ok(&[0x01]));

        // Act
        let result = receiver.receive().await;

        // Assert
        assert!(matches!(result, Err(StreamReceiveError::Decode(_))));
    }

    #[tokio::test]
    async fn a_stream_ending_inside_an_object_is_reported_as_decode_error() {
        // Arrange: a subgroup header, then an object's id delta and a payload
        // length of 8 with no payload, then FIN
        let mut bytes = SubgroupHeader::new(1, 0, SubgroupId::None, 0, false, false)
            .encode()
            .unwrap()
            .to_vec();
        bytes.extend_from_slice(&[0x00, 0x08]);
        let mut chunks = vec![bytes].into_iter();
        let mut receive_stream = MockTransportReceiveStream::new();
        receive_stream.expect_poll_read().returning(move |_, buf| {
            if let Some(chunk) = chunks.next() {
                buf.put_slice(&chunk);
            }
            Poll::Ready(Ok(()))
        });
        let mut receiver =
            UniStreamReceiver::new(Box::new(receive_stream), UniStreamDecoder::new());
        receiver
            .receive()
            .await
            .unwrap()
            .expect("the subgroup header");
        receiver
            .receive()
            .await
            .unwrap()
            .expect("the object's head");

        // Act
        let result = receiver.receive().await;

        // Assert
        assert!(
            matches!(result, Err(StreamReceiveError::Decode(_))),
            "{result:?}"
        );
    }
}
