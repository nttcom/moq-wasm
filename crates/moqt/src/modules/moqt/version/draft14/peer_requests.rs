//! The requests of a draft-14 peer: the Request IDs it used, those it may use
//! (§9.5) and the requests it keeps open.

use std::collections::HashMap;

use crate::modules::moqt::{
    control_plane::{constants::TerminationErrorCode, error_codes::RequestKind},
    domains::connection::WireRequestId,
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

impl PeerRequest {
    fn kind(&self) -> RequestKind {
        match self {
            Self::Subscribe => RequestKind::Subscribe,
            Self::Publish => RequestKind::Publish,
            Self::Fetch => RequestKind::Fetch,
            Self::TrackStatus => RequestKind::TrackStatus,
            Self::PublishNamespace(_) => RequestKind::PublishNamespace,
            Self::SubscribeNamespace(_) => RequestKind::SubscribeNamespace,
        }
    }
}

pub(super) struct RequestIdViolation {
    pub(super) code: TerminationErrorCode,
    pub(super) reason: &'static str,
}

#[derive(Debug)]
pub(super) struct PeerRequests {
    /// The Request ID the peer's next request must have.
    pub(super) next: u64,
    /// The Maximum Request ID the peer may use. It never goes down.
    limit: u64,
    /// The most Request IDs offered past `next`.
    window: u64,
    /// The requests the peer may have open at once, `u64::MAX` for no bound.
    allowed: u64,
    open: HashMap<WireRequestId, PeerRequest>,
}

impl PeerRequests {
    /// `window` is also the Maximum Request ID the peer got in SETUP.
    pub(super) fn new(first_request_id: u64, window: u64, allowed: u64) -> Self {
        Self {
            next: first_request_id,
            limit: window,
            window,
            allowed,
            open: HashMap::new(),
        }
    }

    pub(super) fn limit(&self) -> u64 {
        self.limit
    }

    #[cfg(test)]
    pub(super) fn open(&self) -> &HashMap<WireRequestId, PeerRequest> {
        &self.open
    }

    /// `opens` is `None` for SUBSCRIBE_UPDATE, which opens no request.
    ///
    /// Returns the kind of a request to refuse: its Request ID is used, but
    /// it would open more requests than the peer may have. A peer with all of
    /// them open still has a Request ID, for SUBSCRIBE_UPDATE, and may spend
    /// it on a new request.
    pub(super) fn accept(
        &mut self,
        request_id: WireRequestId,
        opens: Option<PeerRequest>,
    ) -> Result<Option<RequestKind>, RequestIdViolation> {
        let id = request_id.get();
        let invalid = |reason| RequestIdViolation {
            code: TerminationErrorCode::InvalidRequestId,
            reason,
        };
        if id % 2 != self.next % 2 {
            return Err(invalid("Request ID has the parity of the other endpoint"));
        }
        if id >= self.limit {
            return Err(RequestIdViolation {
                code: TerminationErrorCode::TooManyRequests,
                reason: "Request ID reaches the Maximum Request ID",
            });
        }
        if id != self.next {
            return Err(invalid("Request ID is not the next expected one"));
        }
        self.next = id + 2;
        // The window sent in SETUP is not bounded by `allowed`.
        let bound = self.allowed.max(self.window / 2);
        let mut refused = None;
        if let Some(opens) = opens {
            if (self.open.len() as u64) < bound {
                self.open.insert(request_id, opens);
            } else {
                refused = Some(opens.kind());
            }
        }
        self.raise_limit();
        Ok(refused)
    }

    /// Ends the request `request_id` if it is open and of a kind the message
    /// can end.
    pub(super) fn end(&mut self, request_id: WireRequestId, is: impl FnOnce(&PeerRequest) -> bool) {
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
    /// window of them but at least one (SUBSCRIBE_UPDATE takes one and opens
    /// nothing), once that raises the limit by half a window or the peer has
    /// none left.
    fn raise_limit(&mut self) {
        let window = self.window.min(self.allowed.saturating_mul(2));
        let free = self.allowed.saturating_sub(self.open.len() as u64);
        let offered = self.next + free.saturating_mul(2).min(window).max(2);
        if offered > self.limit && (offered - self.limit >= window / 2 || self.next >= self.limit) {
            self.limit = offered;
        }
    }
}
