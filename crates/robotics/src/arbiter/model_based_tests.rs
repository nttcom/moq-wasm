use std::collections::BTreeMap;

use quint_replay::{Trace, Value, boolean, int, map, traces, uint, var};

use super::*;

const UNIT_MS: u64 = 100;
const CONFIG: ArbiterConfig = ArbiterConfig {
    max_action_age_ms: 3 * UNIT_MS,
    hold_timeout_ms: 5 * UNIT_MS,
};
const ENTRIES: usize = 2;

fn string(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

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

#[derive(Debug)]
struct Event {
    kind: String,
    who: String,
    num: u64,
    basis_ms: u64,
    dt_ms: u64,
    now_ms: u64,
}

impl Event {
    fn new(event: &Value) -> Self {
        Self {
            kind: string(&event["kind"]),
            who: string(&event["who"]),
            num: uint(&event["num"]),
            basis_ms: uint(&event["basis"]) * UNIT_MS,
            dt_ms: uint(&event["dt"]) * UNIT_MS,
            now_ms: uint(&event["now"]) * UNIT_MS,
        }
    }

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
            "loss" => arbiter.session_lost(now_ms),
            other => panic!("unknown event {other}"),
        }
    }
}

/// `seq` leaves out the model's -1, which means no seq.
#[derive(Debug, PartialEq)]
struct State {
    op: String,
    enabled: bool,
    seq: BTreeMap<String, u64>,
    armed_ms: u64,
    stale: bool,
    held: String,
}

impl State {
    fn expected(s: &Value) -> Self {
        Self {
            op: string(&s["op"]),
            enabled: boolean(&s["enabled"]),
            seq: map(&s["seq"])
                .filter_map(|(who, seq)| Some((string(who), u64::try_from(int(seq)).ok()?)))
                .collect(),
            armed_ms: uint(&s["armed"]) * UNIT_MS,
            stale: boolean(&s["stale"]),
            held: string(&s["held"]),
        }
    }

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

impl Outcome {
    /// `state` is the state after the call.
    fn expected(out: &Value, event: &Event, state: &State) -> Self {
        let count = usize::try_from(uint(&out["count"])).unwrap();
        let actions = event.chunk().actions;
        let control = string(&out["control"]);
        let hold = string(&out["hold"]);
        Self {
            applied: actions[actions.len() - count..]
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

struct Step {
    event: Event,
    state: State,
    outcome: Outcome,
}

impl Step {
    fn new(state: &Value) -> Self {
        let event = Event::new(var(state, "event"));
        let s = State::expected(var(state, "s"));
        let outcome = Outcome::expected(var(state, "out"), &event, &s);
        Self {
            event,
            state: s,
            outcome,
        }
    }
}

fn replay(trace: &Trace) {
    let steps: Vec<Step> = trace.states.iter().map(Step::new).collect();
    let mut arbiter = Arbiter::new(CONFIG);
    assert_eq!(
        State::of(&arbiter),
        steps[0].state,
        "{}: init",
        trace.path.display()
    );
    for (index, step) in steps.iter().enumerate().skip(1) {
        let at = format!("{} step {index}: {:?}", trace.path.display(), step.event);
        let outputs = step.event.call(&mut arbiter);
        assert_eq!(Outcome::of(&outputs), step.outcome, "{at}");
        assert_eq!(State::of(&arbiter), step.state, "{at}");
        assert_eq!(
            arbiter.driver(),
            step.state.driver().as_deref(),
            "{at}: driver"
        );
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace);
    }
}
