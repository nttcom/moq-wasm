use thiserror::Error;

use crate::modules::{
    moqt::control_plane::{
        enums::RequestRejection, error_codes::RequestErrorCode, redirect::Redirect,
    },
    transport::{transport_connection::TransportClose, transport_send_stream::TransportSendError},
};

/// The session stays open after `Rejected`, `Redirected` and `Timeout`
/// (draft-14 §12.2).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RequestFailure {
    #[error("peer rejected request {request_id} with {code:?}: {reason}")]
    Rejected {
        request_id: u64,
        code: RequestErrorCode,
        reason: String,
    },
    /// The peer answered REDIRECT (draft-18 §10.6.1): the request may
    /// succeed at `redirect`'s target. `code` gives REDIRECT for it.
    #[error("peer redirected request {request_id} to {redirect:?}: {reason}")]
    Redirected {
        request_id: u64,
        redirect: Box<Redirect>,
        reason: String,
    },
    #[error("request timed out")]
    Timeout,
    /// Carries how the transport closed, when it reported that in time.
    #[error("the session closed before the response arrived{}", close_suffix(.0.as_ref()))]
    SessionClosed(Option<TransportClose>),
    /// This side withdrew the request before its response arrived (e.g.
    /// PUBLISH_NAMESPACE_DONE on a pending PUBLISH_NAMESPACE, draft-18 §3.3.2),
    /// or a SUBSCRIBE was withdrawn because the peer's PUBLISH of its track
    /// arrived first; that PUBLISH comes as `SessionEvent::Publish` (draft-18
    /// §5.1). The session stays open.
    #[error("the request was withdrawn before its response arrived")]
    Withdrawn,
    #[error("failed to send the request: {0}")]
    Send(#[from] TransportSendError),
    #[error("protocol violation: {0}")]
    ProtocolViolation(&'static str),
    /// The track carries a Mandatory Track Property the peer's draft cannot
    /// carry (draft-14 has no Track Properties; draft-18 §2.5.1), so the
    /// request was not sent.
    #[error("the peer cannot understand the track's Mandatory Track Properties")]
    TrackNotUnderstood,
    /// A PUBLISH for a track the peer's SUBSCRIBE_TRACKS covers was not
    /// sent: the peer's stream limit was reached, so PUBLISH_BLOCKED went on
    /// that SUBSCRIBE_TRACKS, or PUBLISH_BLOCKED had already gone out for the
    /// track on it. No PUBLISH for the track follows while that
    /// SUBSCRIBE_TRACKS lives (draft-18 §6.1 MUST NOT). draft-14 never fails
    /// so.
    #[error("no stream for the PUBLISH; PUBLISH_BLOCKED was sent")]
    PublishBlocked,
    /// `Publisher::begin_publish_subscribed_namespace` sent nothing (draft-18
    /// §10.18); draft-14 never returns it.
    #[error("no namespace subscription of the peer covers the namespace")]
    NoNamespaceSubscription,
    /// The connection has a subscription to the track in this request's role
    /// that the other kind of request started (a PUBLISH for a SUBSCRIBE, a
    /// SUBSCRIBE for a PUBLISH), which draft-18 §5.1 forbids (applied to
    /// draft-14 as well), so the request was not sent. The session stays
    /// open.
    ///
    /// draft-23 allows both, and a subscriber declines the PUBLISH of a track
    /// it has sent a SUBSCRIBE for: `publish()` fails with this after the
    /// PUBLISH_ERROR, and the SUBSCRIBE delivers the track.
    #[error("the other kind of request holds the track in this role")]
    DuplicateSubscription,
    /// The Range Filters ask for more ranges than the peer's
    /// MAX_FILTER_RANGES (draft-23 §9.1.6); nothing was sent. `peer_limit` is
    /// 0 when the peer allows none, always so before draft-23.
    #[error("the peer allows {peer_limit} filter ranges, not {requested}")]
    RangeFiltersUnsupported { requested: u64, peer_limit: u64 },
    /// A TRACK_PROPERTY_FILTER on a SUBSCRIBE or FETCH, which draft-23
    /// allows only on SUBSCRIBE_TRACKS; nothing was sent.
    #[error("a SUBSCRIBE or FETCH takes no track property filter")]
    TrackPropertyFilterNotAllowed,
}

impl RequestFailure {
    pub(crate) fn mismatched_response() -> Self {
        Self::ProtocolViolation("response type does not match the request")
    }

    /// The code the peer rejected the request with, TIMEOUT when no response
    /// came, NOT_SUPPORTED for Range Filters the peer does not allow, and INTERNAL_ERROR for a failure on this side or of the session.
    pub fn code(&self) -> RequestErrorCode {
        match self {
            Self::Rejected { code, .. } => *code,
            Self::Redirected { .. } => RequestErrorCode::Redirect,
            Self::Timeout => RequestErrorCode::Timeout,
            Self::RangeFiltersUnsupported { .. } => RequestErrorCode::NotSupported,
            _ => RequestErrorCode::InternalError,
        }
    }

    pub fn reason(&self) -> String {
        match self {
            Self::Rejected { reason, .. } | Self::Redirected { reason, .. } => reason.clone(),
            failure => failure.to_string(),
        }
    }

    /// Where the peer's REDIRECT sends the request.
    pub fn redirect(&self) -> Option<&Redirect> {
        match self {
            Self::Redirected { redirect, .. } => Some(redirect.as_ref()),
            _ => None,
        }
    }
}

impl From<RequestRejection> for RequestFailure {
    fn from(rejection: RequestRejection) -> Self {
        let RequestRejection {
            request_id,
            code,
            reason,
            redirect,
        } = rejection;
        match redirect {
            Some(redirect) => Self::Redirected {
                request_id,
                redirect: Box::new(redirect),
                reason,
            },
            None => Self::Rejected {
                request_id,
                code,
                reason,
            },
        }
    }
}

fn close_suffix(close: Option<&TransportClose>) -> String {
    match close {
        None => String::new(),
        Some(TransportClose { code: None, reason }) => format!(": {reason}"),
        Some(TransportClose {
            code: Some(code),
            reason,
        }) if reason.is_empty() => format!(": code {code}"),
        Some(TransportClose {
            code: Some(code),
            reason,
        }) => format!(": {reason} (code {code})"),
    }
}

pub(crate) fn record_outcome<T>(result: Result<T, RequestFailure>) -> Result<T, RequestFailure> {
    let outcome = match &result {
        Ok(_) => "ok",
        Err(RequestFailure::Rejected { .. } | RequestFailure::Redirected { .. }) => "rejected",
        Err(RequestFailure::Timeout) => "timeout",
        Err(_) => "failed",
    };
    tracing::Span::current().record("outcome", outcome);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_closed(code: Option<u32>, reason: &str) -> String {
        RequestFailure::SessionClosed(Some(TransportClose {
            code,
            reason: reason.to_string(),
        }))
        .to_string()
    }

    #[test]
    fn session_closed_reads_the_peers_reason_and_code() {
        // Act / Assert
        assert_eq!(
            session_closed(Some(24), "authorization token expired"),
            "the session closed before the response arrived: authorization token expired (code 24)"
        );
    }

    #[test]
    fn session_closed_reads_the_code_alone_without_a_reason() {
        // Act / Assert
        assert_eq!(
            session_closed(Some(0), ""),
            "the session closed before the response arrived: code 0"
        );
    }

    #[test]
    fn session_closed_reads_a_transport_failure_without_a_code() {
        // Act / Assert
        assert_eq!(
            session_closed(None, "timed out"),
            "the session closed before the response arrived: timed out"
        );
    }

    #[test]
    fn session_closed_reads_the_bare_text_without_a_close() {
        // Act / Assert
        assert_eq!(
            RequestFailure::SessionClosed(None).to_string(),
            "the session closed before the response arrived"
        );
    }

    #[test]
    fn code_is_the_peers_or_the_one_for_the_failure() {
        // Arrange
        let rejected = RequestFailure::Rejected {
            request_id: 1,
            code: RequestErrorCode::TrackDoesNotExist,
            reason: "no such track".to_string(),
        };

        // Act / Assert: a rejection keeps the peer's code
        assert_eq!(rejected.code(), RequestErrorCode::TrackDoesNotExist);
        // Act / Assert: no response means TIMEOUT
        assert_eq!(RequestFailure::Timeout.code(), RequestErrorCode::Timeout);
        // Act / Assert: any other failure is this side's or the session's
        assert_eq!(
            RequestFailure::Withdrawn.code(),
            RequestErrorCode::InternalError
        );
    }

    #[test]
    fn a_rejection_with_a_redirect_reads_as_redirected() {
        // Arrange
        let redirect = Redirect {
            connect_uri: "moqt://relay-b.example".to_string(),
            ..Redirect::default()
        };
        let rejection = RequestRejection {
            request_id: 3,
            code: RequestErrorCode::Redirect,
            reason: "moved".to_string(),
            redirect: Some(redirect.clone()),
        };

        // Act
        let failure = RequestFailure::from(rejection);

        // Assert
        assert_eq!(failure.code(), RequestErrorCode::Redirect);
        assert_eq!(failure.reason(), "moved");
        assert_eq!(failure.redirect(), Some(&redirect));
    }

    #[test]
    fn reason_is_the_peers_or_the_failures_text() {
        // Arrange
        let rejected = RequestFailure::Rejected {
            request_id: 1,
            code: RequestErrorCode::Unauthorized,
            reason: "token expired".to_string(),
        };

        // Act / Assert: a rejection keeps the peer's reason
        assert_eq!(rejected.reason(), "token expired");
        // Act / Assert: any other failure describes itself
        assert_eq!(RequestFailure::Timeout.reason(), "request timed out");
    }
}
