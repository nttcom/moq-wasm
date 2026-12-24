use std::collections::{BTreeMap, BTreeSet};

use quint_replay::{Value, action, boolean, map, nondet, set, tag, var};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Idle,
    Joining,
    Member,
    RollingBack,
    Reverting,
    Leaving,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Side {
    pub(super) members: BTreeSet<String>,
    pub(super) route: bool,
    pub(super) phase: BTreeMap<String, Phase>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cleanup {
    None,
    Prefix,
    Namespace,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct State {
    pub(super) publishers: Side,
    pub(super) subscribers: Side,
    pub(super) cleanup: BTreeMap<String, Cleanup>,
    pub(super) cleanup_reconciles_namespace: BTreeSet<String>,
    pub(super) cleanup_reconciles_prefix: BTreeSet<String>,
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

    pub(super) fn client(&self) -> String {
        string(self.pick("c"))
    }

    pub(super) fn registered(&self) -> bool {
        boolean(self.pick("registered"))
    }

    pub(super) fn picked(&self) -> String {
        ["c", "registered"]
            .iter()
            .filter_map(|name| nondet(&self.picks, name).map(|value| format!(" {name}={value}")))
            .collect()
    }
}

impl State {
    fn new(model: &Value) -> Self {
        Self {
            publishers: Side::new(&model["pub"]),
            subscribers: Side::new(&model["sub"]),
            cleanup: map(&model["cleanup"])
                .map(|(client, cleanup)| {
                    let cleanup = match tag(cleanup) {
                        "CNone" => Cleanup::None,
                        "CPrefix" => Cleanup::Prefix,
                        "CNamespace" => Cleanup::Namespace,
                        other => panic!("unknown Cleanup {other}"),
                    };
                    (string(client), cleanup)
                })
                .collect(),
            cleanup_reconciles_namespace: strings(&model["cleanupReconcilesNamespace"]),
            cleanup_reconciles_prefix: strings(&model["cleanupReconcilesPrefix"]),
        }
    }
}

impl Side {
    fn new(side: &Value) -> Self {
        Self {
            members: strings(&side["members"]),
            route: boolean(&side["route"]),
            phase: map(&side["phase"])
                .map(|(client, phase)| (string(client), self::phase(phase)))
                .collect(),
        }
    }
}

fn phase(phase: &Value) -> Phase {
    match tag(phase) {
        "Idle" => Phase::Idle,
        "Joining" => Phase::Joining,
        "Member" => Phase::Member,
        "RollingBack" => Phase::RollingBack,
        "Reverting" => Phase::Reverting,
        "Leaving" => Phase::Leaving,
        other => panic!("unknown Phase {other}"),
    }
}

fn strings(value: &Value) -> BTreeSet<String> {
    set(value).iter().map(string).collect()
}

fn string(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}
