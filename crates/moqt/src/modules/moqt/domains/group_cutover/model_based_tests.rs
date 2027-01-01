use std::collections::BTreeSet;

use quint_replay::{Step, negative_as_none, replay_all};
use serde::{Deserialize, Deserializer};

use super::*;

type Loc = (u64, u64);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelState {
    #[serde(deserialize_with = "negative_as_none")]
    newest: Option<u64>,
    current_start: u64,
    #[serde(deserialize_with = "cut")]
    cut: Option<u64>,
    prev_sent: BTreeSet<Loc>,
    cur_sent: BTreeSet<Loc>,
    seen: BTreeSet<Loc>,
    taken_prev: BTreeSet<u64>,
    taken_cur: BTreeSet<u64>,
    duplicated: bool,
}

fn cut<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(tag = "tag", content = "value")]
    enum Cutover {
        Waiting,
        At(u64),
    }
    Ok(match Cutover::deserialize(deserializer)? {
        Cutover::Waiting => None,
        Cutover::At(group_id) => Some(group_id),
    })
}

struct Driver {
    cutover: GroupCutover,
    seen: BTreeSet<Loc>,
    taken_prev: BTreeSet<u64>,
    taken_cur: BTreeSet<u64>,
    duplicated: bool,
}

impl Driver {
    fn hand(&mut self, objects: BTreeSet<Loc>) {
        self.duplicated |= !self.seen.is_disjoint(&objects);
        self.seen.extend(objects);
    }
}

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, steps: &[Step<ModelState>]) -> Self {
        let init = &steps[0].state;
        Self {
            cutover: GroupCutover::waiting_after(init.newest, init.current_start),
            seen: init.seen.clone(),
            taken_prev: init.taken_prev.clone(),
            taken_cur: BTreeSet::new(),
            duplicated: false,
        }
    }

    async fn step(&mut self, before: &ModelState, step: &Step<ModelState>) {
        let after = &step.state;
        match step.action.as_str() {
            "previousDelivers" => {
                let group_id = step.pick("g");
                if self.cutover.take_previous(group_id) {
                    self.taken_prev.insert(group_id);
                    self.hand(arrived(&before.prev_sent, &after.prev_sent, group_id));
                }
            }
            "currentDelivers" => {
                let group_id = step.pick("g");
                if self.cutover.take_current(group_id) {
                    self.taken_cur.insert(group_id);
                    self.hand(arrived(&before.cur_sent, &after.cur_sent, group_id));
                }
            }
            "releasePrevious" => assert!(
                !self.cutover.previous_owes_group(),
                "the previous subscription still owed a group"
            ),
            "previousEnds" => {}
            other => panic!("unknown action {other}"),
        }
    }

    async fn check(&mut self, model: &ModelState) {
        assert_eq!(self.cutover.cutover, model.cut, "the cutover");
        assert_eq!(
            self.cutover.newest, model.newest,
            "the newest group the previous one handed out"
        );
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

fn arrived(before: &BTreeSet<Loc>, after: &BTreeSet<Loc>, group_id: u64) -> BTreeSet<Loc> {
    let objects: BTreeSet<Loc> = after.difference(before).copied().collect();
    assert!(
        !objects.is_empty() && objects.iter().all(|(group, _)| *group == group_id),
        "the peer delivered {objects:?} for group {group_id}"
    );
    objects
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
