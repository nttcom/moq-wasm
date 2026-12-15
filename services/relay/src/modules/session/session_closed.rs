use moqt::TransportSendError;

pub(crate) fn is_session_closed(error: &TransportSendError) -> bool {
    matches!(
        error,
        TransportSendError::ConnectionLost { .. } | TransportSendError::SessionError { .. }
    )
}
