//! Replays the traces of `group_cutover_subgroups_current` and
//! `group_cutover_datagrams_current`
//! (docs/architecture/moqt/models/group_cutover.qnt) on `GroupCutover`, and
//! checks after every step that the code is in the state the model is in.
//! `docs/architecture/moqt/models/mbt.sh` generates the traces and runs this.
//!
//! The model's peers (`prevSent`, `curSent`, `previous`) only pick what
//! arrives.

use std::collections::BTreeSet;

use serde_json::Value;
use tokio::sync::oneshot::{self, error::TryRecvError};

use super::*;
use crate::modules::test_support::model_traces::{
    Trace, action, boolean, int, nondet, set, tag, traces, tuple, var,
};

/// (Group ID, Object ID)
type Loc = (u64, u64);

#[derive(Debug)]
struct ModelState {
    action: String,
    /// The `g` the action picked.
    group_id: Option<u64>,
    /// `None` for -1.
    newest: Option<u64>,
    current_start: u64,
    cut: Option<u64>,
    prev_sent: BTreeSet<Loc>,
    cur_sent: BTreeSet<Loc>,
    seen: BTreeSet<Loc>,
    taken_prev: BTreeSet<u64>,
    taken_cur: BTreeSet<u64>,
    duplicated: bool,
}

struct Driver {
    cutover: GroupCutover,
    cut_over_receiver: oneshot::Receiver<()>,
    seen: BTreeSet<Loc>,
    taken_prev: BTreeSet<u64>,
    taken_cur: BTreeSet<u64>,
    duplicated: bool,
}

impl Driver {
    fn new(init: &ModelState) -> Self {
        let (cut_over, cut_over_receiver) = oneshot::channel();
        Self {
            cutover: GroupCutover::waiting_after(init.newest, init.current_start, cut_over),
            cut_over_receiver,
            seen: init.seen.clone(),
            taken_prev: init.taken_prev.clone(),
            taken_cur: BTreeSet::new(),
            duplicated: false,
        }
    }

    fn step(&mut self, before: &ModelState, after: &ModelState) {
        match after.action.as_str() {
            "previousDelivers" => {
                let group_id = after.group_id.expect("previousDelivers picks a group");
                if self.cutover.take_previous(group_id) {
                    self.taken_prev.insert(group_id);
                    self.hand(arrived(&before.prev_sent, &after.prev_sent, group_id));
                }
            }
            "currentDelivers" => {
                let group_id = after.group_id.expect("currentDelivers picks a group");
                if self.cutover.take_current(group_id) {
                    self.taken_cur.insert(group_id);
                    self.hand(arrived(&before.cur_sent, &after.cur_sent, group_id));
                }
            }
            "releasePrevious" => assert!(
                self.cutover.release_previous(),
                "release_previous kept the previous subscription"
            ),
            // `Router::retire` leaves `GroupCutover` alone.
            "previousEnds" => {}
            other => panic!("unknown action {other}"),
        }
    }

    fn hand(&mut self, objects: BTreeSet<Loc>) {
        self.duplicated |= !self.seen.is_disjoint(&objects);
        self.seen.extend(objects);
    }

    fn check(&mut self, model: &ModelState) {
        assert_eq!(self.cutover.cutover(), model.cut, "the cutover");
        // The model keeps counting `newest` after the cutover is fixed; the
        // code forgets it.
        if let Cutover::Waiting { newest, .. } = &self.cutover.state {
            assert_eq!(*newest, model.newest, "the newest group while waiting");
        }
        let signalled = matches!(self.cut_over_receiver.try_recv(), Err(TryRecvError::Closed));
        assert_eq!(signalled, model.cut.is_some(), "cut_over dropped");
        assert_eq!(self.seen, model.seen, "the objects handed out");
        assert_eq!(
            self.taken_prev, model.taken_prev,
            "groups taken from the previous one"
        );
        assert_eq!(
            self.taken_cur, model.taken_cur,
            "groups taken from the current one"
        );
        assert_eq!(
            self.duplicated, model.duplicated,
            "an object handed out twice"
        );
    }
}

/// The objects of `group_id` the peer delivered in a step: one datagram or
/// one subgroup stream.
fn arrived(before: &BTreeSet<Loc>, after: &BTreeSet<Loc>, group_id: u64) -> BTreeSet<Loc> {
    let objects: BTreeSet<Loc> = after.difference(before).copied().collect();
    assert!(
        !objects.is_empty() && objects.iter().all(|(group, _)| *group == group_id),
        "the peer delivered {objects:?} for group {group_id}"
    );
    objects
}

fn uint(value: &Value) -> u64 {
    u64::try_from(int(value)).unwrap()
}

fn locs(value: &Value) -> BTreeSet<Loc> {
    set(value)
        .iter()
        .map(|loc| {
            let loc = tuple(loc);
            (uint(&loc[0]), uint(&loc[1]))
        })
        .collect()
}

fn groups(value: &Value) -> BTreeSet<u64> {
    set(value).iter().map(uint).collect()
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    let newest = int(&s["newest"]);
    ModelState {
        action: action(state).to_owned(),
        group_id: nondet(state, "g").map(uint),
        newest: (newest >= 0).then(|| u64::try_from(newest).unwrap()),
        current_start: uint(&s["currentStart"]),
        cut: match tag(&s["cut"]) {
            "Waiting" => None,
            "At" => Some(uint(&s["cut"]["value"])),
            other => panic!("unknown Cutover {other}"),
        },
        prev_sent: locs(&s["prevSent"]),
        cur_sent: locs(&s["curSent"]),
        seen: locs(&s["seen"]),
        taken_prev: groups(&s["takenPrev"]),
        taken_cur: groups(&s["takenCur"]),
        duplicated: boolean(&s["duplicated"]),
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new(&states[0]);
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        // Identifies the trace file and step of a failing assertion.
        eprintln!(
            "{} step {}: {}",
            trace.path.display(),
            index + 1,
            pair[1].action
        );
        driver.step(&pair[0], &pair[1]);
        driver.check(&pair[1]);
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
