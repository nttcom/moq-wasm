use broadcast::AnnounceError;
use moqt::{
    RequestErrorCode, RequestFailure,
    client::PublishTrackError,
    wire::{RequestKind, request_error_code_to_wire},
};
use wasm_bindgen::JsValue;

use crate::anyhow_error;

/// draft-14 defines no code for DUPLICATE_SUBSCRIPTION, so `RequestError.errorCode` takes
/// draft-18's (§10.6) on every draft.
const DUPLICATE_SUBSCRIPTION: u64 = 0x19;

/// The `code` of the `Error` a refused request rejects with.
fn request_error_code(code: RequestErrorCode, kind: RequestKind) -> u64 {
    match code {
        RequestErrorCode::DuplicateSubscription => DUPLICATE_SUBSCRIPTION,
        code => request_error_code_to_wire(code, kind),
    }
}

/// The refused PUBLISH or PUBLISH_NAMESPACE behind a publishing error.
fn refused_publish(error: &anyhow::Error) -> Option<(RequestKind, &RequestFailure)> {
    if let Some(PublishTrackError::Request { failure, .. }) = error.downcast_ref() {
        return Some((RequestKind::Publish, failure));
    }
    match error.downcast_ref() {
        Some(AnnounceError::Request { failure, .. }) => {
            Some((RequestKind::PublishNamespace, failure))
        }
        _ => None,
    }
}

/// `anyhow_error`, with the `code` of a refused PUBLISH or PUBLISH_NAMESPACE.
pub(crate) fn publishing_error(error: anyhow::Error) -> JsValue {
    match refused_publish(&error) {
        Some((kind, failure)) => refused_error(kind, failure),
        None => anyhow_error(error),
    }
}

/// The `Error` a refused request rejects with.
pub(crate) fn refused_error(kind: RequestKind, failure: &RequestFailure) -> JsValue {
    let js_error = js_sys::Error::new(&failure.reason());
    let _ = js_sys::Reflect::set(
        &js_error,
        &JsValue::from_str("code"),
        &JsValue::from(request_error_code(failure.code(), kind)),
    );
    js_error.into()
}

#[cfg(test)]
mod tests {
    use moqt::{TrackName, TrackNamespace};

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

    #[test]
    fn a_refused_publish_or_namespace_is_found_in_the_publishing_error() {
        // Arrange
        let publish = anyhow::Error::from(PublishTrackError::Request {
            namespace: TrackNamespace::from_fields(["room"]),
            track: TrackName::from("video"),
            failure: RequestFailure::Timeout,
        });
        let namespace = anyhow::Error::from(AnnounceError::Request {
            namespace: "room".to_string(),
            failure: RequestFailure::Timeout,
        });

        // Act / Assert
        assert!(matches!(
            refused_publish(&publish),
            Some((RequestKind::Publish, RequestFailure::Timeout))
        ));
        assert!(matches!(
            refused_publish(&namespace),
            Some((RequestKind::PublishNamespace, RequestFailure::Timeout))
        ));
        assert!(refused_publish(&anyhow::anyhow!("closed")).is_none());
    }
}
