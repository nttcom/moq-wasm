use crate::modules::moqt::names::TrackNamespace;
use crate::{
    RequestFailure,
    modules::moqt::{
        control_plane::enums::ResponseMessage,
        domains::{
            connection::WireRequestId, elapsed_ms, session_context::PublishedNamespaceRecord,
        },
        version::PendingResponse,
    },
};

#[must_use = "dropping this abandons the PUBLISH_NAMESPACE; a late PUBLISH_NAMESPACE_OK is then withdrawn with PUBLISH_NAMESPACE_DONE"]
pub struct PendingPublishNamespace {
    pub(crate) request_id: WireRequestId,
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
        let request_id = self.request_id;
        let track_namespace = self.track_namespace;
        let sent_at = self.pending.sent_at();
        match self.pending.response().await?.accept() {
            ResponseMessage::PublishNamespaceOk => {
                tracing::info!(
                    request_id = request_id.get(),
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
                    error_reason = %rejection.reason,
                    duration_ms = elapsed_ms(sent_at),
                    "PUBLISH_NAMESPACE_ERROR received"
                );
                Err(rejection.into())
            }
            _ => Err(RequestFailure::mismatched_response()),
        }
    }
}

#[cfg(test)]
mod model_based_tests;
