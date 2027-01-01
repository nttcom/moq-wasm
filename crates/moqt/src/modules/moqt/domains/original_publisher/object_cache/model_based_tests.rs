//! Replays `docs/architecture/moqt/models/cache_expiry.qnt`: writes go through
//! `OriginalPublisher`, so its `CacheExpiryTask` is the real one.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
    time::Duration,
};

use bytes::Bytes;
use futures::FutureExt;
use quint_replay::{Step, assert_eq, replay_all};
use serde::Deserialize;

use super::{
    super::{OriginalPublisher, track_key},
    FetchRange, MAX_CACHED_BYTES, OBJECT_OVERHEAD_BYTES, Retention,
};
use crate::{
    TrackName, TrackNamespace,
    modules::{executor, test_support::location},
};

const TIME_UNIT: Duration = Duration::from_secs(1);
/// The model's `RETENTION` and `MAX_WRITES`.
const RETENTION: Duration = TIME_UNIT.saturating_mul(2);
const MAX_WRITES: u64 = 4;

static NAMESPACE: LazyLock<TrackNamespace> = LazyLock::new(|| TrackNamespace::from(["ns"]));
static TRACK: LazyLock<TrackName> = LazyLock::new(|| TrackName::from("track"));
/// Every payload is a slice of this, so the byte limit is reached without
/// writing the memory.
static ZEROS: LazyLock<Bytes> =
    LazyLock::new(|| Bytes::from(vec![0; MAX_CACHED_BYTES + 1 - OBJECT_OVERHEAD_BYTES]));

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum ModelRetention {
    For,
    NewestOnly,
}

impl From<ModelRetention> for Retention {
    fn from(model: ModelRetention) -> Self {
        match model {
            ModelRetention::For => Self::For(RETENTION),
            ModelRetention::NewestOnly => Self::NewestOnly,
        }
    }
}

/// Without `Exited`, which only a `_without_` instance reaches.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum ModelTask {
    NoTask,
    Armed(u64),
}

#[derive(Debug, PartialEq, Deserialize)]
struct ModelEntry {
    id: u64,
    at: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelState {
    retention: ModelRetention,
    now: u64,
    entries: Vec<ModelEntry>,
    task: ModelTask,
    next_id: u64,
    last_served: BTreeSet<u64>,
}

struct Driver {
    origin: OriginalPublisher,
    started: Duration,
    /// What each written object counts against the byte limit.
    sizes: BTreeMap<u64, usize>,
    last_served: BTreeSet<u64>,
}

impl Driver {
    /// Writes object `id` as group `id`, sized so that the byte limit drops
    /// what the model dropped.
    async fn write(&mut self, dropped: u64, after: &ModelState) {
        let id = after.next_id - 1;
        let older: usize = after
            .entries
            .iter()
            .filter(|entry| entry.id != id)
            .map(|entry| self.sizes[&entry.id])
            .sum();
        // Each write leaves a quarter of the room the one before it left, so
        // later writes fit, and every object is larger than that room.
        let room_left = MAX_CACHED_BYTES >> (2 * (id + 1));
        let size = if id + 1 == MAX_WRITES && older == 0 {
            // Alone over the limit: the newest object stays all the same.
            MAX_CACHED_BYTES + 1
        } else if dropped == 0 {
            3 * room_left
        } else {
            MAX_CACHED_BYTES - room_left - older
        };
        self.sizes.insert(id, size);
        let payload = ZEROS.slice(..size - OBJECT_OVERHEAD_BYTES);
        self.origin
            .write_group(&NAMESPACE, &TRACK, payload)
            .await
            .unwrap();
    }

    /// `ObjectCache::resolve` for every object, as `serve_fetch` calls it.
    async fn fetch(&mut self) {
        let mut state = self.origin.state.lock().await;
        let track = state
            .tracks
            .get_mut(&track_key(&NAMESPACE, &TRACK))
            .unwrap();
        let range = track
            .cache
            .resolve(location(0, 0), location(u64::MAX, 0), executor::now());
        self.last_served = match range {
            FetchRange::Serve { objects, .. } => objects
                .iter()
                .map(|object| object.location.group_id)
                .collect(),
            FetchRange::NoObjects => BTreeSet::new(),
            FetchRange::InvalidRange => panic!("the range covers every object"),
        };
    }

    fn units(&self, at: Duration) -> u64 {
        let since = at - self.started;
        assert_eq!(since.subsec_nanos(), 0, "only a tick moves the clock");
        since.as_secs()
    }
}

/// Moves the paused clock without letting the expiry task run: `advance`
/// yields only after it has moved the clock, and is polled once.
fn advance_alone(duration: Duration) {
    let _ = tokio::time::advance(duration).now_or_never();
}

/// Lets the expiry task run as far as it can, without moving the paused clock.
async fn run_tasks() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, steps: &[Step<ModelState>]) -> Self {
        let init = &steps[0].state;
        // `executor::now` counts from its first call in the process, which the
        // paused clock of the first trace is still behind.
        executor::now();
        advance_alone(TIME_UNIT);
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(&NAMESPACE, &TRACK, 0, init.retention.into())
            .await
            .unwrap();
        Self {
            origin,
            started: executor::now(),
            sizes: BTreeMap::new(),
            last_served: BTreeSet::new(),
        }
    }

    async fn step(&mut self, _before: &ModelState, step: &Step<ModelState>) {
        let after = &step.state;
        match step.action.as_str() {
            "tick" => advance_alone(TIME_UNIT),
            "write" => self.write(step.pick("dropped"), after).await,
            "fetch" => self.fetch().await,
            "taskEvict" => {}
            other => panic!("unknown action {other}"),
        }
        // While the model's task is due and has not taken `taskEvict`, the
        // code's must not run. Otherwise it runs: a late wake leaves an entry
        // behind, an early one changes nothing and is not seen.
        if !matches!(after.task, ModelTask::Armed(deadline) if after.now >= deadline) {
            run_tasks().await;
        }
    }

    async fn check(&mut self, model: &ModelState) {
        let state = self
            .origin
            .state
            .try_lock()
            .expect("no step holds the lock");
        let track = &state.tracks[&track_key(&NAMESPACE, &TRACK)];
        assert_eq!(self.units(executor::now()), model.now, "now");
        let entries: Vec<ModelEntry> = track
            .cache
            .entries
            .iter()
            .map(|entry| ModelEntry {
                id: entry.object.location.group_id,
                at: self.units(entry.cached_at),
            })
            .collect();
        assert_eq!(entries, model.entries, "the cached objects");
        assert_eq!(
            track.cache_expiry.is_some(),
            matches!(model.task, ModelTask::Armed(_)),
            "the expiry task"
        );
        assert_eq!(
            track
                .numbering
                .largest()
                .map_or(0, |largest| largest.group_id + 1),
            model.next_id,
            "the next object"
        );
        assert_eq!(self.last_served, model.last_served, "what was served");
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
