use moqt::{RequestFailure, TransportSendError};

/// Whether a message was not sent because its session had ended.
pub(crate) fn session_left(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(RequestFailure::SessionClosed(_)))
        || TransportSendError::in_chain(error).is_some_and(is_session_closed)
}

pub(crate) fn is_session_closed(error: &TransportSendError) -> bool {
    matches!(
        error,
        TransportSendError::ConnectionLost { .. } | TransportSendError::SessionError { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_ended_session_counts_as_left() {
        // Arrange
        let gone = anyhow::Error::new(RequestFailure::SessionClosed(None));
        let closed = anyhow::Error::new(TransportSendError::SessionError {
            reason: "webtransport error: closed".to_string(),
        });
        let other = anyhow::anyhow!("session not found");
        let unencodable = anyhow::Error::new(TransportSendError::Unencodable {
            source: anyhow::anyhow!("value of 2^62 or more"),
        });

        // Act / Assert
        assert!(session_left(&gone));
        assert!(session_left(&closed));
        assert!(!session_left(&other));
        assert!(!session_left(&unencodable));
    }
}
