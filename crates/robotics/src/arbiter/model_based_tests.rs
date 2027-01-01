use std::collections::BTreeMap;

use quint_replay::{Step, replay_all};
use serde::{Deserialize, Deserializer};

use super::*;

const UNIT_MS: u64 = 100;
const CONFIG: ArbiterConfig = ArbiterConfig {
    max_action_age_ms: 3 * UNIT_MS,
    hold_timeout_ms: 5 * UNIT_MS,
};
const ENTRIES: usize = 2;

/// `other` is not a candidate.
fn namespace(who: &str) -> String {
    match who {
        "policy" => POLICY.to_string(),
        "other" => "viewers/other".to_string(),
        operator => format!("{OPERATORS}{operator}"),
    }
}

fn sender(namespace: &str) -> String {
    if namespace == POLICY {
        return "policy".to_string();
    }
    namespace
        .strip_prefix(OPERATORS)
        .unwrap_or(namespace)
        .to_string()
}

fn units<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    u64::deserialize(deserializer).map(|value| value * UNIT_MS)
}

#[derive(Debug, Deserialize)]
struct Event {
    kind: String,
    who: String,
    num: u64,
    #[serde(rename = "basis", deserialize_with = "units")]
    basis_ms: u64,
    #[serde(rename = "dt", deserialize_with = "units")]
    dt_ms: u64,
    #[serde(rename = "now", deserialize_with = "units")]
    now_ms: u64,
}

impl Event {
    fn chunk(&self) -> Action {
        Action {
            seq: self.num,
            basis: self.basis_ms,
            dt_ms: self.dt_ms,
            actions: (0..ENTRIES).map(|entry| vec![entry as f64]).collect(),
        }
    }

    fn call(&self, arbiter: &mut Arbiter) -> Vec<Output> {
        let now_ms = self.now_ms;
        match self.kind.as_str() {
            "action" => arbiter.action(now_ms, &namespace(&self.who), &self.chunk()),
            "tick" => arbiter.tick(now_ms),
            "left" => arbiter.left(now_ms, &namespace(&self.who)),
            "start" => arbiter.start_episode(now_ms, self.who == "policy"),
            "end" => arbiter.end_episode(now_ms),
            "loss" => arbiter.session_lost(),
            other => panic!("unknown event {other}"),
        }
    }
}

fn seqs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, u64>, D::Error> {
    let seqs = BTreeMap::<String, i64>::deserialize(deserializer)?;
    Ok(seqs
        .into_iter()
        .filter_map(|(who, seq)| Some((who, u64::try_from(seq).ok()?)))
        .collect())
}

/// `seq` leaves out the model's -1, which means no seq.
#[derive(Debug, PartialEq, Deserialize)]
struct State {
    op: String,
    enabled: bool,
    #[serde(deserialize_with = "seqs")]
    seq: BTreeMap<String, u64>,
    #[serde(rename = "armed", deserialize_with = "units")]
    armed_ms: u64,
    stale: bool,
    held: String,
}

impl State {
    fn of(arbiter: &Arbiter) -> Self {
        Self {
            op: arbiter.operator.as_deref().map(sender).unwrap_or_default(),
            enabled: arbiter.policy_may_drive,
            seq: arbiter
                .last_seqs
                .iter()
                .map(|(namespace, &seq)| (sender(namespace), seq))
                .collect(),
            armed_ms: arbiter.armed_ms,
            stale: arbiter.stale,
            held: arbiter.hold.map_or("", HoldReason::name).to_string(),
        }
    }

    fn driver(&self) -> Option<String> {
        if !self.op.is_empty() {
            Some(namespace(&self.op))
        } else {
            self.enabled.then(|| POLICY.to_string())
        }
    }
}

/// A call's outputs grouped by kind, since the model abstracts their order.
#[derive(Debug, Default, PartialEq)]
struct Outcome {
    applied: Vec<(String, Vec<f64>)>,
    controls: Vec<(String, Option<String>)>,
    holds: Vec<String>,
}

/// The model's variable `out`.
#[derive(Debug, Deserialize)]
struct Out {
    count: usize,
    control: String,
    hold: String,
}

impl Outcome {
    /// `state` is the state after the call.
    fn expected(out: &Out, event: &Event, state: &State) -> Self {
        let actions = event.chunk().actions;
        let (control, hold) = (out.control.clone(), out.hold.clone());
        Self {
            applied: actions[actions.len() - out.count..]
                .iter()
                .map(|values| (namespace(&event.who), values.clone()))
                .collect(),
            controls: (!control.is_empty())
                .then(|| (control, state.driver()))
                .into_iter()
                .collect(),
            holds: (!hold.is_empty()).then_some(hold).into_iter().collect(),
        }
    }

    fn of(outputs: &[Output]) -> Self {
        let mut outcome = Self::default();
        for output in outputs {
            match output {
                Output::Apply(applied) => outcome
                    .applied
                    .push((applied.driver.clone(), applied.values.clone())),
                Output::Control(control) => outcome
                    .controls
                    .push((control.reason.name().to_string(), control.driver.clone())),
                Output::Hold(reason) => outcome.holds.push(reason.name().to_string()),
            }
        }
        outcome
    }
}

#[derive(Debug, Deserialize)]
struct Model {
    event: Event,
    s: State,
    out: Out,
}

struct Driver {
    arbiter: Arbiter,
    outputs: Vec<Output>,
}

impl quint_replay::Driver for Driver {
    type State = Model;

    async fn new(_index: usize, _steps: &[Step<Model>]) -> Self {
        Self {
            arbiter: Arbiter::new(CONFIG),
            outputs: Vec::new(),
        }
    }

    async fn step(&mut self, _before: &Model, step: &Step<Model>) {
        self.outputs = step.state.event.call(&mut self.arbiter);
    }

    async fn check(&mut self, model: &Model) {
        let outcome = Outcome::expected(&model.out, &model.event, &model.s);
        assert_eq!(Outcome::of(&self.outputs), outcome);
        assert_eq!(State::of(&self.arbiter), model.s);
        assert_eq!(self.arbiter.driver(), model.s.driver().as_deref(), "driver");
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
