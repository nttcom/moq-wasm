use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use moqt::subscribe::FilterType;
use quint_replay::{Step, negative_as_none, replay_all};
use serde::{Deserialize, Deserializer};
use tokio::task::JoinHandle;

use super::*;
use crate::modules::{
    directory::track::{Consumer, DeliveryUpdate, DownstreamSubscription},
    domain::{delivery_control::ResumingDelivery, session_peer::SessionPeer},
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

#[derive(Debug, Deserialize)]
struct State {
    /// The newest run of each group, 0 for none.
    #[serde(rename = "cache", deserialize_with = "per_group")]
    runs: [u64; 2],
    #[serde(deserialize_with = "negative_as_none")]
    largest: Option<u64>,
    forward: bool,
    start: u64,
    #[serde(deserialize_with = "negative_as_none")]
    floor: Option<u64>,
    position: u64,
    work: BTreeSet<u64>,
    #[serde(deserialize_with = "per_group")]
    recorded: [u64; 2],
    observed: BTreeSet<u64>,
    resuming: bool,
    /// How many groups are in range: 2 is open-ended.
    end: u64,
    exited: bool,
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

/// From `start`, open-ended when `end` is 2 and to the end of group 0 when 1.
fn filter_to(start: u64, end: u64) -> FilterType {
    let location = location_of(start);
    match end {
        2 => FilterType::AbsoluteStart { location },
        _ => FilterType::AbsoluteRange {
            location,
            end_group: end - 1,
        },
    }
}

fn per_group<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u64; 2], D::Error> {
    let by_group = BTreeMap::<u64, u64>::deserialize(deserializer)?;
    Ok([by_group[&0], by_group[&1]])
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
    /// `None` once the model closed the control channel.
    consumer: Option<Consumer>,
    steps: Arc<SchedulerSteps>,
    task_receiver: mpsc::Receiver<GroupSendTask>,
    upstream_end_sender: watch::Sender<bool>,
    /// The take, and the Largest Object then.
    resuming: Option<(ResumingDelivery, Option<moqt::object::Location>)>,
    scheduler: JoinHandle<SchedulerExit>,
    /// The tasks the scheduler sent that no `send` of the model took yet.
    unsent: Vec<GroupSendTask>,
    observed: BTreeSet<u64>,
}

impl quint_replay::Driver for Driver {
    type State = State;

    async fn new(init: &State) -> Self {
        let cache = Arc::new(TrackCache::with_subgroup_opened_capacity(1));
        if init.runs[0] != 0 {
            arrive(&cache, init.runs[0]);
        }
        let filter_type = filter_to(init.start, init.end);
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
            consumer: Some(consumer),
            steps,
            task_receiver,
            upstream_end_sender,
            resuming: None,
            scheduler,
            unsent: Vec::new(),
            observed: BTreeSet::new(),
        }
    }

    async fn step(&mut self, _before: &State, step: &Step<State>) {
        match step.action.as_str() {
            "arrive" => {
                let group_id: u64 = step.pick("k");
                arrive(&self.cache, step.state.runs[group_id as usize]);
            }
            "update" => {
                let largest = self.cache.largest_location();
                self.update(step.pick("f"), step.pick("at"), step.pick("end"), largest);
            }
            "take" => {
                let largest = self.cache.largest_location();
                self.resuming = Some((self.consumer().mark_resuming(), largest));
            }
            "resume" => {
                let (resuming, largest) = self.resuming.take().expect("a resume was taken");
                self.update(true, step.pick("at"), step.pick("end"), largest);
                drop(resuming);
            }
            "giveUp" => drop(self.resuming.take()),
            "close" => self.consumer = None,
            "endUpstream" => {
                self.upstream_end_sender.send_replace(true);
            }
            "wakeEnded" => self.wake(SchedulerWake::UpstreamEnded).await,
            "wakeOpened" | "wakeLagged" => self.wake(SchedulerWake::Opened).await,
            "wakeUpdated" | "wakeClosed" => self.wake(SchedulerWake::Updated).await,
            "send" => self.send(step.pick("r")),
            other => panic!("unknown action {other}"),
        }
    }

    fn check(&mut self, model: &State) {
        assert_eq!(
            self.scheduler.is_finished(),
            model.exited,
            "the scheduler exited"
        );
        assert!(
            model.exited || self.steps.is_waiting(),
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
        let Some(consumer) = &self.consumer else {
            return;
        };
        let control = consumer.delivery_control();
        assert_eq!(control.resuming, model.resuming, "a resume is taken");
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
            let expected: Vec<usize> = (run != 0)
                .then(|| 0..=generation(run))
                .into_iter()
                .flatten()
                .collect();
            assert_eq!(generations, expected, "the runs of group {group_id}");
        }
    }
}

impl Driver {
    /// As `subscribe_update` does for a SUBSCRIBE_UPDATE with an
    /// AbsoluteStart filter.
    fn update(
        &mut self,
        forward: bool,
        start: u64,
        end: u64,
        largest: Option<moqt::object::Location>,
    ) {
        let requested = self.consumer().delivery_control().requested(
            PRIORITY,
            forward,
            Some(filter_to(start, end)),
            largest,
        );
        self.consumer().update_delivery(|_| {
            Some(DeliveryUpdate {
                requested,
                told_largest: None,
            })
        });
    }

    fn consumer(&mut self) -> &mut Consumer {
        self.consumer.as_mut().expect("the control channel is open")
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
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
