use std::collections::{BTreeMap, BTreeSet};

use quint_replay::negative_as_none;
use serde::Deserialize;

/// `Upstream`: an upstream subscription by its publisher and the model's
/// request number.
pub(super) type Upstream = (String, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Creation {
    Creating,
    Created,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Initiator {
    #[serde(rename = "BySubscriber")]
    Subscriber,
    #[serde(rename = "ByPublisher")]
    Publisher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum ProducerEnd {
    NoEnd,
    Held,
    Draining,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) generation: u64,
    pub(super) creation: Creation,
    pub(super) producers: BTreeSet<(Upstream, Initiator, ProducerEnd)>,
    pub(super) consumers: BTreeSet<String>,
    pub(super) pending: usize,
    pub(super) pending_client: usize,
    pub(super) overdue: usize,
    /// `PublisherSearch::client_producer`; `Created` while nothing ever waited on it.
    pub(super) client_producer: Creation,
    pub(super) subscribing: BTreeSet<String>,
    pub(super) last_producer_end: bool,
    pub(super) client_reservations: usize,
    pub(super) relay_reservations: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum SubscribePhase {
    Idle,
    Waiting,
    WaitEnded,
    Registering,
    Accepting,
    Subscribed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum CreatorPhase {
    Resolving,
    Dispatching,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum TaskPhase {
    Begin,
    Subscribing,
    Answered,
    Ingesting,
    Joined,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct State {
    pub(super) entry: Option<Entry>,
    pub(super) subscribes: BTreeMap<String, SubscribePhase>,
    /// By the generation of the entry each creates.
    pub(super) creators: BTreeMap<u64, CreatorPhase>,
    /// By the publisher and the model's task id, which numbers the
    /// subscription the task gets too.
    pub(super) tasks: BTreeMap<Upstream, TaskPhase>,
    pub(super) connected: BTreeSet<String>,
    pub(super) cleaning_up: BTreeSet<String>,
    pub(super) announced: BTreeSet<String>,
    pub(super) joining: BTreeSet<String>,
    pub(super) publishing: BTreeSet<String>,
    pub(super) alive: BTreeSet<Upstream>,
}

/// The model's variable `st`.
#[derive(Debug, Deserialize)]
#[serde(from = "Record")]
pub(super) struct Model {
    pub(super) state: State,
    pub(super) next_id: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    track: Track,
    subs: BTreeMap<String, Sub>,
    creators: Vec<Creator>,
    tasks: Vec<Task>,
    creations: BTreeMap<u64, Creation>,
    client_creations: BTreeMap<u64, Creation>,
    connected: BTreeSet<String>,
    cleaning_up: BTreeSet<String>,
    announced: BTreeSet<String>,
    joining: BTreeSet<String>,
    publishing: BTreeSet<String>,
    alive: Vec<Request>,
    next_id: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Track {
    live: bool,
    /// The model's `-1` while the track is not live.
    #[serde(rename = "gen", deserialize_with = "negative_as_none")]
    generation: Option<u64>,
    producers: Vec<Producer>,
    consumers: BTreeSet<String>,
    pending: usize,
    pending_client: usize,
    subscribing: BTreeSet<String>,
    last_producer_end: bool,
    reservations: Reservations,
}

#[derive(Deserialize)]
struct Reservations {
    client: usize,
    relay: usize,
}

#[derive(Deserialize)]
struct Producer {
    #[serde(rename = "pub")]
    publisher: String,
    request: u64,
    initiator: Initiator,
    end: ProducerEnd,
}

/// An upstream subscription as the model records it.
#[derive(Deserialize)]
pub(super) struct Request {
    #[serde(rename = "pub")]
    publisher: String,
    request: u64,
}

impl Request {
    pub(super) fn upstream(self) -> Upstream {
        (self.publisher, self.request)
    }
}

#[derive(Deserialize)]
struct Sub {
    phase: SubscribePhase,
}

#[derive(Deserialize)]
pub(super) struct Creator {
    #[serde(rename = "gen")]
    pub(super) generation: u64,
    phase: CreatorPhase,
}

#[derive(Deserialize)]
pub(super) struct Task {
    #[serde(rename = "pub")]
    publisher: String,
    id: u64,
    #[serde(rename = "gen")]
    generation: u64,
    overdue: bool,
    phase: TaskPhase,
}

impl Task {
    pub(super) fn upstream(&self) -> Upstream {
        (self.publisher.clone(), self.id)
    }
}

impl From<Record> for Model {
    fn from(record: Record) -> Self {
        let track = record.track;
        let live = track
            .live
            .then(|| track.generation.expect("a live track has a generation"));
        let entry = live.map(|generation| Entry {
            generation,
            creation: *record
                .creations
                .get(&generation)
                .expect("every entry has a creation"),
            producers: track
                .producers
                .into_iter()
                .map(|producer| {
                    let upstream = (producer.publisher, producer.request);
                    (upstream, producer.initiator, producer.end)
                })
                .collect(),
            consumers: track.consumers,
            pending: track.pending,
            pending_client: track.pending_client,
            overdue: record
                .tasks
                .iter()
                .filter(|task| task.generation == generation && task.overdue)
                .count(),
            client_producer: record
                .client_creations
                .get(&generation)
                .copied()
                .unwrap_or(Creation::Created),
            subscribing: track.subscribing,
            last_producer_end: track.last_producer_end,
            client_reservations: track.reservations.client,
            relay_reservations: track.reservations.relay,
        });
        let state = State {
            entry,
            subscribes: record
                .subs
                .into_iter()
                .map(|(name, sub)| (name, sub.phase))
                .collect(),
            creators: record
                .creators
                .into_iter()
                .map(|creator| (creator.generation, creator.phase))
                .collect(),
            tasks: record
                .tasks
                .into_iter()
                .map(|task| (task.upstream(), task.phase))
                .collect(),
            connected: record.connected,
            cleaning_up: record.cleaning_up,
            announced: record.announced,
            joining: record.joining,
            publishing: record.publishing,
            alive: record.alive.into_iter().map(Request::upstream).collect(),
        };
        Self {
            state,
            next_id: record.next_id,
        }
    }
}
