use quint_replay::{Value, action, boolean, int, nondet, tag, uint, var};

/// The model's `UNKNOWN`: the Stream Count 2^62-1.
pub(super) const UNKNOWN: i64 = 3;
/// The model's `count` before PUBLISH_DONE.
pub(super) const UNSENT: i64 = -1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Entry {
    Original,
    Replacement,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Starting,
    Reading,
    Failed,
    StartupEnd,
    ReadEnd,
    Timeout,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cleanup {
    Waiting,
    Queued,
    Direct,
    Handled,
    Discarded,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct State {
    pub(super) entry: Entry,
    pub(super) phase: Phase,
    pub(super) cleanup: Cleanup,
    pub(super) count: i64,
    pub(super) observed: bool,
    pub(super) eof: bool,
    pub(super) accepted: u64,
    pub(super) joined: u64,
    /// Not a model variable: `read_track` waits at `DrainStep::FinishRead`.
    pub(super) finishing: bool,
}

pub(super) struct Step {
    pub(super) action: String,
    picks: Value,
    pub(super) state: State,
}

impl Step {
    pub(super) fn new(state: &Value) -> Self {
        let s = var(state, "s");
        let mut model = State {
            entry: match tag(&s["entry"]) {
                "Original" => Entry::Original,
                "Replacement" => Entry::Replacement,
                "Absent" => Entry::Absent,
                other => panic!("no entry {other}"),
            },
            phase: match tag(&s["phase"]) {
                "Starting" => Phase::Starting,
                "Reading" => Phase::Reading,
                "Failed" => Phase::Failed,
                "StartupEnd" => Phase::StartupEnd,
                "ReadEnd" => Phase::ReadEnd,
                "Timeout" => Phase::Timeout,
                "Stopped" => Phase::Stopped,
                other => panic!("no phase {other}"),
            },
            cleanup: match tag(&s["cleanup"]) {
                "Waiting" => Cleanup::Waiting,
                "Queued" => Cleanup::Queued,
                "Direct" => Cleanup::Direct,
                "Handled" => Cleanup::Handled,
                "Discarded" => Cleanup::Discarded,
                other => panic!("no cleanup {other}"),
            },
            count: int(&s["count"]),
            observed: boolean(&s["observed"]),
            eof: boolean(&s["eof"]),
            accepted: uint(&s["accepted"]),
            joined: uint(&s["joined"]),
            finishing: false,
        };
        model.finishing = model.phase == Phase::Reading && model.complete();
        Self {
            action: action(state).to_owned(),
            picks: state.clone(),
            state: model,
        }
    }

    pub(super) fn stream_count(&self) -> i64 {
        int(nondet(&self.picks, "n").expect("publishDone picks n"))
    }
}

impl State {
    fn complete(&self) -> bool {
        self.joined == self.accepted
            && (self.eof || (self.observed && self.accepted as i64 >= self.count))
    }
}
