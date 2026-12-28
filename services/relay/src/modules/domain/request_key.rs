use crate::modules::domain::session_id::SessionId;

/// A request on a publisher's session: a subscription the relay made at the
/// publisher, or a request (PUBLISH, PUBLISH_NAMESPACE) it accepted from it.
/// A Request ID means something only within its session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct UpstreamRequestKey {
    pub(crate) session_id: SessionId,
    pub(crate) request_id: u64,
}

impl UpstreamRequestKey {
    pub(crate) const fn new(session_id: SessionId, request_id: u64) -> Self {
        Self {
            session_id,
            request_id,
        }
    }
}

/// A request on a subscriber's session: one the subscriber made, or one the
/// relay sent to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct DownstreamRequestKey {
    pub(crate) session_id: SessionId,
    pub(crate) request_id: u64,
}

impl DownstreamRequestKey {
    pub(crate) const fn new(session_id: SessionId, request_id: u64) -> Self {
        Self {
            session_id,
            request_id,
        }
    }
}
