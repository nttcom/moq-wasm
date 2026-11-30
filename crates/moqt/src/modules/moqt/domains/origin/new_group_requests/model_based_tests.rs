//! Replays the traces of `new_group_requests_current`
//! (docs/architecture/moqt/models/new_group_requests.qnt) on
//! `NewGroupRequests` and the `ObjectNumbering` that places its objects, and
//! checks after every step that the code is in the state the model is in.
//! `docs/architecture/moqt/models/mbt.sh` generates the traces and runs this.
//!
//! The model counts time in units of half `MIN_GROUP_DURATION` and objects
//! up to 2 (`MIN_OBJECTS`), which stands for `MIN_GROUP_OBJECTS` or more.
//! The delay task runs only while the driver awaits it, at the step the
//! model has it notify; the tokio clock (paused) moves only then.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde_json::Value;
use tokio::{sync::Notify, time::Instant};

use super::{
    super::object_numbering::{GroupBoundary, ObjectNumbering},
    *,
};
use crate::modules::test_support::is_notified;

/// Names the directory holding the `*.itf.json` traces.
const TRACES_ENV: &str = "NEW_GROUP_REQUESTS_TRACES";
const TIME_UNIT: Duration = MIN_GROUP_DURATION.checked_div(2).unwrap();
const MODEL_MIN_OBJECTS: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelGroup {
    NoGroup,
    Open { began: u64, objects: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelOutstanding {
    NotOutstanding,
    PassedOn,
    Delayed(u64),
    DelayEnded,
    DelayDone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelRequests {
    Disabled,
    Enabled {
        open_group: ModelGroup,
        outstanding: ModelOutstanding,
    },
}

#[derive(Debug, Clone)]
struct ModelState {
    action: String,
    now: u64,
    track: ModelGroup,
    requests: ModelRequests,
    permit: bool,
}

struct Driver {
    numbering: ObjectNumbering,
    requests: Option<NewGroupRequests>,
    requested: Arc<Notify>,
    /// When the delay task of the outstanding request is to notify.
    fires_at: Option<Instant>,
}

impl Driver {
    fn new() -> Self {
        Self {
            numbering: ObjectNumbering::new(0),
            requests: None,
            requested: Arc::new(Notify::new()),
            fires_at: None,
        }
    }

    async fn step(&mut self, before: &ModelState, after: &ModelState) {
        let now = TIME_UNIT * u32::try_from(after.now).unwrap();
        match after.action.as_str() {
            "init" | "tick" => {}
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

    /// Lets the delay task run until it notifies and checks it does so at
    /// the time the model has it notify.
    async fn await_delay_task(&mut self, before: &ModelState) {
        let ModelRequests::Enabled { outstanding, .. } = before.requests else {
            panic!("the model's delay task runs only with requests enabled");
        };
        // A permit already stored would answer the wait below in its place.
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
        // The wait took the permit the model now holds.
        self.requested.notify_one();
    }

    fn permit(&self) -> bool {
        let permit = is_notified(&self.requested);
        if permit {
            self.requested.notify_one();
        }
        permit
    }

    /// In model terms (`model_objects`); `began` is not compared because the
    /// numbering does not know when the group began.
    fn track_objects(&self) -> Option<u64> {
        self.numbering
            .largest()
            .map(|largest| model_objects(largest.object_id + 1))
    }

    /// The requests in the model's terms, every delayed request as
    /// `Delayed(0)`.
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

    fn check(&self, model: &ModelState) {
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

fn int(value: &Value) -> u64 {
    value["#bigint"].as_str().unwrap().parse().unwrap()
}

fn tag(value: &Value) -> &str {
    value["tag"].as_str().unwrap()
}

/// The model variable `name`, prefixed in the trace with its module path.
fn var<'a>(state: &'a Value, name: &str) -> &'a Value {
    let suffix = format!("::{name}");
    state
        .as_object()
        .unwrap()
        .iter()
        .find(|(key, _)| key.ends_with(&suffix))
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("no variable {name}"))
}

fn group(value: &Value) -> ModelGroup {
    match tag(value) {
        "NoGroup" => ModelGroup::NoGroup,
        "Open" => ModelGroup::Open {
            began: int(&value["value"]["began"]),
            objects: int(&value["value"]["objects"]),
        },
        other => panic!("unknown OpenGroup {other}"),
    }
}

fn outstanding(value: &Value) -> ModelOutstanding {
    match tag(value) {
        "NotOutstanding" => ModelOutstanding::NotOutstanding,
        "PassedOn" => ModelOutstanding::PassedOn,
        "Delayed" => ModelOutstanding::Delayed(int(&value["value"])),
        "DelayEnded" => ModelOutstanding::DelayEnded,
        "DelayDone" => ModelOutstanding::DelayDone,
        other => panic!("unknown Outstanding {other}"),
    }
}

fn model_state(state: &Value) -> ModelState {
    let requests = var(state, "requests");
    ModelState {
        action: state["mbt::actionTaken"].as_str().unwrap().to_owned(),
        now: int(var(state, "now")),
        track: group(var(state, "track")),
        requests: match tag(requests) {
            "Disabled" => ModelRequests::Disabled,
            "Enabled" => ModelRequests::Enabled {
                open_group: group(&requests["value"]["openGroup"]),
                outstanding: outstanding(&requests["value"]["outstanding"]),
            },
            other => panic!("unknown Requests {other}"),
        },
        permit: var(state, "permit").as_bool().unwrap(),
    }
}

fn traces(dir: &Path) -> Vec<PathBuf> {
    let mut traces: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("reading {}: {error}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".itf.json"))
        .collect();
    traces.sort();
    assert!(!traces.is_empty(), "no traces in {}", dir.display());
    traces
}

async fn replay(trace: &Path) {
    let json: Value = serde_json::from_str(&fs::read_to_string(trace).unwrap()).unwrap();
    let states: Vec<ModelState> = json["states"]
        .as_array()
        .unwrap()
        .iter()
        .map(model_state)
        .collect();
    let mut driver = Driver::new();
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        // Identifies the trace file and step of a failing assertion.
        eprintln!("{} step {}: {}", trace.display(), index + 1, pair[1].action);
        driver.step(&pair[0], &pair[1]).await;
        driver.check(&pair[1]);
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let dir = std::env::var(TRACES_ENV).unwrap_or_else(|_| panic!("set {TRACES_ENV}"));

    // Act / Assert
    for trace in traces(Path::new(&dir)) {
        replay(&trace).await;
    }
}
