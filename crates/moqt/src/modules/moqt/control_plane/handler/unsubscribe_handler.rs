use std::sync::Arc;

use crate::modules::moqt::domains::{
    connection::{LogicalRequestId, RequestRef, WireRequestId},
    session_context::SessionContext,
};

#[derive(Debug, Clone)]
pub struct UnsubscribeHandler {
    pub(crate) session_context: Arc<SessionContext>,
    request: RequestRef,
    pub(crate) connection_generation: u64,
}

impl UnsubscribeHandler {
    pub(crate) fn new(session_context: Arc<SessionContext>, request: RequestRef) -> Self {
        Self {
            connection_generation: session_context.connection().generation,
            session_context,
            request,
        }
    }

    pub(crate) fn with_request_id(self, request_id: LogicalRequestId) -> Self {
        Self {
            request: RequestRef::Logical(request_id),
            ..self
        }
    }

    pub fn subscribe_id(&self) -> u64 {
        self.request.logical_without_router().get()
    }

    pub(crate) fn request(&self) -> RequestRef {
        self.request
    }

    pub(crate) fn wire_request_id(&self) -> Option<WireRequestId> {
        self.request.wire()
    }
}
