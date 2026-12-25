use std::collections::{BTreeMap, BTreeSet};

use quint_replay::{Value, action, boolean, int, map, nondet, set, tag, var};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MoqtState {
    None,
    Held,
    Active,
}

/// moqt's view of a subscriber's SUBSCRIBE_NAMESPACE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MoqtSub {
    pub(super) state: MoqtState,
    pub(super) prefix: String,
    pub(super) held: BTreeSet<String>,
    pub(super) told: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PubPhase {
    Idle,
    Routing,
    Unregistered,
    Leaving,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PubTask {
    pub(super) phase: PubPhase,
    pub(super) ns: String,
    pub(super) slot: i64,
    pub(super) leaving: BTreeSet<String>,
    pub(super) reconciles: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Check {
    Published,
    Withdrawn,
    StillBy,
}

/// An announcement or withdrawal waiting for its subscriber.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) ns: String,
    pub(super) check: Check,
    /// Empty once the publisher's session ended.
    pub(super) publisher: String,
    pub(super) follow_up: bool,
    pub(super) offered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SubPhase {
    Idle,
    Routing,
    Failing,
    Offering,
    UnReleasing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SubTask {
    pub(super) phase: SubPhase,
    pub(super) prefix: String,
    pub(super) target: String,
    pub(super) todo: BTreeSet<String>,
}

/// The model's state less its ghost flags (`duplicate`, `untoldDone`,
/// `strayAnnounced`), which `quint run --invariant safety` keeps false in
/// every trace.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct State {
    /// (publisher, namespace, slot).
    pub(super) pubs: BTreeSet<(String, String, i64)>,
    /// (subscriber, prefix).
    pub(super) subs: BTreeSet<(String, String)>,
    pub(super) rec: BTreeMap<String, BTreeSet<String>>,
    pub(super) pub_routes: BTreeSet<String>,
    pub(super) sub_routes: BTreeSet<String>,
    pub(super) moqt: BTreeMap<String, MoqtSub>,
    pub(super) stray: BTreeMap<String, BTreeSet<String>>,
    pub(super) queue: BTreeMap<String, Vec<Entry>>,
    pub(super) pub_tasks: BTreeMap<String, PubTask>,
    pub(super) sub_tasks: BTreeMap<String, SubTask>,
}

pub(super) struct Step {
    pub(super) action: String,
    picks: Value,
    pub(super) state: State,
}

impl Step {
    pub(super) fn new(state: &Value) -> Self {
        Self {
            action: action(state).to_owned(),
            picks: state.clone(),
            state: State::new(var(state, "s")),
        }
    }

    fn pick(&self, name: &str) -> &Value {
        nondet(&self.picks, name)
            .unwrap_or_else(|| panic!("{} without a pick of {name}", self.action))
    }

    pub(super) fn publisher(&self) -> String {
        string(self.pick("p"))
    }

    pub(super) fn subscriber(&self) -> String {
        string(self.pick("x"))
    }

    pub(super) fn namespace(&self) -> String {
        string(self.pick("n"))
    }

    pub(super) fn slot(&self) -> i64 {
        int(self.pick("k"))
    }

    pub(super) fn prefix(&self) -> String {
        string(self.pick("f"))
    }

    pub(super) fn picked(&self) -> String {
        ["p", "x", "n", "k", "f"]
            .iter()
            .filter_map(|name| nondet(&self.picks, name).map(|value| format!(" {name}={value}")))
            .collect()
    }
}

impl State {
    fn new(model: &Value) -> Self {
        Self {
            pubs: set(&model["pubs"])
                .iter()
                .map(|q| (string(&q["pub"]), string(&q["ns"]), int(&q["slot"])))
                .collect(),
            subs: set(&model["subs"])
                .iter()
                .map(|sb| (string(&sb["sub"]), string(&sb["prefix"])))
                .collect(),
            rec: string_sets(&model["rec"]),
            pub_routes: strings(&model["pubRoutes"]),
            sub_routes: strings(&model["subRoutes"]),
            moqt: map(&model["moqt"])
                .map(|(x, m)| (string(x), MoqtSub::new(m)))
                .collect(),
            stray: string_sets(&model["stray"]),
            queue: map(&model["queue"])
                .map(|(x, q)| {
                    (
                        string(x),
                        q.as_array().unwrap().iter().map(Entry::new).collect(),
                    )
                })
                .collect(),
            pub_tasks: map(&model["pubTasks"])
                .map(|(p, t)| (string(p), PubTask::new(t)))
                .collect(),
            sub_tasks: map(&model["subTasks"])
                .map(|(x, t)| (string(x), SubTask::new(t)))
                .collect(),
        }
    }
}

impl MoqtSub {
    fn new(m: &Value) -> Self {
        Self {
            state: match tag(&m["state"]) {
                "MNone" => MoqtState::None,
                "MHeld" => MoqtState::Held,
                "MActive" => MoqtState::Active,
                other => panic!("unknown MoqtState {other}"),
            },
            prefix: string(&m["prefix"]),
            held: strings(&m["held"]),
            told: strings(&m["told"]),
        }
    }
}

impl PubTask {
    fn new(t: &Value) -> Self {
        Self {
            phase: match tag(&t["phase"]) {
                "PIdle" => PubPhase::Idle,
                "PRouting" => PubPhase::Routing,
                "PUnregistered" => PubPhase::Unregistered,
                "PLeaving" => PubPhase::Leaving,
                other => panic!("unknown PubPhase {other}"),
            },
            ns: string(&t["ns"]),
            slot: int(&t["slot"]),
            leaving: strings(&t["leaving"]),
            reconciles: boolean(&t["reconciles"]),
        }
    }
}

impl Entry {
    fn new(e: &Value) -> Self {
        Self {
            ns: string(&e["ns"]),
            check: match tag(&e["check"]) {
                "CPublished" => Check::Published,
                "CWithdrawn" => Check::Withdrawn,
                "CStillBy" => Check::StillBy,
                other => panic!("unknown Check {other}"),
            },
            publisher: string(&e["pub"]),
            follow_up: boolean(&e["followUp"]),
            offered: boolean(&e["offered"]),
        }
    }
}

impl SubTask {
    fn new(t: &Value) -> Self {
        Self {
            phase: match tag(&t["phase"]) {
                "SIdle" => SubPhase::Idle,
                "SRouting" => SubPhase::Routing,
                "SFailing" => SubPhase::Failing,
                "SOffering" => SubPhase::Offering,
                "UnReleasing" => SubPhase::UnReleasing,
                other => panic!("the test leaves out {other}"),
            },
            prefix: string(&t["prefix"]),
            target: string(&t["target"]),
            todo: strings(&t["todo"]),
        }
    }
}

fn string_sets(value: &Value) -> BTreeMap<String, BTreeSet<String>> {
    map(value)
        .map(|(name, names)| (string(name), strings(names)))
        .collect()
}

fn strings(value: &Value) -> BTreeSet<String> {
    set(value).iter().map(string).collect()
}

fn string(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}
