use crate::modules::moqt::names::TrackNamespace;
use crate::{
    RequestFailure,
    modules::moqt::{
        control_plane::enums::{RequestId, ResponseMessage},
        domains::{elapsed_ms, session_context::PublishedNamespaceRecord},
        version::PendingResponse,
    },
};

#[must_use = "dropping this abandons the PUBLISH_NAMESPACE; a late PUBLISH_NAMESPACE_OK is then withdrawn with PUBLISH_NAMESPACE_DONE"]
pub struct PendingPublishNamespace {
    pub(crate) request_id: RequestId,
    pub(super) track_namespace: TrackNamespace,
    pub(super) pending: PendingResponse,
    pub(super) record: NamespaceRecord,
}

pub(super) enum NamespaceRecord {
    Unrecorded,
    Recorded(PublishedNamespaceRecord),
    Answered,
}

impl PendingPublishNamespace {
    pub(crate) fn recorded(&mut self, record: PublishedNamespaceRecord) {
        self.record = NamespaceRecord::Recorded(record);
    }

    pub async fn accepted(mut self) -> Result<(), RequestFailure> {
        let record = std::mem::replace(&mut self.record, NamespaceRecord::Answered);
        let result = self.answer().await;
        if let NamespaceRecord::Recorded(record) = record {
            match &result {
                Err(
                    RequestFailure::Rejected { .. }
                    | RequestFailure::Redirected { .. }
                    | RequestFailure::Timeout
                    | RequestFailure::ProtocolViolation(_),
                ) => record.forget().await,
                _ => record.keep(),
            }
        }
        result
    }

    async fn answer(self) -> Result<(), RequestFailure> {
        let track_namespace = self.track_namespace;
        let sent_at = self.pending.sent_at();
        match self.pending.response().await?.accept() {
            ResponseMessage::PublishNamespaceOk(request_id) if request_id == self.request_id => {
                tracing::info!(
                    request_id,
                    %track_namespace,
                    duration_ms = elapsed_ms(sent_at),
                    "PUBLISH_NAMESPACE_OK received"
                );
                Ok(())
            }
            ResponseMessage::PublishNamespaceError(rejection) => {
                tracing::info!(
                    request_id = rejection.request_id,
                    %track_namespace,
                    error_code = ?rejection.code,
                    reason_phrase = %rejection.reason,
                    duration_ms = elapsed_ms(sent_at),
                    "PUBLISH_NAMESPACE_ERROR received"
                );
                Err(rejection.into())
            }
            _ => Err(RequestFailure::ProtocolViolation(
                "response type does not match the request",
            )),
        }
    }
}

#[cfg(test)]
mod model_based_tests;
