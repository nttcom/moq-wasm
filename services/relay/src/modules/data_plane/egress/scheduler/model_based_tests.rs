use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    time::Duration,
};

use model_traces::{Trace, Value, action, boolean, int, map, nondet, set, traces, uint, var};
use moqt::subscribe::FilterType;
use tokio::{runtime::Builder, task::JoinHandle};

use super::*;
use crate::modules::{
    directory::track::{Consumer, DownstreamSubscription},
    domain::session_peer::SessionPeer,
    test_support::{
        directory_fixtures::track_key,
        relay_harness::fixtures::{
            cached_object::{stream_key, stream_object},
            location,
        },
        scheduler_steps::{SchedulerSteps, SchedulerWake},
    },
};

const PRIORITY: u8 = 128;
/// Room for every task of a scan, so the scheduler finishes a wake before the
/// test takes them.
const TASK_CAPACITY: usize = 4;

/// The model numbers the runs 1, 2 of group 0 and 3, 4 of group 1.
fn group(run: u64) -> u64 {
    (run - 1) / 2
}

fn generation(run: u64) -> usize {
    usize::try_from((run - 1) % 2).unwrap()
}

/// The model's Location `4 * group + object`.
fn location_of(model_location: u64) -> moqt::object::Location {
    location(model_location / 4, model_location % 4)
}

/// The Object ID of a run's one object: the second run of a group reopens the
/// subgroup after object 0.
fn first_object_id(run: u64) -> u64 {
    u64::try_from(generation(run)).unwrap()
}

fn optional_location(value: &Value) -> Option<u64> {
    u64::try_from(int(value)).ok()
}

#[derive(Debug)]
struct State {
    /// The newest run of each group, 0 for none.
    runs: [u64; 2],
    largest: Option<u64>,
    forward: bool,
    start: u64,
    floor: Option<u64>,
    position: u64,
    work: BTreeSet<u64>,
    recorded: [u64; 2],
    observed: BTreeSet<u64>,
}

impl State {
    /// The tasks of the runs a wake picked that no `send` took yet. No task
    /// for a run whose group already scheduled that run or a newer one.
    fn unsent(&self) -> BTreeSet<(SubgroupKey, usize, ObjectCursor)> {
        self.work
            .iter()
            .copied()
            .filter(|&run| run > self.recorded[group(run) as usize])
            .map(|run| {
                let first_location = 4 * group(run) + first_object_id(run);
                let object_id = first_location.max(self.position) - 4 * group(run);
                (
                    stream_key(group(run)),
                    generation(run),
                    ObjectCursor::At(object_id),
                )
            })
            .collect()
    }
}

struct Step {
    action: String,
    k: Option<u64>,
    f: Option<bool>,
    at: Option<u64>,
    r: Option<u64>,
    state: State,
}

fn per_group(value: &Value) -> [u64; 2] {
    let by_group: BTreeMap<u64, u64> = map(value).map(|(k, r)| (uint(k), uint(r))).collect();
    [by_group[&0], by_group[&1]]
}

fn runs(value: &Value) -> BTreeSet<u64> {
    set(value).iter().map(uint).collect()
}

impl Step {
    fn new(state: &Value) -> Self {
        let s = var(state, "s");
        Self {
            action: action(state).to_owned(),
            k: nondet(state, "k").map(uint),
            f: nondet(state, "f").map(boolean),
            at: nondet(state, "at").map(uint),
            r: nondet(state, "r").map(uint),
            state: State {
                runs: per_group(&s["cache"]),
                largest: optional_location(&s["largest"]),
                forward: boolean(&s["forward"]),
                start: uint(&s["start"]),
                floor: optional_location(&s["floor"]),
                position: uint(&s["position"]),
                work: runs(&s["work"]),
                recorded: per_group(&s["recorded"]),
                observed: runs(&s["observed"]),
            },
        }
    }
}

/// A stream that delivers the first object of `run` and resets, so that the
/// next stream of its subgroup starts the next run.
fn arrive(cache: &TrackCache, run: u64) {
    let stream = cache.open_subgroup(stream_key(group(run)));
    stream
        .insert(stream_object(group(run), first_object_id(run)))
        .expect("the track is well formed");
    drop(stream);
}

/// Runs the scheduler up to its next stop: the paused clock advances only
/// once nothing else can run.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

struct Driver {
    cache: Arc<TrackCache>,
    consumer: Consumer,
    steps: Arc<SchedulerSteps>,
    task_receiver: mpsc::Receiver<GroupSendTask>,
    _upstream_end_sender: watch::Sender<bool>,
    scheduler: JoinHandle<SchedulerExit>,
    /// The tasks the scheduler sent that no `send` of the model took yet.
    unsent: Vec<GroupSendTask>,
    observed: BTreeSet<u64>,
}

impl Driver {
    async fn new(init: &State) -> Self {
        let cache = Arc::new(TrackCache::with_subgroup_opened_capacity(1));
        if init.runs[0] != 0 {
            arrive(&cache, init.runs[0]);
        }
        let filter_type = FilterType::AbsoluteStart {
            location: location_of(init.start),
        };
        let control = DeliveryControl::new(PRIORITY, init.forward, &filter_type, None);
        let subscription = DownstreamSubscription {
            track_key: track_key(),
            filter_type,
            joining_location: None,
        };
        let (consumer, signals) = Consumer::new(subscription, SessionPeer::Client, control);
        let steps = Arc::new(SchedulerSteps::default());
        steps.hold();
        let (task_sender, task_receiver) = mpsc::channel(TASK_CAPACITY);
        let upstream_end_sender = watch::Sender::new(false);
        let (ready_sender, mut ready_receiver) = oneshot::channel();
        let scheduler = EgressScheduler::new(
            cache.clone(),
            GroupOrder::Ascending,
            task_sender,
            signals.delivery_control_receiver,
            upstream_end_sender.subscribe(),
        )
        .with_steps(steps.clone());
        let scheduler = tokio::spawn(scheduler.run(ready_sender));
        settle().await;
        ready_receiver
            .try_recv()
            .expect("the scheduler is ready after its first scan");
        Self {
            cache,
            consumer,
            steps,
            task_receiver,
            _upstream_end_sender: upstream_end_sender,
            scheduler,
            unsent: Vec::new(),
            observed: BTreeSet::new(),
        }
    }

    async fn step(&mut self, step: &Step) {
        match step.action.as_str() {
            "arrive" => {
                let group_id = step.k.expect("arrive picks k");
                arrive(&self.cache, step.state.runs[group_id as usize]);
            }
            "update" => self.update(
                step.f.expect("update picks f"),
                step.at.expect("update picks at"),
            ),
            "wakeOpened" | "wakeLagged" => self.wake(SchedulerWake::Opened).await,
            "wakeUpdated" => self.wake(SchedulerWake::Updated).await,
            "send" => self.send(step.r.expect("send picks r")),
            other => panic!("unknown action {other}"),
        }
    }

    /// As `subscribe_update` does for a SUBSCRIBE_UPDATE with an
    /// AbsoluteStart filter.
    fn update(&mut self, forward: bool, start: u64) {
        let requested = self.consumer.delivery_control().requested(
            PRIORITY,
            forward,
            Some(FilterType::AbsoluteStart {
                location: location_of(start),
            }),
            self.cache.largest_location(),
        );
        self.consumer.update_delivery(requested, None);
    }

    async fn wake(&mut self, wake: SchedulerWake) {
        self.steps.release(wake);
        settle().await;
    }

    fn send(&mut self, run: u64) {
        let key = stream_key(group(run));
        if let Some(index) = self
            .unsent
            .iter()
            .position(|task| task.key == key && task.generation == generation(run))
        {
            self.unsent.remove(index);
            self.observed.insert(run);
        }
    }

    fn check(&mut self, model: &State) {
        assert!(!self.scheduler.is_finished(), "the scheduler runs");
        assert!(
            self.steps.is_waiting(),
            "the scheduler stops before its next wake"
        );
        while let Ok(task) = self.task_receiver.try_recv() {
            self.unsent.push(task);
        }
        let unsent: BTreeSet<_> = self
            .unsent
            .iter()
            .map(|task| (task.key, task.generation, task.object_id))
            .collect();
        assert_eq!(unsent.len(), self.unsent.len(), "each task is sent once");
        assert_eq!(unsent, model.unsent(), "the tasks no send took yet");
        assert_eq!(self.observed, model.observed, "the observed runs");
        let control = self.consumer.delivery_control();
        assert_eq!(
            (control.forward, control.start, control.largest_at_restart),
            (
                model.forward,
                Some(location_of(model.start)),
                model.floor.map(location_of)
            ),
            "the delivery control"
        );
        assert_eq!(
            self.cache.largest_location(),
            model.largest.map(location_of),
            "the largest location"
        );
        for (group_id, &run) in (0..).zip(&model.runs) {
            let generations: Vec<usize> = self
                .cache
                .subgroup_runs_in_group(group_id, ObjectCursor::At(0))
                .iter()
                .map(|run| run.generation)
                .collect();
            let expected: Vec<usize> = (run != 0).then(|| generation(run)).into_iter().collect();
            assert_eq!(generations, expected, "the runs of group {group_id}");
        }
    }
}

async fn replay(trace: &Trace, replayed: &mut BTreeMap<String, usize>) {
    let steps: Vec<Step> = trace.states.iter().map(Step::new).collect();
    let mut driver = Driver::new(&steps[0].state).await;
    driver.check(&steps[0].state);
    for (index, step) in steps.iter().enumerate().skip(1) {
        eprintln!(
            "{} step {index}: {} k={:?} f={:?} at={:?} r={:?}",
            trace.path.display(),
            step.action,
            step.k,
            step.f,
            step.at,
            step.r
        );
        driver.step(step).await;
        driver.check(&step.state);
        *replayed.entry(step.action.clone()).or_default() += 1;
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();
    let mut replayed = BTreeMap::new();

    // Act / Assert
    for trace in &traces {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(replay(trace, &mut replayed));
    }
    // Not `eprintln!`, which a passing test keeps to itself.
    writeln!(std::io::stderr(), "replayed steps: {replayed:?}").unwrap();
}
