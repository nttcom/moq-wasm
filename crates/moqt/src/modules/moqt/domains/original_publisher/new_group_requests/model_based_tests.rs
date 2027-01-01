use std::{sync::Arc, time::Duration};

use quint_replay::{Step, replay_all};
use serde::Deserialize;
use tokio::{sync::Notify, time::Instant};

use super::{
    super::object_numbering::{GroupBoundary, ObjectNumbering},
    *,
};
use crate::modules::test_support::is_notified;

const TIME_UNIT: Duration = MIN_GROUP_DURATION.checked_div(2).unwrap();
const MODEL_MIN_OBJECTS: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum ModelGroup {
    NoGroup,
    Open { began: u64, objects: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum ModelOutstanding {
    NotOutstanding,
    PassedOn,
    Delayed(u64),
    DelayEnded,
    DelayDone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value", rename_all_fields = "camelCase")]
enum ModelRequests {
    Disabled,
    Enabled {
        open_group: ModelGroup,
        outstanding: ModelOutstanding,
    },
}

#[derive(Debug, Deserialize)]
struct ModelState {
    now: u64,
    track: ModelGroup,
    requests: ModelRequests,
    permit: bool,
}

struct Driver {
    numbering: ObjectNumbering,
    requests: Option<NewGroupRequests>,
    requested: Arc<Notify>,
    fires_at: Option<Instant>,
}

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, _steps: &[Step<ModelState>]) -> Self {
        Self {
            numbering: ObjectNumbering::new(0),
            requests: None,
            requested: Arc::new(Notify::new()),
            fires_at: None,
        }
    }

    async fn step(&mut self, before: &ModelState, step: &Step<ModelState>) {
        let after = &step.state;
        let now = TIME_UNIT * u32::try_from(after.now).unwrap();
        match step.action.as_str() {
            "tick" => {}
            "enable" => NewGroupRequests::accept(
                &mut self.requests,
                self.requested.clone(),
                self.numbering.largest(),
                now,
            ),
            "request" => {
                self.requests
                    .as_mut()
                    .expect("the model requests only with requests enabled")
                    .request(now);
                if let ModelRequests::Enabled {
                    outstanding: ModelOutstanding::Delayed(until),
                    ..
                } = after.requests
                    && self.fires_at.is_none()
                {
                    self.fires_at = Some(
                        Instant::now() + TIME_UNIT * u32::try_from(until - after.now).unwrap(),
                    );
                }
            }
            "delayTaskNotifies" => self.await_delay_task(before).await,
            "startGroup" => {
                let on_permit = before.permit && !after.permit;
                if on_permit {
                    assert!(
                        is_notified(&self.requested),
                        "the permit the model takes is missing"
                    );
                }
                self.place(GroupBoundary::Next, now);
                self.fires_at = None;
            }
            "writeWithin" => {
                let objects = match (before.track, after.track) {
                    (ModelGroup::Open { objects: 1, .. }, ModelGroup::Open { objects: 2, .. }) => {
                        MIN_GROUP_OBJECTS - 1
                    }
                    _ => 1,
                };
                for _ in 0..objects {
                    self.place(GroupBoundary::Within, now);
                }
            }
            other => panic!("unknown action {other}"),
        }
    }

    async fn check(&mut self, model: &ModelState) {
        let expected = match model.requests {
            ModelRequests::Enabled {
                open_group,
                outstanding:
                    ModelOutstanding::Delayed(_)
                    | ModelOutstanding::DelayEnded
                    | ModelOutstanding::DelayDone,
            } => ModelRequests::Enabled {
                open_group,
                outstanding: ModelOutstanding::Delayed(0),
            },
            other => other,
        };
        assert_eq!(self.observed(), expected, "requests");
        assert_eq!(self.permit(), model.permit, "the requested Notify's permit");
        let track_objects = match model.track {
            ModelGroup::Open { objects, .. } => Some(objects),
            ModelGroup::NoGroup => None,
        };
        assert_eq!(
            self.track_objects(),
            track_objects,
            "the track's open group"
        );
    }
}

impl Driver {
    fn place(&mut self, boundary: GroupBoundary, now: Duration) {
        let placement = self
            .numbering
            .place(boundary)
            .unwrap()
            .expect("the model writes within a group only once one is open");
        if let Some(requests) = &mut self.requests {
            requests.object_placed(placement, now);
        }
    }

    async fn await_delay_task(&mut self, before: &ModelState) {
        let ModelRequests::Enabled { outstanding, .. } = before.requests else {
            panic!("the model's delay task runs only with requests enabled");
        };
        is_notified(&self.requested);
        let started = Instant::now();
        let notified =
            tokio::time::timeout(MIN_GROUP_DURATION * 10, self.requested.notified()).await;
        assert!(notified.is_ok(), "the delay task did not notify");
        match outstanding {
            ModelOutstanding::DelayEnded => {
                assert_eq!(Instant::now(), started, "an ended delay notified late")
            }
            ModelOutstanding::Delayed(_) => assert_eq!(
                Some(Instant::now()),
                self.fires_at,
                "the delay task notified at another time"
            ),
            other => panic!("the model's delay task runs while {other:?}"),
        }
        self.requested.notify_one();
    }

    fn permit(&self) -> bool {
        let permit = is_notified(&self.requested);
        if permit {
            self.requested.notify_one();
        }
        permit
    }

    fn track_objects(&self) -> Option<u64> {
        self.numbering
            .largest()
            .map(|largest| model_objects(largest.object_id + 1))
    }

    fn observed(&self) -> ModelRequests {
        let Some(requests) = &self.requests else {
            return ModelRequests::Disabled;
        };
        ModelRequests::Enabled {
            open_group: match &requests.open_group {
                None => ModelGroup::NoGroup,
                Some(group) => ModelGroup::Open {
                    began: u64::try_from(group.began_at.as_nanos() / TIME_UNIT.as_nanos()).unwrap(),
                    objects: model_objects(group.objects),
                },
            },
            outstanding: match &requests.outstanding {
                None => ModelOutstanding::NotOutstanding,
                Some(Outstanding::PassedOn) => ModelOutstanding::PassedOn,
                Some(Outstanding::Delayed(_)) => ModelOutstanding::Delayed(0),
            },
        }
    }
}

fn model_objects(objects: u64) -> u64 {
    if objects >= MIN_GROUP_OBJECTS {
        MODEL_MIN_OBJECTS
    } else {
        assert!(
            objects < MODEL_MIN_OBJECTS,
            "{objects} objects have no model count"
        );
        objects
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
