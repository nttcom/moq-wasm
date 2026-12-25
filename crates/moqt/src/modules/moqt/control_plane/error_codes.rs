/// The request a `RequestErrorCode` is sent or received for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Subscribe,
    Publish,
    Fetch,
    TrackStatus,
    PublishNamespace,
    SubscribeNamespace,
}

/// Why a request was rejected (draft-ietf-moq-transport-18 §15.10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestErrorCode {
    InternalError,
    Unauthorized,
    Timeout,
    NotSupported,
    TrackDoesNotExist,
    InvalidRange,
    NoObjects,
    InvalidJoiningRequestId,
    UnknownStatusInRange,
    MalformedTrack,
    MalformedAuthToken,
    ExpiredAuthToken,
    Uninterested,
    NamespacePrefixUnknown,
    NamespacePrefixOverlap,
    GoingAway,
    ExcessiveLoad,
    DuplicateSubscription,
    NamespaceTooLarge,
    UnsupportedExtension,
    /// draft-18 REDIRECT (§10.6.1). A handler's `error` has no target to
    /// send with it and sends INTERNAL_ERROR; its `redirect` sends REDIRECT.
    /// A received REDIRECT fails the request with
    /// `RequestFailure::Redirected`.
    Redirect,
    /// The request cannot be served for now (draft-23). Sent as
    /// INTERNAL_ERROR on draft-18.
    Unavailable,
    /// The filters of SUBSCRIBE_TRACKS conflict (draft-23). Sent as
    /// INTERNAL_ERROR on draft-18.
    ConflictingFilters,
    /// A filter parameter is invalid (draft-23). Sent as INTERNAL_ERROR on
    /// draft-18.
    InvalidFilter,
}

/// PUBLISH_DONE status codes (draft-ietf-moq-transport-18 §15.10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishDoneCode {
    InternalError,
    Unauthorized,
    TrackEnded,
    SubscriptionEnded,
    GoingAway,
    Expired,
    TooFarBehind,
    MalformedTrack,
    UpdateFailed,
    ExcessiveLoad,
    /// The token of the subscription expired (draft-23). Sent as
    /// INTERNAL_ERROR on draft-18.
    ExpiredAuthToken,
}

impl PublishDoneCode {
    /// The code's name in the drafts' PUBLISH_DONE code tables
    /// (draft-18 §15.10.3), e.g. `TRACK_ENDED`. Unlike the
    /// code number, it is the same on every draft.
    pub fn name(self) -> &'static str {
        match self {
            Self::InternalError => "INTERNAL_ERROR",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::TrackEnded => "TRACK_ENDED",
            Self::SubscriptionEnded => "SUBSCRIPTION_ENDED",
            Self::GoingAway => "GOING_AWAY",
            Self::Expired => "EXPIRED",
            Self::TooFarBehind => "TOO_FAR_BEHIND",
            Self::MalformedTrack => "MALFORMED_TRACK",
            Self::UpdateFailed => "UPDATE_FAILED",
            Self::ExcessiveLoad => "EXCESSIVE_LOAD",
            Self::ExpiredAuthToken => "EXPIRED_AUTH_TOKEN",
        }
    }
}

/// Data stream reset codes (draft-ietf-moq-transport-18 §15.10.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataStreamResetCode {
    InternalError,
    Cancelled,
    DeliveryTimeout,
    SessionClosed,
    MalformedTrack,
    GoingAway,
    TooFarBehind,
    UnknownObjectStatus,
    ExpiredAuthToken,
    ExcessiveLoad,
}

impl DataStreamResetCode {
    /// The code's name in the drafts' stream reset code tables
    /// (draft-18 §15.10.4), e.g. `CANCELLED`, the same on
    /// every draft.
    pub fn name(self) -> &'static str {
        match self {
            Self::InternalError => "INTERNAL_ERROR",
            Self::Cancelled => "CANCELLED",
            Self::DeliveryTimeout => "DELIVERY_TIMEOUT",
            Self::SessionClosed => "SESSION_CLOSED",
            Self::MalformedTrack => "MALFORMED_TRACK",
            Self::GoingAway => "GOING_AWAY",
            Self::TooFarBehind => "TOO_FAR_BEHIND",
            Self::UnknownObjectStatus => "UNKNOWN_OBJECT_STATUS",
            Self::ExpiredAuthToken => "EXPIRED_AUTH_TOKEN",
            Self::ExcessiveLoad => "EXCESSIVE_LOAD",
        }
    }
}

type CodeTable = &'static [(RequestErrorCode, u64)];

const COMMON: CodeTable = &[
    (RequestErrorCode::InternalError, 0x0),
    (RequestErrorCode::Unauthorized, 0x1),
    (RequestErrorCode::Timeout, 0x2),
    (RequestErrorCode::NotSupported, 0x3),
];
const AUTH_TOKEN: CodeTable = &[
    (RequestErrorCode::MalformedAuthToken, 0x10),
    (RequestErrorCode::ExpiredAuthToken, 0x12),
];
const SUBSCRIBE: CodeTable = &[
    (RequestErrorCode::TrackDoesNotExist, 0x4),
    (RequestErrorCode::InvalidRange, 0x5),
];
const FETCH: CodeTable = &[
    (RequestErrorCode::TrackDoesNotExist, 0x4),
    (RequestErrorCode::InvalidRange, 0x5),
    (RequestErrorCode::NoObjects, 0x6),
    (RequestErrorCode::InvalidJoiningRequestId, 0x7),
    (RequestErrorCode::UnknownStatusInRange, 0x8),
    (RequestErrorCode::MalformedTrack, 0x9),
];
const UNINTERESTED: CodeTable = &[(RequestErrorCode::Uninterested, 0x4)];
const SUBSCRIBE_NAMESPACE: CodeTable = &[
    (RequestErrorCode::NamespacePrefixUnknown, 0x4),
    (RequestErrorCode::NamespacePrefixOverlap, 0x5),
];

fn request_error_table(kind: RequestKind) -> impl Iterator<Item = (RequestErrorCode, u64)> {
    let (specific, auth_token) = match kind {
        RequestKind::Subscribe | RequestKind::TrackStatus => (SUBSCRIBE, AUTH_TOKEN),
        RequestKind::Fetch => (FETCH, AUTH_TOKEN),
        RequestKind::Publish => (UNINTERESTED, &[][..]),
        RequestKind::PublishNamespace => (UNINTERESTED, AUTH_TOKEN),
        RequestKind::SubscribeNamespace => (SUBSCRIBE_NAMESPACE, AUTH_TOKEN),
    };
    COMMON.iter().chain(specific).chain(auth_token).copied()
}

/// The number the browser and Python SDKs report as the `code` of a failed
/// request, per `kind`; it is not what goes on the wire. Returns
/// INTERNAL_ERROR (0x0) when `kind` has no number for `code`.
/// UNSUPPORTED_EXTENSION reports as NOT_SUPPORTED. MALFORMED_TRACK, which only
/// FETCH numbers, is expected to report as INTERNAL_ERROR and is logged at
/// DEBUG; any other code at WARN.
pub fn request_error_code_to_wire(code: RequestErrorCode, kind: RequestKind) -> u64 {
    let code = match code {
        RequestErrorCode::UnsupportedExtension => RequestErrorCode::NotSupported,
        code => code,
    };
    request_error_table(kind)
        .find(|(defined, _)| *defined == code)
        .map(|(_, value)| value)
        .unwrap_or_else(|| {
            if code == RequestErrorCode::MalformedTrack {
                tracing::debug!(
                    ?kind,
                    "MALFORMED_TRACK has no number for request kind; reporting INTERNAL_ERROR"
                );
            } else {
                tracing::warn!(
                    error_code = ?code,
                    message_type = ?kind,
                    "error code has no number for request kind; reporting INTERNAL_ERROR"
                );
            }
            0x0
        })
}

#[cfg(test)]
mod tests {
    use super::{
        PublishDoneCode, RequestErrorCode, RequestKind, request_error_code_to_wire,
        request_error_table,
    };
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    struct LoggedLevels(Arc<Mutex<Vec<tracing::Level>>>);

    impl<S: tracing::Subscriber> Layer<S> for LoggedLevels {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0.lock().unwrap().push(*event.metadata().level());
        }
    }

    fn logged_levels<T>(f: impl FnOnce() -> T) -> (T, Vec<tracing::Level>) {
        let levels = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(LoggedLevels(levels.clone()));
        let value = {
            let _default = crate::modules::test_support::set_default_subscriber(subscriber);
            f()
        };
        let levels = levels.lock().unwrap().clone();
        (value, levels)
    }

    #[test]
    fn malformed_track_on_a_subscribe_goes_as_internal_error_logged_at_debug() {
        for kind in [RequestKind::Subscribe, RequestKind::TrackStatus] {
            // Act
            let (wire, levels) = logged_levels(|| {
                request_error_code_to_wire(RequestErrorCode::MalformedTrack, kind)
            });

            // Assert: only FETCH numbers MALFORMED_TRACK, so INTERNAL_ERROR (0x0)
            // is its expected stand-in
            assert_eq!(wire, 0x0, "{kind:?}");
            assert_eq!(levels, vec![tracing::Level::DEBUG], "{kind:?}");
        }
    }

    #[test]
    fn another_undefined_code_goes_as_internal_error_logged_at_warn() {
        // Act
        let (wire, levels) = logged_levels(|| {
            request_error_code_to_wire(RequestErrorCode::NoObjects, RequestKind::Subscribe)
        });

        // Assert
        assert_eq!(wire, 0x0);
        assert_eq!(levels, vec![tracing::Level::WARN]);
    }

    const ALL_KINDS: [RequestKind; 6] = [
        RequestKind::Subscribe,
        RequestKind::Publish,
        RequestKind::Fetch,
        RequestKind::TrackStatus,
        RequestKind::PublishNamespace,
        RequestKind::SubscribeNamespace,
    ];

    #[test]
    fn every_numbered_request_error_code_reports_its_number() {
        for kind in ALL_KINDS {
            for (code, value) in request_error_table(kind) {
                // Act / Assert
                assert_eq!(
                    request_error_code_to_wire(code, kind),
                    value,
                    "{code:?} {kind:?}"
                );
            }
        }
    }

    #[test]
    fn request_error_code_undefined_for_the_request_kind_reports_internal_error() {
        // Act / Assert
        assert_eq!(
            request_error_code_to_wire(RequestErrorCode::Uninterested, RequestKind::Subscribe),
            0x0
        );
        assert_eq!(
            request_error_code_to_wire(RequestErrorCode::MalformedAuthToken, RequestKind::Publish),
            0x0
        );
    }

    #[test]
    fn unsupported_extension_reports_not_supported() {
        for kind in [RequestKind::Subscribe, RequestKind::Fetch] {
            // Act / Assert
            assert_eq!(
                request_error_code_to_wire(RequestErrorCode::UnsupportedExtension, kind),
                0x3,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_publish_done_code_is_named_as_the_drafts_name_it() {
        // Act / Assert: draft-18 §15.10.3
        assert_eq!(PublishDoneCode::TrackEnded.name(), "TRACK_ENDED");
        assert_eq!(PublishDoneCode::InternalError.name(), "INTERNAL_ERROR");
    }
}
