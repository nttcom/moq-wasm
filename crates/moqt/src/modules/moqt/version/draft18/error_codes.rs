use super::Revision;
use crate::modules::moqt::control_plane::error_codes::{
    DataStreamResetCode, PublishDoneCode, RequestErrorCode,
};

wire_codes! {
    RequestErrorCode: draft18_request_error_to_wire, draft18_request_error_from_wire {
        InternalError | UnknownStatusInRange | Unavailable | ConflictingFilters | InvalidFilter = 0x0,
        Unauthorized = 0x1,
        Timeout = 0x2,
        NotSupported = 0x3,
        MalformedAuthToken = 0x4,
        ExpiredAuthToken = 0x5,
        GoingAway = 0x6,
        ExcessiveLoad = 0x9,
        TrackDoesNotExist | NamespacePrefixUnknown = 0x10,
        InvalidRange | NoObjects = 0x11,
        MalformedTrack = 0x12,
        DuplicateSubscription = 0x19,
        Uninterested = 0x20,
        NamespacePrefixOverlap = 0x30,
        NamespaceTooLarge = 0x31,
        InvalidJoiningRequestId = 0x32,
        UnsupportedExtension = 0x33,
        Redirect = 0x34,
    }
}

wire_codes! {
    PublishDoneCode: draft18_publish_done_to_wire, draft18_publish_done_from_wire {
        InternalError | ExpiredAuthToken = 0x0,
        Unauthorized = 0x1,
        TrackEnded = 0x2,
        SubscriptionEnded = 0x3,
        GoingAway = 0x4,
        TooFarBehind = 0x5,
        Expired = 0x6,
        UpdateFailed = 0x8,
        ExcessiveLoad = 0x9,
        MalformedTrack = 0x12,
    }
}

wire_codes! {
    DataStreamResetCode: draft18_stream_reset_to_wire, draft18_stream_reset_from_wire {
        InternalError = 0x0,
        Cancelled = 0x1,
        DeliveryTimeout = 0x2,
        SessionClosed = 0x3,
        GoingAway = 0x4,
        TooFarBehind = 0x5,
        UnknownObjectStatus = 0x6,
        ExpiredAuthToken = 0x7,
        ExcessiveLoad = 0x9,
        MalformedTrack = 0x12,
    }
}

wire_codes! {
    RequestErrorCode: draft23_request_error_to_wire, draft23_request_error_from_wire {
        InternalError | UnknownStatusInRange | InvalidJoiningRequestId = 0x0,
        Unauthorized = 0x1,
        Timeout = 0x2,
        NotSupported | DuplicateSubscription | NamespacePrefixOverlap = 0x3,
        MalformedAuthToken = 0x4,
        ExpiredAuthToken = 0x5,
        GoingAway = 0x6,
        ExcessiveLoad = 0x9,
        Unavailable = 0xA,
        TrackDoesNotExist | NamespacePrefixUnknown = 0x10,
        InvalidRange | NoObjects = 0x11,
        MalformedTrack = 0x12,
        Uninterested = 0x20,
        NamespaceTooLarge = 0x31,
        UnsupportedExtension = 0x33,
        Redirect = 0x34,
        ConflictingFilters = 0x35,
        InvalidFilter = 0x36,
    }
}

wire_codes! {
    PublishDoneCode: draft23_publish_done_to_wire, draft23_publish_done_from_wire {
        InternalError = 0x0,
        Unauthorized = 0x1,
        TrackEnded | SubscriptionEnded = 0x2,
        GoingAway = 0x4,
        TooFarBehind = 0x5,
        Expired = 0x6,
        ExpiredAuthToken = 0x7,
        UpdateFailed = 0x8,
        ExcessiveLoad = 0x9,
        MalformedTrack = 0x12,
    }
}

wire_codes! {
    DataStreamResetCode: draft23_stream_reset_to_wire, draft23_stream_reset_from_wire {
        InternalError | UnknownObjectStatus = 0x0,
        Cancelled = 0x1,
        DeliveryTimeout = 0x2,
        SessionClosed = 0x3,
        GoingAway = 0x4,
        TooFarBehind = 0x5,
        ExpiredAuthToken = 0x7,
        ExcessiveLoad = 0x9,
        MalformedTrack = 0x12,
    }
}

pub(crate) fn request_error_code_to_wire(revision: Revision, code: RequestErrorCode) -> u64 {
    match revision {
        Revision::Draft18 => draft18_request_error_to_wire(code),
        Revision::Draft23 => draft23_request_error_to_wire(code),
    }
}

pub(crate) fn request_error_code_from_wire(revision: Revision, value: u64) -> RequestErrorCode {
    match revision {
        Revision::Draft18 => draft18_request_error_from_wire(value),
        Revision::Draft23 => draft23_request_error_from_wire(value),
    }
}

pub(crate) fn publish_done_code_to_wire(revision: Revision, code: PublishDoneCode) -> u64 {
    match revision {
        Revision::Draft18 => draft18_publish_done_to_wire(code),
        Revision::Draft23 => draft23_publish_done_to_wire(code),
    }
}

pub(crate) fn publish_done_code_from_wire(revision: Revision, value: u64) -> PublishDoneCode {
    match revision {
        Revision::Draft18 => draft18_publish_done_from_wire(value),
        Revision::Draft23 => draft23_publish_done_from_wire(value),
    }
}

pub(crate) fn stream_reset_code_to_wire(revision: Revision, code: DataStreamResetCode) -> u64 {
    match revision {
        Revision::Draft18 => draft18_stream_reset_to_wire(code),
        Revision::Draft23 => draft23_stream_reset_to_wire(code),
    }
}

pub(crate) fn stream_reset_code_from_wire(revision: Revision, value: u64) -> DataStreamResetCode {
    match revision {
        Revision::Draft18 => draft18_stream_reset_from_wire(value),
        Revision::Draft23 => draft23_stream_reset_from_wire(value),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Revision, publish_done_code_from_wire, publish_done_code_to_wire,
        request_error_code_from_wire, request_error_code_to_wire, stream_reset_code_from_wire,
        stream_reset_code_to_wire,
    };
    use crate::modules::moqt::control_plane::error_codes::{
        DataStreamResetCode, PublishDoneCode, RequestErrorCode,
    };

    #[test]
    fn a_value_reads_as_the_code_it_is_sent_for() {
        // Act / Assert
        assert_eq!(
            request_error_code_from_wire(
                Revision::Draft18,
                request_error_code_to_wire(Revision::Draft18, RequestErrorCode::Redirect)
            ),
            RequestErrorCode::Redirect
        );
        assert_eq!(
            publish_done_code_from_wire(
                Revision::Draft18,
                publish_done_code_to_wire(Revision::Draft18, PublishDoneCode::UpdateFailed)
            ),
            PublishDoneCode::UpdateFailed
        );
        assert_eq!(
            stream_reset_code_from_wire(
                Revision::Draft18,
                stream_reset_code_to_wire(Revision::Draft18, DataStreamResetCode::MalformedTrack)
            ),
            DataStreamResetCode::MalformedTrack
        );
    }

    #[test]
    fn codes_without_a_draft18_value_fold_into_ones_that_have_one() {
        // Act
        let sent = [
            RequestErrorCode::NamespacePrefixUnknown,
            RequestErrorCode::NoObjects,
            RequestErrorCode::UnknownStatusInRange,
        ]
        .map(|code| request_error_code_to_wire(Revision::Draft18, code));

        // Assert
        assert_eq!(sent, [0x10, 0x11, 0x0]);
        assert_eq!(
            sent.map(|value| request_error_code_from_wire(Revision::Draft18, value)),
            [
                RequestErrorCode::TrackDoesNotExist,
                RequestErrorCode::InvalidRange,
                RequestErrorCode::InternalError,
            ]
        );
    }

    #[test]
    fn unknown_values_read_as_internal_error() {
        // Act / Assert
        assert_eq!(
            request_error_code_from_wire(Revision::Draft18, 0x7),
            RequestErrorCode::InternalError
        );
        assert_eq!(
            publish_done_code_from_wire(Revision::Draft18, 0x7),
            PublishDoneCode::InternalError
        );
    }
}
