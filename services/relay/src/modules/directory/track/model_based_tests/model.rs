use std::collections::{BTreeMap, BTreeSet};

use quint_replay::{Value, action, boolean, map, nondet, set, tag, uint, var};

/// `Upstream`: an upstream subscription by its publisher and the model's
/// request number.
pub(super) type Upstream = (String, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Creation {
    Creating,
    Created,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Initiator {
    Subscriber,
    Publisher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SubscribePhase {
    Idle,
    Waiting,
    WaitEnded,
    Registering,
    Accepting,
    Subscribed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CreatorPhase {
    Resolving,
    Dispatching,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

pub(super) struct Step {
    pub(super) action: String,
    picks: Value,
    pub(super) state: State,
    pub(super) next_id: u64,
}

impl Step {
    pub(super) fn new(state: &Value) -> Self {
        let model = var(state, "st");
        Self {
            action: action(state).to_owned(),
            picks: state.clone(),
            state: State::new(model),
            next_id: uint(&model["nextId"]),
        }
    }

    fn pick(&self, name: &str) -> &Value {
        nondet(&self.picks, name)
            .unwrap_or_else(|| panic!("{} without a pick of {name}", self.action))
    }

    pub(super) fn subscriber(&self) -> String {
        string(self.pick("x"))
    }

    pub(super) fn publisher(&self) -> String {
        string(self.pick("p"))
    }

    /// The generation of the entry the picked creator creates.
    pub(super) fn creator(&self) -> u64 {
        uint(&self.pick("c")["gen"])
    }

    pub(super) fn task(&self) -> Upstream {
        let task = self.pick("t");
        (string(&task["pub"]), uint(&task["id"]))
    }

    pub(super) fn ended(&self) -> Upstream {
        upstream(self.pick("u"))
    }

    pub(super) fn accepted(&self) -> bool {
        boolean(self.pick("accepted"))
    }

    pub(super) fn forwarded(&self) -> bool {
        boolean(self.pick("forwarded"))
    }

    pub(super) fn picked(&self) -> String {
        ["x", "c", "p", "t", "u", "accepted", "forwarded"]
            .iter()
            .filter_map(|name| nondet(&self.picks, name).map(|value| format!(" {name}={value}")))
            .collect()
    }
}

impl State {
    fn new(model: &Value) -> Self {
        Self {
            entry: boolean(&model["track"]["live"]).then(|| Entry::new(model)),
            subscribes: map(&model["subs"])
                .map(|(name, sub)| (string(name), subscribe_phase(&sub["phase"])))
                .collect(),
            creators: set(&model["creators"])
                .iter()
                .map(|creator| (uint(&creator["gen"]), creator_phase(&creator["phase"])))
                .collect(),
            tasks: set(&model["tasks"])
                .iter()
                .map(|task| {
                    (
                        (string(&task["pub"]), uint(&task["id"])),
                        task_phase(&task["phase"]),
                    )
                })
                .collect(),
            connected: strings(&model["connected"]),
            cleaning_up: strings(&model["cleaningUp"]),
            announced: strings(&model["announced"]),
            joining: strings(&model["joining"]),
            publishing: strings(&model["publishing"]),
            alive: set(&model["alive"]).iter().map(upstream).collect(),
        }
    }
}

impl Entry {
    fn new(model: &Value) -> Self {
        let track = &model["track"];
        let generation = uint(&track["gen"]);
        let creation_of = |name: &str| {
            map(&model[name])
                .find(|(of, _)| uint(of) == generation)
                .map(|(_, creation)| creation_state(creation))
        };
        let reservations = &track["reservations"];
        Self {
            generation,
            creation: creation_of("creations").expect("every entry has a creation"),
            producers: set(&track["producers"])
                .iter()
                .map(|producer| {
                    let initiator = match tag(&producer["initiator"]) {
                        "BySubscriber" => Initiator::Subscriber,
                        "ByPublisher" => Initiator::Publisher,
                        other => panic!("unknown Initiator {other}"),
                    };
                    let end = match tag(&producer["end"]) {
                        "NoEnd" => ProducerEnd::NoEnd,
                        "Held" => ProducerEnd::Held,
                        "Draining" => ProducerEnd::Draining,
                        other => panic!("unknown ProducerEnd {other}"),
                    };
                    (upstream(producer), initiator, end)
                })
                .collect(),
            consumers: strings(&track["consumers"]),
            pending: count(&track["pending"]),
            pending_client: count(&track["pendingClient"]),
            overdue: set(&model["tasks"])
                .iter()
                .filter(|task| uint(&task["gen"]) == generation && boolean(&task["overdue"]))
                .count(),
            client_producer: creation_of("clientCreations").unwrap_or(Creation::Created),
            subscribing: strings(&track["subscribing"]),
            last_producer_end: boolean(&track["lastProducerEnd"]),
            client_reservations: count(&reservations["client"]),
            relay_reservations: count(&reservations["relay"]),
        }
    }
}

fn creation_state(creation: &Value) -> Creation {
    match tag(creation) {
        "Creating" => Creation::Creating,
        "Created" => Creation::Created,
        "Failed" => Creation::Failed,
        other => panic!("unknown Creation {other}"),
    }
}

fn subscribe_phase(phase: &Value) -> SubscribePhase {
    match tag(phase) {
        "Idle" => SubscribePhase::Idle,
        "Waiting" => SubscribePhase::Waiting,
        "WaitEnded" => SubscribePhase::WaitEnded,
        "Registering" => SubscribePhase::Registering,
        "Accepting" => SubscribePhase::Accepting,
        "Subscribed" => SubscribePhase::Subscribed,
        other => panic!("unknown SubPhase {other}"),
    }
}

fn creator_phase(phase: &Value) -> CreatorPhase {
    match tag(phase) {
        "Resolving" => CreatorPhase::Resolving,
        "Dispatching" => CreatorPhase::Dispatching,
        other => panic!("unknown CreatorPhase {other}"),
    }
}

fn task_phase(phase: &Value) -> TaskPhase {
    match tag(phase) {
        "Begin" => TaskPhase::Begin,
        "Subscribing" => TaskPhase::Subscribing,
        "Answered" => TaskPhase::Answered,
        "Ingesting" => TaskPhase::Ingesting,
        "Joined" => TaskPhase::Joined,
        other => panic!("unknown TaskPhase {other}"),
    }
}

fn upstream(value: &Value) -> Upstream {
    (string(&value["pub"]), uint(&value["request"]))
}

fn count(value: &Value) -> usize {
    usize::try_from(uint(value)).unwrap()
}

fn strings(value: &Value) -> BTreeSet<String> {
    set(value).iter().map(string).collect()
}

fn string(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}
