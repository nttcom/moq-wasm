use thiserror::Error;
use tokio::sync::Mutex;

use crate::{
    TrackObject,
    fetch::{Fetch as FetchPart, FetchDataReceiver},
    modules::client::subscription::ReceivedObject,
    object::{DataStreamResetCode, ReadError, StreamReceiveError},
};

/// The response to one Standalone FETCH (draft-14 §9.16.1).
pub struct Fetch {
    receiver: Mutex<FetchDataReceiver>,
}

impl Fetch {
    pub(super) fn new(receiver: FetchDataReceiver) -> Self {
        Self {
            receiver: Mutex::new(receiver),
        }
    }

    /// The next object with a payload; `None` once the response ends.
    pub async fn next(&self) -> Result<Option<ReceivedObject>, FetchReadError> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let part = match receiver.receive().await {
                Ok(part) => part,
                Err(error) => return Err(read_error(&receiver, error)),
            };
            match part {
                FetchPart::Object(object) => {
                    if let Some(object) = TrackObject::from_object(object) {
                        return Ok(Some(object.into()));
                    }
                }
                FetchPart::UnknownRange { .. } => {}
                FetchPart::End => return Ok(None),
            }
        }
    }
}

fn read_error(receiver: &FetchDataReceiver, error: anyhow::Error) -> FetchReadError {
    match error.downcast_ref::<StreamReceiveError>() {
        Some(StreamReceiveError::Closed(ReadError::Reset(code))) => {
            FetchReadError::Reset(receiver.version().data_stream_reset_code_from_wire(*code))
        }
        _ => FetchReadError::Receive(error),
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FetchReadError {
    /// The publisher reset the stream with this code (draft-14 §13.1.8,
    /// draft-18 §15.10.4).
    #[error("fetch stream reset with {}", .0.name())]
    Reset(DataStreamResetCode),
    #[error(transparent)]
    Receive(anyhow::Error),
}

#[cfg(test)]
mod tests {
    use super::{Fetch, FetchReadError};
    use crate::{
        modules::test_support::{fetched_draft18_stream, fetched_stream, within},
        object::DataStreamResetCode,
    };

    #[tokio::test]
    async fn a_draft14_fetch_the_publisher_resets_fails_with_the_reset_code() {
        // Arrange
        let stream = fetched_stream("client-fetch-draft14-reset").await;
        let fetch = Fetch::new(stream.receiver);

        // Act
        within(stream.sender.reset(DataStreamResetCode::MalformedTrack))
            .await
            .unwrap();
        let result = within(fetch.next()).await;

        // Assert
        assert!(
            matches!(
                result,
                Err(FetchReadError::Reset(DataStreamResetCode::MalformedTrack))
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_draft18_fetch_the_publisher_resets_fails_with_the_reset_code() {
        // Arrange
        let stream = fetched_draft18_stream("client-fetch-draft18-reset").await;
        let fetch = Fetch::new(stream.receiver);

        // Act
        within(
            stream
                .sender
                .reset(DataStreamResetCode::UnknownObjectStatus),
        )
        .await
        .unwrap();
        let result = within(fetch.next()).await;

        // Assert: draft-18 has its own code for it (§15.10.4), draft-14 none
        assert!(
            matches!(
                result,
                Err(FetchReadError::Reset(
                    DataStreamResetCode::UnknownObjectStatus
                ))
            ),
            "{result:?}"
        );
    }
}
