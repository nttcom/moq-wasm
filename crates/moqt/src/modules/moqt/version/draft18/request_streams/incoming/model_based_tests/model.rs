//! The model's state `s`.

// The variants are the model's tags.
#![allow(clippy::enum_variant_names)]

use std::collections::BTreeSet;

use serde::Deserialize;

pub(super) const K_SUB: u64 = 0;
pub(super) const K_PUB: u64 = 1;
pub(super) const K_FETCH: u64 = 2;
pub(super) const K_PUB_NS: u64 = 3;
pub(super) const K_SUB_NS: u64 = 4;
pub(super) const K_SUB_TRACKS: u64 = 5;
pub(super) const K_TS: u64 = 6;

pub(super) const EXT_SAME: u64 = 50;
pub(super) const EXT_OPP: u64 = 51;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Phase {
    Accepting,
    WaitingForRole,
    Open,
    AnsweredReading,
    HalfClosed,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Role {
    RFree,
    RSameHeld(u64),
    ROppHeld(u64),
    ROppAwaiting(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Msg {
    MUpdate(u64),
    MGoAway(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Response {
    RNone,
    ROk,
    RError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum SendEnd {
    SNone,
    SFin,
    SReset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Violation {
    VNone,
    VProtocol,
    VInvalidId,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Model {
    pub(super) kind: u64,
    pub(super) phase: Phase,
    pub(super) request_id: i64,
    pub(super) peer_ids: BTreeSet<u64>,
    pub(super) accepted_ids: Vec<u64>,
    pub(super) role: Role,
    pub(super) holds_role: bool,
    pub(super) prefetched: Vec<Msg>,
    pub(super) reading: bool,
    pub(super) watching_stop: bool,
    pub(super) updates_received: usize,
    pub(super) entry_present: bool,
    pub(super) entry_accepted: bool,
    pub(super) response: Response,
    pub(super) sender_end: SendEnd,
    pub(super) app_event: bool,
    pub(super) duplicate_refused: bool,
    pub(super) refused_track: bool,
    pub(super) unsubscribe_events: usize,
    pub(super) publish_done_events: usize,
    pub(super) publish_done_deferred: bool,
    pub(super) namespace_done_events: usize,
    pub(super) unsubscribe_namespace_events: usize,
    pub(super) fetch_cancel_events: usize,
    pub(super) replaced_ids: BTreeSet<u64>,
    pub(super) session_closed: bool,
    pub(super) violation: Violation,
}

impl Model {
    /// Whether the stream task still runs.
    pub(super) fn task_runs(&self) -> bool {
        matches!(self.phase, Phase::Accepting | Phase::WaitingForRole)
            || self.reading
            || self.watching_stop
    }
}
