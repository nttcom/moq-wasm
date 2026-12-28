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
    version::draft18::codec::DecodeError,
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

/// What reading one item off a stream can fail with.
#[derive(Debug, Error)]
pub(crate) enum FrameReceiveError {
    #[error("stream closed: {0}")]
    Closed(ReadError),
    #[error("failed to decode stream data: {reason}")]
    Decode {
        /// The session close code a draft-18 decoder named, when the peer
        /// broke a rule.
        code: Option<TerminationErrorCode>,
        reason: String,
    },
}

impl From<FrameReceiveError> for StreamReceiveError {
    fn from(error: FrameReceiveError) -> Self {
        match error {
            FrameReceiveError::Closed(error) => Self::Closed(error),
            FrameReceiveError::Decode { reason, .. } => Self::Decode(reason),
        }
    }
}

#[derive(Debug)]
pub struct StreamReceiver<const U: usize, D: Decoder> {
    framed_read: FramedRead<Reader, D>,
}

impl<const U: usize, D: Decoder<Error = std::io::Error>> StreamReceiver<U, D> {
    pub(crate) fn new(receive_stream: BoxedReceiveStream, decoder: D) -> Self {
        let inner = Reader::new(receive_stream);
        let framed_read = FramedRead::with_capacity(inner, decoder, U);
        Self { framed_read }
    }

    pub(crate) fn stop(&mut self, error_code: u64) {
        self.framed_read.get_mut().stop(error_code);
    }

    pub(crate) async fn receive(&mut self) -> Result<Option<D::Item>, FrameReceiveError> {
        let item = self.framed_read.next().await;
        match item {
            Some(Ok(item)) => Ok(Some(item)),
            Some(Err(error)) => match transport_error(&error) {
                Some(read_error) => Err(FrameReceiveError::Closed(read_error.clone())),
                None => {
                    let code = match error.get_ref().and_then(|inner| inner.downcast_ref()) {
                        Some(DecodeError::Violation { code, .. }) => Some(*code),
                        _ => None,
                    };
                    Err(FrameReceiveError::Decode {
                        code,
                        reason: error.to_string(),
                    })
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

    use super::{FrameReceiveError, UniStreamReceiver};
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
            Err(FrameReceiveError::Closed(ReadError::ConnectionLost))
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
            Err(FrameReceiveError::Closed(ReadError::Reset(0)))
        ));
    }

    #[tokio::test]
    async fn unknown_stream_type_is_reported_as_decode_error() {
        // Arrange
        let mut receiver = receiver_reading(Ok(&[0x01]));

        // Act
        let result = receiver.receive().await;

        // Assert
        assert!(matches!(result, Err(FrameReceiveError::Decode { .. })));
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
            matches!(result, Err(FrameReceiveError::Decode { .. })),
            "{result:?}"
        );
    }
}
