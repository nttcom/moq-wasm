//! The requests of a draft-14 peer: the Request IDs it used, those it may use
//! (§9.5) and the requests it keeps open.

use std::collections::HashMap;

use crate::modules::moqt::{
    control_plane::{constants::TerminationErrorCode, enums::RequestId},
    names::TrackNamespace,
};

/// A request of the peer's that is open: it holds one of the Request IDs the
/// peer may have open at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::modules::moqt::version) enum PeerRequest {
    Subscribe,
    Publish,
    Fetch,
    TrackStatus,
    PublishNamespace(TrackNamespace),
    SubscribeNamespace(TrackNamespace),
}

pub(super) struct RequestIdViolation {
    pub(super) code: TerminationErrorCode,
    pub(super) reason: &'static str,
}

#[derive(Debug)]
pub(super) struct PeerRequests {
    /// The Request ID the peer's next request must have.
    pub(super) next: RequestId,
    /// The Maximum Request ID the peer may use. It never goes down.
    limit: RequestId,
    /// The most Request IDs offered past `next`.
    window: RequestId,
    /// The requests the peer may have open at once.
    allowed: u64,
    open: HashMap<RequestId, PeerRequest>,
}

impl PeerRequests {
    /// `window` is also the Maximum Request ID the peer got in SETUP.
    pub(super) fn new(first_request_id: RequestId, window: RequestId, allowed: u64) -> Self {
        Self {
            next: first_request_id,
            limit: window,
            window,
            allowed,
            open: HashMap::new(),
        }
    }

    pub(super) fn limit(&self) -> RequestId {
        self.limit
    }

    #[cfg(test)]
    pub(super) fn open(&self) -> &HashMap<RequestId, PeerRequest> {
        &self.open
    }

    /// `opens` is `None` for SUBSCRIBE_UPDATE, which opens no request.
    pub(super) fn accept(
        &mut self,
        request_id: RequestId,
        opens: Option<PeerRequest>,
    ) -> Result<(), RequestIdViolation> {
        let invalid = |reason| RequestIdViolation {
            code: TerminationErrorCode::InvalidRequestId,
            reason,
        };
        if request_id % 2 != self.next % 2 {
            return Err(invalid("Request ID has the parity of the other endpoint"));
        }
        if request_id >= self.limit {
            return Err(RequestIdViolation {
                code: TerminationErrorCode::TooManyRequests,
                reason: "Request ID reaches the Maximum Request ID",
            });
        }
        if request_id != self.next {
            return Err(invalid("Request ID is not the next expected one"));
        }
        self.next = request_id + 2;
        if let Some(opens) = opens {
            self.open.insert(request_id, opens);
        }
        self.raise_limit();
        Ok(())
    }

    /// Ends the request `request_id` if it is open and of a kind the message
    /// can end.
    pub(super) fn end(&mut self, request_id: RequestId, is: impl FnOnce(&PeerRequest) -> bool) {
        if self.open.get(&request_id).is_some_and(is) {
            self.open.remove(&request_id);
            self.raise_limit();
        }
    }

    /// Ends every request equal to `ended`, for the messages that name a
    /// namespace instead of a Request ID.
    pub(super) fn end_matching(&mut self, ended: &PeerRequest) {
        self.open.retain(|_, request| request != ended);
        self.raise_limit();
    }

    /// Offers the peer as many Request IDs as it may still open, at most a
    /// window of them, once that raises the limit by half a window or the
    /// peer has none left.
    fn raise_limit(&mut self) {
        let window = self.window.min(self.allowed.saturating_mul(2));
        let free = self.allowed.saturating_sub(self.open.len() as u64);
        let offered = self.next + free.saturating_mul(2).min(window);
        if offered > self.limit && (offered - self.limit >= window / 2 || self.next >= self.limit) {
            self.limit = offered;
        }
    }
}
