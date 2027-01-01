use moqt::{
    RequestErrorCode,
    wire::{RequestKind, request_error_code_to_wire},
};

/// draft-14 defines no code for DUPLICATE_SUBSCRIPTION, so `RequestError.errorCode` takes
/// draft-18's (§10.6) on every draft.
const DUPLICATE_SUBSCRIPTION: u64 = 0x19;

/// The `code` of the `Error` a refused request rejects with.
pub(crate) fn request_error_code(code: RequestErrorCode, kind: RequestKind) -> u64 {
    match code {
        RequestErrorCode::DuplicateSubscription => DUPLICATE_SUBSCRIPTION,
        code => request_error_code_to_wire(code, kind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duplicate_subscription_has_draft_18s_code() {
        // Act / Assert
        assert_eq!(
            request_error_code(
                RequestErrorCode::DuplicateSubscription,
                RequestKind::Subscribe
            ),
            0x19
        );
        assert_eq!(
            request_error_code(RequestErrorCode::TrackDoesNotExist, RequestKind::Subscribe),
            0x4
        );
    }
}
