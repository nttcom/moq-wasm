use std::collections::HashMap;

use moqt::fetch::FetchParams;
use tracing::Span;

use crate::modules::{
    directory::InMemoryLocalPubSubDirectory, domain::session_id::SessionId,
    session::handler::fetch::FetchHandler,
};

/// A FETCH waiting for its joined SUBSCRIBE, with the span of its event.
pub(super) struct HeldJoiningFetch {
    pub(super) handler: Box<dyn FetchHandler>,
    pub(super) span: Span,
}

/// One session's Joining FETCHes of its SUBSCRIBEs held for a publisher,
/// by the joined SUBSCRIBE's Request ID. draft-18 §10.12.2: a Joining Fetch
/// of a Pending subscription waits until the subscription is established or
/// the request ends. Only the session's worker adds and removes holds, so
/// whether a SUBSCRIBE is held cannot change between the check and the
/// buffering.
#[derive(Default)]
pub(super) struct HeldJoiningFetches {
    by_subscribe: HashMap<u64, Vec<HeldJoiningFetch>>,
}

impl HeldJoiningFetches {
    /// Holds `fetch` when it joins a SUBSCRIBE of the session held for a
    /// publisher; otherwise hands it back to be handled now.
    pub(super) fn hold_if_joining_held(
        &mut self,
        session_id: SessionId,
        table: &InMemoryLocalPubSubDirectory,
        fetch: HeldJoiningFetch,
    ) -> Option<HeldJoiningFetch> {
        let joined = match fetch.handler.fetch_params() {
            FetchParams::RelativeJoining {
                joining_request_id, ..
            }
            | FetchParams::AbsoluteJoining {
                joining_request_id, ..
            } => joining_request_id,
            FetchParams::Standalone { .. } => return Some(fetch),
        };
        if !table.is_rendezvous_held(session_id, joined) {
            return Some(fetch);
        }
        tracing::debug!(
            session_id,
            request_id = fetch.handler.request_id(),
            "holding Joining FETCH until its SUBSCRIBE is answered"
        );
        self.by_subscribe.entry(joined).or_default().push(fetch);
        None
    }

    /// The FETCHes joining `subscribe_request_id`, in arrival order, to be
    /// handled now that its hold ended.
    pub(super) fn release(&mut self, subscribe_request_id: u64) -> Vec<HeldJoiningFetch> {
        self.by_subscribe
            .remove(&subscribe_request_id)
            .unwrap_or_default()
    }
}
