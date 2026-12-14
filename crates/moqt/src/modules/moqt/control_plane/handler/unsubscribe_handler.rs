use std::sync::Arc;

use crate::modules::moqt::domains::session_context::SessionContext;

#[derive(Debug, Clone)]
pub struct UnsubscribeHandler {
    pub(crate) session_context: Arc<SessionContext>,
    request_id: u64,
    pub(crate) connection_generation: u64,
}

impl UnsubscribeHandler {
    pub(crate) fn new(session_context: Arc<SessionContext>, request_id: u64) -> Self {
        Self {
            connection_generation: session_context.connection().generation,
            session_context,
            request_id,
        }
    }

    pub(crate) fn with_request_id(self, request_id: u64) -> Self {
        Self { request_id, ..self }
    }

    pub fn subscribe_id(&self) -> u64 {
        self.request_id
    }
}
