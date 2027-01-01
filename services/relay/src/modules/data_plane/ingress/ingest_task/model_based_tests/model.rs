use serde::Deserialize;

/// The model's `UNKNOWN`: the Stream Count 2^62-1.
pub(super) const UNKNOWN: i64 = 3;
/// The model's `count` before PUBLISH_DONE.
pub(super) const UNSENT: i64 = -1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Entry {
    Original,
    Replacement,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Phase {
    Starting,
    Reading,
    Failed,
    StartupEnd,
    ReadEnd,
    Timeout,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Cleanup {
    Waiting,
    Queued,
    Direct,
    Handled,
    Discarded,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub(super) struct State {
    pub(super) entry: Entry,
    pub(super) phase: Phase,
    pub(super) cleanup: Cleanup,
    pub(super) count: i64,
    pub(super) observed: bool,
    pub(super) eof: bool,
    pub(super) accepted: u64,
    pub(super) joined: u64,
}

impl State {
    /// Not a model variable: `read_track` waits at `DrainStep::FinishRead`.
    pub(super) fn finishing(&self) -> bool {
        self.phase == Phase::Reading && self.complete()
    }

    fn complete(&self) -> bool {
        self.joined == self.accepted
            && (self.eof || (self.observed && self.accepted as i64 >= self.count))
    }
}
