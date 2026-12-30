use std::fmt;

use moq_wasm::media::{AnnounceError, CatalogParseError, MediaSourceError};
use moq_wasm::{
    ConnectError, PublishTrackError, RequestError, RequestErrorCode, RequestFailure, RequestKind,
    e2ee::E2eeError,
};
use moqt::wire::request_error_code_to_wire;

/// draft-14 defines no code for DUPLICATE_SUBSCRIPTION, so it takes
/// draft-18's (§10.6) on every draft.
const DUPLICATE_SUBSCRIPTION: u64 = 0x19;

/// Every failure a caller handles, each with the reason meant for people.
#[derive(Debug, uniffi::Error)]
pub enum MoqError {
    /// Connecting to the relay failed.
    Connect { reason: String },
    /// The relay refused the token, and refuses the same token again: get a
    /// new one before connecting again.
    Unauthorized { reason: String },
    /// The relay rejected a request, or did not answer it in time. `request`
    /// is the message name, such as `SUBSCRIBE`, and `code` is its error
    /// code: what it means depends on `request`. The numbers are those of
    /// draft-14 whatever draft the session speaks, except
    /// DUPLICATE_SUBSCRIPTION, which takes draft-18's.
    RequestRejected {
        reason: String,
        request: String,
        code: u32,
    },
    /// A request failed because the session closed or could not send it:
    /// connect again.
    SessionClosed { reason: String },
    /// Publishing a track failed for a reason other than a rejected PUBLISH,
    /// such as a conflicting retention or delivery preference.
    PublishTrack { reason: String },
    /// A catalog could not be read.
    CatalogParse { reason: String },
    /// Media could not be configured or pushed, including video pushed before
    /// `configure_video`.
    InvalidMedia { reason: String },
    /// A media source, broadcast or track stopped publishing.
    MediaStopped { reason: String },
    /// An argument could not be used.
    InvalidArgument { reason: String },
    /// Logging could not be installed.
    Logging { reason: String },
    /// Any other failure.
    Other { reason: String },
}

impl MoqError {
    pub(crate) fn invalid_argument(reason: impl Into<String>) -> Self {
        Self::InvalidArgument {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for MoqError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::Connect { reason }
            | Self::Unauthorized { reason }
            | Self::RequestRejected { reason, .. }
            | Self::SessionClosed { reason }
            | Self::PublishTrack { reason }
            | Self::CatalogParse { reason }
            | Self::InvalidMedia { reason }
            | Self::MediaStopped { reason }
            | Self::InvalidArgument { reason }
            | Self::Logging { reason }
            | Self::Other { reason } => reason,
        };
        formatter.write_str(reason)
    }
}

impl std::error::Error for MoqError {}

impl From<uniffi::UnexpectedUniFFICallbackError> for MoqError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Other {
            reason: error.reason,
        }
    }
}

/// A `TokenRefresher` failure, separate from `MoqError` because the callback
/// only fails one way: the refresh request did not return a token.
#[derive(Debug, uniffi::Error)]
pub enum TokenRefreshError {
    Failed { reason: String },
}

impl fmt::Display for TokenRefreshError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed { reason } => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for TokenRefreshError {}

impl From<uniffi::UnexpectedUniFFICallbackError> for TokenRefreshError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failed {
            reason: error.reason,
        }
    }
}

pub(crate) fn connect_error(error: anyhow::Error) -> MoqError {
    let reason = format!("{error:#}");
    match error.downcast_ref::<ConnectError>() {
        Some(ConnectError::Unauthorized(_)) => MoqError::Unauthorized { reason },
        _ => MoqError::Connect { reason },
    }
}

pub(crate) fn request_error(error: RequestError) -> MoqError {
    failed_request(error.kind, &error.failure)
}

pub(crate) fn publish_track_error(error: PublishTrackError) -> MoqError {
    match error {
        error @ (PublishTrackError::OtherDelivery { .. }
        | PublishTrackError::OtherRetention { .. }) => MoqError::PublishTrack {
            reason: error.to_string(),
        },
        PublishTrackError::Request { failure, .. } => {
            failed_request(RequestKind::Publish, &failure)
        }
        PublishTrackError::Other(error) => MoqError::Other {
            reason: format!("{error:#}"),
        },
        error => MoqError::Other {
            reason: error.to_string(),
        },
    }
}

pub(crate) fn e2ee_error(error: E2eeError) -> MoqError {
    match error {
        E2eeError::Subscribe(error) => request_error(error),
        error @ (E2eeError::UnsupportedMoqtVersion(_)
        | E2eeError::InvalidTrackName(_)
        | E2eeError::TracksRegistered) => MoqError::invalid_argument(error.to_string()),
        error => MoqError::Other {
            reason: format!("{error:#}"),
        },
    }
}

pub(crate) fn catalog_parse_error(error: CatalogParseError) -> MoqError {
    MoqError::CatalogParse {
        reason: error.to_string(),
    }
}

pub(crate) fn media_error(error: MediaSourceError) -> MoqError {
    match error {
        MediaSourceError::InvalidMedia(error) => MoqError::InvalidMedia {
            reason: format!("{error:#}"),
        },
        MediaSourceError::VideoNotConfigured => MoqError::InvalidMedia {
            reason: error.to_string(),
        },
        MediaSourceError::Stopped(error) => MoqError::MediaStopped {
            reason: format!("{error:#}"),
        },
        error => MoqError::Other {
            reason: error.to_string(),
        },
    }
}

pub(crate) fn anyhow_error(error: anyhow::Error) -> MoqError {
    if let Some(AnnounceError::Request { failure, .. }) = error.downcast_ref() {
        return failed_request(RequestKind::PublishNamespace, failure);
    }
    let error = match error.downcast::<PublishTrackError>() {
        Ok(error) => return publish_track_error(error),
        Err(error) => error,
    };
    let error = match error.downcast::<RequestError>() {
        Ok(error) => return request_error(error),
        Err(error) => error,
    };
    let error = match error.downcast::<CatalogParseError>() {
        Ok(error) => return catalog_parse_error(error),
        Err(error) => error,
    };
    let error = match error.downcast::<MediaSourceError>() {
        Ok(error) => return media_error(error),
        Err(error) => error,
    };
    let error = match error.downcast::<E2eeError>() {
        Ok(error) => return e2ee_error(error),
        Err(error) => error,
    };
    MoqError::Other {
        reason: format!("{error:#}"),
    }
}

fn failed_request(kind: RequestKind, failure: &RequestFailure) -> MoqError {
    let request = kind.message_type();
    let reason = format!("{request} failed: {failure}");
    match failure {
        RequestFailure::SessionClosed(_) | RequestFailure::Send(_) => {
            return MoqError::SessionClosed { reason };
        }
        // Withdrawn by this side: nothing was rejected.
        RequestFailure::Withdrawn => return MoqError::Other { reason },
        _ => {}
    }
    let code = match failure.code() {
        RequestErrorCode::DuplicateSubscription => DUPLICATE_SUBSCRIPTION,
        code => request_error_code_to_wire(code, kind),
    };
    MoqError::RequestRejected {
        reason,
        request: request.to_string(),
        code: u32::try_from(code).unwrap_or(u32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_answer_or_a_missing_one_is_a_rejection() {
        // Arrange
        let mapped = |failure| failed_request(RequestKind::Subscribe, &failure);

        // Act
        let timeout = mapped(RequestFailure::Timeout);
        let closed = mapped(RequestFailure::SessionClosed(None));
        let withdrawn = mapped(RequestFailure::Withdrawn);

        // Assert
        assert!(
            matches!(timeout, MoqError::RequestRejected { .. }),
            "{timeout:?}"
        );
        assert!(
            matches!(closed, MoqError::SessionClosed { .. }),
            "{closed:?}"
        );
        assert!(matches!(withdrawn, MoqError::Other { .. }), "{withdrawn:?}");
    }
}
