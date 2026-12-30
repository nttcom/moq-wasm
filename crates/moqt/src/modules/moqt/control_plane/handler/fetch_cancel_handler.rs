use std::sync::Arc;

use crate::modules::moqt::domains::{
    connection::LogicalRequestId, session_context::SessionContext,
};

#[derive(Clone, Debug)]
pub struct FetchCancelHandler {
    pub(crate) session_context: Arc<SessionContext>,
    pub(crate) request_id: LogicalRequestId,
}

impl FetchCancelHandler {
    pub(crate) fn for_request(
        session_context: Arc<SessionContext>,
        request_id: LogicalRequestId,
    ) -> Self {
        Self {
            session_context,
            request_id,
        }
    }

    pub fn request_id(&self) -> u64 {
        self.request_id.get()
    }
}
