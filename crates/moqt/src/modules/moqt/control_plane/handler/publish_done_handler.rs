use crate::modules::moqt::{
    control_plane::error_codes::PublishDoneCode,
    domains::connection::{LogicalRequestId, RequestRef, WireRequestId},
};

#[derive(Clone, Debug)]
pub struct PublishDoneHandler {
    request: RequestRef,
    status_code: PublishDoneCode,
    stream_count: u64,
    error_reason: String,
}

impl PublishDoneHandler {
    pub(crate) fn new(
        request: RequestRef,
        status_code: PublishDoneCode,
        stream_count: u64,
        error_reason: String,
    ) -> Self {
        Self {
            request,
            status_code,
            stream_count,
            error_reason,
        }
    }

    pub fn request_id(&self) -> u64 {
        self.request.logical_without_router().get()
    }

    pub(crate) fn request(&self) -> RequestRef {
        self.request
    }

    pub(crate) fn wire_request_id(&self) -> Option<WireRequestId> {
        self.request.wire()
    }

    pub(crate) fn with_request_id(self, request_id: LogicalRequestId) -> Self {
        Self {
            request: RequestRef::Logical(request_id),
            ..self
        }
    }

    pub fn status_code(&self) -> PublishDoneCode {
        self.status_code
    }

    pub fn stream_count(&self) -> u64 {
        self.stream_count
    }

    pub fn error_reason(&self) -> &str {
        &self.error_reason
    }
}
