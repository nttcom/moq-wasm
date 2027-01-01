use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use futures::FutureExt;
use quint_replay::{Step, by_index, replay_all};
use serde::Deserialize;
use tokio::task;
use tracing::Span;

use super::*;
use crate::{
    Session, SessionEvent, TrackName, TrackNamespace,
    modules::{
        moqt::{
            control_plane::options::SubscribeUpdateOption,
            domains::{
                connection::{Lineage, LogicalRequestId, ServedRequest},
                session::Follow,
                session_context::SessionContext,
                session_events,
            },
            version::Version,
        },
        test_support::{
            in_memory_connection, next_event, open_subgroup,
            scripted_endpoint::ScriptedEndpoint,
            send_payload, settle,
            update_steps::{UpdateCarried, UpdateOption, UpdateStep},
            within,
        },
    },
    object::{ContentExists, Location},
    subscribe::{FilterType, SubscribeHandler, SubscribeOption, SubscribeUpdateHandler},
};

const URL: &str = "moqt://localhost";
const HOLD: LogicalRequestId = LogicalRequestId::new(u64::MAX - 1);
const CALLERS: usize = 2;
const INITIAL_OPTION: Opt = Opt {
    forward: true,
    priority: 0,
    start: 0,
    end_group_plus_one: 0,
};
const INITIAL_CARRIED: Carried = Carried {
    present: true,
    forward: true,
    priority: 0,
    filter_end: 0,
    filter_start: 0,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Opt {
    forward: bool,
    priority: u8,
    start: u64,
    #[serde(rename = "endGroup")]
    end_group_plus_one: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    forward: bool,
    priority: u8,
    #[serde(rename = "endGroup")]
    end_group_plus_one: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Carried {
    present: bool,
    forward: bool,
    priority: u8,
    filter_end: u64,
    filter_start: u64,
}

impl Opt {
    fn config(self) -> Config {
        Config {
            forward: self.forward,
            priority: self.priority,
            end_group_plus_one: self.end_group_plus_one,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Last {
    NoUpdate,
    #[serde(rename = "LastUpdate")]
    Updated(Opt),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Stage {
    NeedCarried,
    Sending(BTreeSet<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Patch {
    #[serde(rename = "RForward")]
    Forward(bool),
    #[serde(rename = "RPriority")]
    Priority(u8),
    #[serde(rename = "REndGroup")]
    EndGroup(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Slot {
    #[serde(rename = "SIdle")]
    Idle,
    #[serde(rename = "SWaiting")]
    Waiting(Patch),
    #[serde(rename = "SComputed")]
    Computed(Opt),
    #[serde(rename = "SWriter")]
    Writer { opt: Opt, stage: Stage },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Migration {
    #[serde(rename = "MIdle")]
    Idle,
    #[serde(rename = "MWaiting")]
    Waiting,
    #[serde(rename = "MHolding")]
    Holding,
    #[serde(rename = "MRead")]
    Read,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observed {
    last_update: Last,
    #[serde(deserialize_with = "by_index")]
    slots: [Slot; CALLERS],
    updates_started: u64,
    migration: Migration,
    carried_snapshot: Carried,
    conns: BTreeSet<String>,
    conn_config: BTreeMap<String, Config>,
    conn_carried_start: BTreeMap<String, u64>,
    wire_log: BTreeMap<String, Vec<Opt>>,
    carried: Carried,
    subscription_ended: bool,
}

struct Active {
    id: task::Id,
    handle: task::JoinHandle<()>,
    caller: usize,
    request: Patch,
    option: Option<Opt>,
    snapshot: BTreeSet<String>,
    sent: BTreeSet<String>,
}

enum CarriedView {
    Present(Carried),
    Missing,
    Unavailable,
}

struct Driver {
    session: Arc<Session>,
    endpoint: Arc<ScriptedEndpoint>,
    server_a: Session,
    server_b: Option<Session>,
    served_b: Option<Subscription>,
    subscription: Subscription,
    active: [Option<Active>; CALLERS],
    updates_started: u64,
    tracked_last: Last,
    carried_snapshot: Carried,
    last_carried: Carried,
    configs: BTreeMap<String, Config>,
    wire_logs: BTreeMap<String, Vec<Opt>>,
    pending_b_subscribe: Option<SubscribeHandler>,
    b_start: Option<u64>,
    b_carried: bool,
}

fn generation(conn: &str) -> u64 {
    match conn {
        "a" => 0,
        "b" => 1,
        other => panic!("unknown connection {other}"),
    }
}

fn conn_name(generation: u64) -> String {
    match generation {
        0 => "a".to_string(),
        1 => "b".to_string(),
        other => panic!("unknown connection generation {other}"),
    }
}

fn opt_from_update_option(option: UpdateOption) -> Opt {
    Opt {
        forward: option.forward,
        priority: option.priority,
        start: option.start,
        end_group_plus_one: option.end_group_plus_one,
    }
}

fn opt_from_code(option: &SubscribeUpdateOption) -> Opt {
    Opt {
        forward: option.forward,
        priority: option.subscriber_priority,
        start: option.start_location.group_id,
        end_group_plus_one: option.end_group_plus_one,
    }
}

fn config_from_filter(forward: bool, priority: u8, filter: FilterType) -> Config {
    Config {
        forward,
        priority,
        end_group_plus_one: filter.end_group_plus_one(),
    }
}

fn carried_from_option(option: &SubscribeOption, present: bool) -> Carried {
    Carried {
        present,
        forward: option.forward,
        priority: option.subscriber_priority,
        filter_end: option.filter_type.end_group_plus_one(),
        filter_start: match option.filter_type {
            FilterType::AbsoluteStart { location } | FilterType::AbsoluteRange { location, .. } => {
                location.group_id
            }
            FilterType::LargestObject | FilterType::NextGroupStart => 0,
        },
    }
}

fn carried_from_update(carried: UpdateCarried) -> Carried {
    Carried {
        present: carried.present,
        forward: carried.forward,
        priority: carried.priority,
        filter_end: carried.filter_end,
        filter_start: carried.filter_start,
    }
}

fn mask_conns(mask: u8) -> BTreeSet<String> {
    let mut conns = BTreeSet::new();
    for generation in 0..2u64 {
        if mask & (1 << generation) != 0 {
            conns.insert(conn_name(generation));
        }
    }
    conns
}

fn wire_option_from_handler(handler: &SubscribeUpdateHandler) -> Opt {
    let filter = handler
        .filter()
        .expect("a draft-14 update states its range");
    Opt {
        forward: handler.forward(),
        priority: handler.subscriber_priority(),
        start: filter.start_location(None).unwrap().group_id,
        end_group_plus_one: filter.end_group_plus_one(),
    }
}

impl quint_replay::Driver for Driver {
    type State = Observed;

    async fn new(_index: usize, _steps: &[Step<Observed>]) -> Self {
        let endpoint = Arc::new(ScriptedEndpoint::default());
        let (to_router, connection_events) = session_events::channel();
        let (connection, control_receiver, server_a) = in_memory_connection(
            Version::Draft14,
            |source| source,
            Lineage::first(true),
            to_router,
        )
        .await;
        let (event_sender, event_receiver) = session_events::channel();
        let session = Arc::new(Session::new(
            control_receiver,
            SessionContext::new(connection, event_sender, true),
            event_receiver,
            Some(Follow {
                reconnect: endpoint.clone(),
                url: URL.to_string(),
                connection_events,
            }),
            None,
            Span::current(),
        ));
        session.context().update_steps.hold_all();
        let first_connection = session.context().connection();
        first_connection.serve(HOLD, ServedRequest::Subscribe);
        let option = SubscribeOption {
            subscriber_priority: 0,
            forward: true,
            filter_type: FilterType::LargestObject,
            ..SubscribeOption::default()
        };
        let track_namespace = TrackNamespace::from(["ns"]);
        let track_name = TrackName::from("track");
        let mut subscriber = session.subscriber();
        let subscribe_option = option.clone();
        let call = tokio::spawn(async move {
            subscriber
                .subscribe(track_namespace, track_name, subscribe_option)
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&server_a).await else {
            panic!("expected the initial SUBSCRIBE");
        };
        let initial_config = config_from_filter(
            handler.forward,
            handler.subscriber_priority,
            handler.filter_type,
        );
        let alias = within(handler.ok(Duration::ZERO, ContentExists::False))
            .await
            .unwrap();
        let served = handler.into_subscription(alias);
        let subscription = within(call).await.unwrap().unwrap();
        let factory = server_a.publisher().create_stream(&served);
        let mut subgroup = open_subgroup(&factory, 0).await;
        send_payload(&mut subgroup, b"group-0").await;
        subgroup.sender.close().await.unwrap();
        drop(subgroup);
        let logical_id = subscription.logical_id();
        let wire = first_connection
            .wire_request_id(logical_id)
            .expect("the first connection carries the subscription");
        for _ in 0..10_000 {
            let progressed = first_connection
                .receiver_progress(wire)
                .await
                .is_some_and(|(newest, _)| newest == Some(0));
            if progressed {
                break;
            }
            tokio::task::yield_now().await;
        }
        let carried = session
            .context()
            .read_carried()
            .await
            .expect("the session carries its requests")
            .update(|carried| {
                carried
                    .subscriptions
                    .get(&logical_id)
                    .map(|subscription| carried_from_option(&subscription.option, true))
            })
            .unwrap_or(INITIAL_CARRIED);
        let mut configs = BTreeMap::new();
        configs.insert("a".to_string(), initial_config);
        configs.insert("b".to_string(), INITIAL_OPTION.config());
        let mut wire_logs = BTreeMap::new();
        wire_logs.insert("a".to_string(), Vec::new());
        wire_logs.insert("b".to_string(), Vec::new());
        Self {
            session,
            endpoint,
            server_a,
            server_b: None,
            served_b: None,
            subscription,
            active: std::array::from_fn(|_| None),
            updates_started: 0,
            tracked_last: Last::NoUpdate,
            carried_snapshot: carried,
            last_carried: carried,
            configs,
            wire_logs,
            pending_b_subscribe: None,
            b_start: None,
            b_carried: false,
        }
    }

    async fn step(&mut self, _before: &Observed, step: &Step<Observed>) {
        match step.action.as_str() {
            "computeForward" | "computePriority" | "computeEndGroup" => {
                self.compute(step).await;
            }
            "setLastUpdate" => self.set_last_update(step).await,
            "acquireCarried" => self.acquire_carried(step).await,
            "sendOne" => self.send_one(step).await,
            "migrateBegin" => self.migrate_begin().await,
            "migrateAcquire" => self.migrate_acquire().await,
            "migrateRead" => self.migrate_read().await,
            "migrateResubscribe" => self.migrate_resubscribe().await,
            "migrateFinish" => self.migrate_finish().await,
            "unsubscribe" => {
                within(self.session.subscriber().unsubscribe(&self.subscription))
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
                self.pump_servers();
            }
            other => panic!("unknown action {other}"),
        }
        self.settle(&step.state).await;
    }

    async fn check(&mut self, model: &Observed) {
        assert_eq!(self.observed(), *model, "the code against the model");
        if let Ok(recorded) = self.subscription.last_update().try_lock() {
            let recorded = recorded.as_ref().map_or(Last::NoUpdate, |recorded| {
                Last::Updated(opt_from_code(recorded))
            });
            assert_eq!(recorded, model.last_update, "the recorded last update");
        }
    }
}

impl Driver {
    fn pump_servers(&mut self) {
        let mut events = Vec::new();
        while let Some(result) = self.server_a.receive_event().now_or_never() {
            events.push(("a".to_string(), result));
        }
        if let Some(server_b) = &self.server_b {
            while let Some(result) = server_b.receive_event().now_or_never() {
                events.push(("b".to_string(), result));
            }
        }
        for (conn, event) in events {
            match event.unwrap() {
                SessionEvent::SubscribeUpdate(handler) => {
                    let option = wire_option_from_handler(&handler);
                    self.wire_logs
                        .get_mut(&conn)
                        .expect("the model has this connection")
                        .push(option);
                    self.configs.insert(conn, option.config());
                }
                SessionEvent::Unsubscribe(_) => {}
                SessionEvent::Subscribe(handler) if conn == "b" => {
                    assert!(
                        self.pending_b_subscribe.replace(handler).is_none(),
                        "one resubscribe at a time"
                    );
                }
                SessionEvent::Disconnected() => {}
                other => panic!("unexpected peer event {other:?} on {conn}"),
            }
        }
    }

    fn step_of(&self, id: task::Id) -> Option<UpdateStep> {
        self.session
            .context()
            .update_steps
            .held()
            .into_iter()
            .find_map(|(task, step)| (task == Some(id)).then_some(step))
    }

    fn migration_held(&self) -> Option<(Option<task::Id>, UpdateStep)> {
        self.session
            .context()
            .update_steps
            .held()
            .into_iter()
            .find(|(_, step)| {
                matches!(
                    step,
                    UpdateStep::MigrateWait
                        | UpdateStep::MigrateAcquire
                        | UpdateStep::MigrateRead { .. }
                        | UpdateStep::MigrateResubscribed
                )
            })
    }

    fn expect_migration_held(&self, matches: impl Fn(UpdateStep) -> bool) -> task::Id {
        let Some((task, step)) = self.migration_held() else {
            panic!("no migration task is held");
        };
        assert!(matches(step), "the migration is held at {step:?}");
        task.expect("the migration task runs in a spawned task")
    }

    async fn wait_held(
        &mut self,
        id: task::Id,
        matches: impl Fn(UpdateStep) -> bool,
    ) -> UpdateStep {
        for _ in 0..10_000 {
            self.pump_servers();
            if let Some(step) = self.step_of(id)
                && matches(step)
            {
                return step;
            }
            tokio::task::yield_now().await;
        }
        panic!("the task did not reach its step");
    }

    async fn finish_active(&mut self, caller: usize) {
        let active = self.active[caller].take().expect("an active update");
        let handle = active.handle;
        for _ in 0..10_000 {
            self.pump_servers();
            if handle.is_finished() {
                within(handle).await.unwrap();
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the update task did not finish");
    }

    fn read_carried_view(&self) -> CarriedView {
        let Some(carried) = &self.session.context().carried else {
            return CarriedView::Unavailable;
        };
        let Ok(guard) = carried.try_read() else {
            return CarriedView::Unavailable;
        };
        let requests = guard.lock().unwrap();
        let logical_id = self.subscription.logical_id();
        match requests.subscriptions.get(&logical_id) {
            Some(subscription) => {
                CarriedView::Present(carried_from_option(&subscription.option, true))
            }
            None => CarriedView::Missing,
        }
    }

    fn observed_carried(&mut self) -> Carried {
        match self.read_carried_view() {
            CarriedView::Present(carried) => {
                self.last_carried = carried;
                carried
            }
            CarriedView::Missing => Carried {
                present: false,
                ..self.last_carried
            },
            CarriedView::Unavailable => self.last_carried,
        }
    }

    fn observed_last_update(&self) -> Last {
        match self.subscription.last_update().try_lock() {
            Ok(recorded) => match recorded.as_ref() {
                Some(option) => Last::Updated(opt_from_code(option)),
                None => Last::NoUpdate,
            },
            Err(_) => self.tracked_last,
        }
    }

    fn observed_slots(&self) -> [Slot; CALLERS] {
        let mut slots: [Slot; CALLERS] = std::array::from_fn(|_| Slot::Idle);
        for caller in 0..CALLERS {
            let Some(active) = &self.active[caller] else {
                continue;
            };
            let held = self.step_of(active.id);
            let slot = match held {
                Some(UpdateStep::Computed(computed)) => {
                    Slot::Computed(opt_from_update_option(computed))
                }
                Some(UpdateStep::Recorded) => Slot::Writer {
                    opt: active.option.expect("the update option was computed"),
                    stage: Stage::NeedCarried,
                },
                Some(UpdateStep::Acquired { connections }) => Slot::Writer {
                    opt: active.option.expect("the update option was computed"),
                    stage: Stage::Sending(mask_conns(connections)),
                },
                Some(UpdateStep::Send { .. }) => {
                    let remaining = active.snapshot.difference(&active.sent).cloned().collect();
                    Slot::Writer {
                        opt: active.option.expect("the update option was computed"),
                        stage: Stage::Sending(remaining),
                    }
                }
                None if active.handle.is_finished() => Slot::Idle,
                None => {
                    assert!(
                        active.option.is_none(),
                        "a parked update has not computed its option"
                    );
                    Slot::Waiting(active.request)
                }
                Some(other) => panic!("the update task is held at {other:?}"),
            };
            slots[active.caller] = slot;
        }
        if slots.iter().any(|slot| matches!(slot, Slot::Waiting(_))) {
            assert!(
                self.subscription.last_update().try_lock().is_err(),
                "a parked update waits while another update holds last_update"
            );
        }
        slots
    }

    fn observed_migration(&self) -> Migration {
        match self.migration_held().map(|(_, step)| step) {
            None => Migration::Idle,
            Some(UpdateStep::MigrateWait) => Migration::Waiting,
            Some(UpdateStep::MigrateAcquire) => Migration::Holding,
            Some(UpdateStep::MigrateRead { .. } | UpdateStep::MigrateResubscribed) => {
                Migration::Read
            }
            Some(other) => panic!("not a migration step: {other:?}"),
        }
    }

    fn observed_conn_carried_start(&self) -> BTreeMap<String, u64> {
        let mut starts = BTreeMap::new();
        starts.insert("a".to_string(), 0);
        let logical_id = self.subscription.logical_id();
        let live_b = self
            .session
            .context()
            .live_connections()
            .into_iter()
            .find(|connection| connection.generation == 1);
        let b = match live_b {
            Some(connection) => connection
                .carried_start(logical_id)
                .flatten()
                .map(|location| location.group_id)
                .unwrap_or(u64::MAX),
            None => self.b_start.unwrap_or(1),
        };
        starts.insert("b".to_string(), b);
        starts
    }

    fn observed_subscription_ended(&self) -> bool {
        let logical_id = self.subscription.logical_id();
        let connections = self.session.context().live_connections();
        let mut any = false;
        let mut all = true;
        for connection in connections {
            if let Some(wire) = connection.wire_request_id(logical_id) {
                any = true;
                all &= connection.subscription_ended(wire);
            }
        }
        any && all
    }

    fn observed(&mut self) -> Observed {
        let carried = self.observed_carried();
        let mut conns = BTreeSet::new();
        conns.insert("a".to_string());
        if self.b_carried {
            conns.insert("b".to_string());
        }
        Observed {
            last_update: self.observed_last_update(),
            slots: self.observed_slots(),
            updates_started: self.updates_started,
            migration: self.observed_migration(),
            carried_snapshot: self.carried_snapshot,
            conns,
            conn_config: self.configs.clone(),
            conn_carried_start: self.observed_conn_carried_start(),
            wire_log: self.wire_logs.clone(),
            carried,
            subscription_ended: self.observed_subscription_ended(),
        }
    }

    async fn compute(&mut self, step: &Step<Observed>) {
        let caller: usize = step.pick("c");
        assert!(self.active[caller].is_none(), "the caller is idle");
        let session = self.session.clone();
        let subscription = self.subscription.clone();
        let (handle, request) = match step.action.as_str() {
            "computeForward" => {
                let forward = step.pick("fwd");
                let handle = tokio::spawn(async move {
                    session
                        .subscriber()
                        .update_forward(&subscription, forward)
                        .await
                        .unwrap();
                });
                (handle, Patch::Forward(forward))
            }
            "computePriority" => {
                let priority = step.pick("p");
                let handle = tokio::spawn(async move {
                    session
                        .subscriber()
                        .update_priority(&subscription, priority)
                        .await
                        .unwrap();
                });
                (handle, Patch::Priority(priority))
            }
            "computeEndGroup" => {
                let group = step.pick("g");
                let handle = tokio::spawn(async move {
                    session
                        .subscriber()
                        .end_before_group(&subscription, group)
                        .await
                        .unwrap();
                });
                (handle, Patch::EndGroup(group))
            }
            other => panic!("unknown compute action {other}"),
        };
        let id = handle.id();
        self.active[caller] = Some(Active {
            id,
            handle,
            caller,
            request,
            option: None,
            snapshot: BTreeSet::new(),
            sent: BTreeSet::new(),
        });
        self.updates_started += 1;
        match &step.state.slots[caller] {
            Slot::Waiting(patch) => {
                assert_eq!(*patch, request, "the parked caller keeps its patch");
                // The paused clock advances only once every task is idle, so
                // the call has run as far as it can.
                settle().await;
                self.pump_servers();
                assert!(
                    self.step_of(id).is_none(),
                    "the parked call waits at last_update"
                );
                assert!(
                    !self.active[caller]
                        .as_ref()
                        .expect("an active update")
                        .handle
                        .is_finished(),
                    "the parked call has not finished"
                );
            }
            Slot::Computed(_) => {
                let UpdateStep::Computed(option) = self
                    .wait_held(id, |step| matches!(step, UpdateStep::Computed(_)))
                    .await
                else {
                    unreachable!("wait_held returned the requested step");
                };
                self.active[caller].as_mut().unwrap().option = Some(opt_from_update_option(option));
            }
            other => panic!("compute produced {other:?} for caller {caller}"),
        }
    }

    async fn settle(&mut self, model: &Observed) {
        for caller in 0..CALLERS {
            if !matches!(model.slots[caller], Slot::Computed(_)) {
                continue;
            }
            let Some(active) = self.active[caller].as_ref() else {
                continue;
            };
            if active.option.is_some() {
                continue;
            }
            let id = active.id;
            let UpdateStep::Computed(option) = self
                .wait_held(id, |step| matches!(step, UpdateStep::Computed(_)))
                .await
            else {
                unreachable!("wait_held returned the requested step");
            };
            self.active[caller].as_mut().unwrap().option = Some(opt_from_update_option(option));
        }
    }

    async fn set_last_update(&mut self, step: &Step<Observed>) {
        let caller = step.pick::<usize>("c");
        let id = self.active[caller].as_ref().expect("an active update").id;
        if self.active[caller].as_ref().unwrap().option.is_none() {
            let UpdateStep::Computed(option) = self
                .wait_held(id, |step| matches!(step, UpdateStep::Computed(_)))
                .await
            else {
                unreachable!("wait_held returned the requested step");
            };
            self.active[caller].as_mut().unwrap().option = Some(opt_from_update_option(option));
        }
        let option = self.active[caller]
            .as_ref()
            .unwrap()
            .option
            .expect("the update option was computed");
        self.session.context().update_steps.release(id);
        self.wait_held(id, |step| step == UpdateStep::Recorded)
            .await;
        self.tracked_last = Last::Updated(option);
    }

    async fn acquire_carried(&mut self, step: &Step<Observed>) {
        let caller = step.pick::<usize>("c");
        let id = self.active[caller].as_ref().expect("an active update").id;
        let sends = matches!(
            step.state.slots[caller],
            Slot::Writer {
                stage: Stage::Sending(ref remaining),
                ..
            } if !remaining.is_empty()
        );
        self.session.context().update_steps.release(id);
        let step = self
            .wait_held(id, |step| matches!(step, UpdateStep::Acquired { .. }))
            .await;
        let UpdateStep::Acquired { connections } = step else {
            unreachable!("wait_held returned the requested step");
        };
        let snapshot = mask_conns(connections);
        self.active[caller].as_mut().unwrap().snapshot = snapshot;
        if !sends {
            self.session.context().update_steps.release(id);
            self.finish_active(caller).await;
        }
    }

    async fn send_one(&mut self, step: &Step<Observed>) {
        let caller = step.pick::<usize>("c");
        let conn = step.pick::<String>("conn");
        let expected_generation = generation(&conn);
        let id = self.active[caller].as_ref().expect("an active update").id;
        let held = self.step_of(id);
        match held {
            Some(UpdateStep::Acquired { .. }) => {
                self.session.context().update_steps.release(id);
                let UpdateStep::Send { generation } = self
                    .wait_held(id, |step| matches!(step, UpdateStep::Send { .. }))
                    .await
                else {
                    unreachable!("wait_held returned the requested step");
                };
                assert_eq!(
                    generation, expected_generation,
                    "the update writes the connection the model names first"
                );
            }
            Some(UpdateStep::Send { generation }) => {
                assert_eq!(
                    generation, expected_generation,
                    "the update writes the connection the model names next"
                );
            }
            other => panic!("the update is held at {other:?} before its send"),
        }
        let before = self.wire_logs[&conn].len();
        self.active[caller]
            .as_mut()
            .unwrap()
            .sent
            .insert(conn.clone());
        self.session.context().update_steps.release(id);
        for _ in 0..10_000 {
            tokio::task::yield_now().await;
            self.pump_servers();
            let received = self.wire_logs[&conn].len() > before;
            let settled = match self.step_of(id) {
                Some(UpdateStep::Send { .. }) => true,
                None => self.active[caller]
                    .as_ref()
                    .is_some_and(|active| active.handle.is_finished()),
                Some(_) => false,
            };
            if received && settled {
                break;
            }
        }
        assert!(
            self.wire_logs[&conn].len() > before,
            "the peer received the update on {conn}"
        );
        if self.step_of(id).is_none()
            && self.active[caller]
                .as_ref()
                .is_some_and(|active| active.handle.is_finished())
        {
            self.finish_active(caller).await;
        }
    }

    async fn migrate_begin(&mut self) {
        within(self.server_a.go_away(URL.to_string()))
            .await
            .unwrap();
        let attempt = self.endpoint.attempt().await;
        let (connection, control_receiver, server_b) = in_memory_connection(
            Version::Draft14,
            |source| source,
            attempt.lineage,
            attempt.to_router,
        )
        .await;
        assert!(
            attempt
                .answer
                .send(Ok((connection, control_receiver)))
                .is_ok()
        );
        self.server_b = Some(server_b);
        for _ in 0..10_000 {
            self.pump_servers();
            if self.migration_held().is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        self.expect_migration_held(|step| step == UpdateStep::MigrateWait);
    }

    async fn migrate_acquire(&mut self) {
        let id = self.expect_migration_held(|step| step == UpdateStep::MigrateWait);
        self.session.context().update_steps.release(id);
        for _ in 0..10_000 {
            self.pump_servers();
            if self
                .migration_held()
                .is_some_and(|(_, step)| step == UpdateStep::MigrateAcquire)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the migration did not acquire the carried lock");
    }

    async fn migrate_read(&mut self) {
        let id = self.expect_migration_held(|step| step == UpdateStep::MigrateAcquire);
        self.session.context().update_steps.release(id);
        for _ in 0..10_000 {
            self.pump_servers();
            if let Some((_, UpdateStep::MigrateRead { carried })) = self.migration_held() {
                self.carried_snapshot = carried_from_update(carried);
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the migration did not read the carried subscriptions");
    }

    async fn migrate_resubscribe(&mut self) {
        let id = self.expect_migration_held(|step| matches!(step, UpdateStep::MigrateRead { .. }));
        self.session.context().update_steps.release(id);
        let mut handler = None;
        for _ in 0..10_000 {
            tokio::task::yield_now().await;
            self.pump_servers();
            if let Some(subscribe) = self.pending_b_subscribe.take() {
                handler = Some(subscribe);
                break;
            }
        }
        let handler = handler.expect("the new connection received the carried SUBSCRIBE");
        let config = config_from_filter(
            handler.forward,
            handler.subscriber_priority,
            handler.filter_type,
        );
        self.configs.insert("b".to_string(), config);
        let largest = Location {
            group_id: 0,
            object_id: 0,
        };
        let start = handler
            .filter_type
            .start_location(Some(largest))
            .map(|location| location.group_id)
            .unwrap_or(u64::MAX);
        self.b_start = Some(start);
        let alias = within(handler.ok(Duration::ZERO, ContentExists::True { location: largest }))
            .await
            .unwrap();
        self.served_b = Some(handler.into_subscription(alias));
        for _ in 0..10_000 {
            tokio::task::yield_now().await;
            self.pump_servers();
            if self
                .migration_held()
                .is_some_and(|(_, step)| step == UpdateStep::MigrateResubscribed)
            {
                self.b_carried = true;
                return;
            }
        }
        panic!("the migration did not subscribe the new connection");
    }

    async fn migrate_finish(&mut self) {
        let id = self.expect_migration_held(|step| step == UpdateStep::MigrateResubscribed);
        self.session.context().update_steps.release(id);
        for _ in 0..10_000 {
            tokio::task::yield_now().await;
            self.pump_servers();
            if self.migration_held().is_none()
                && self.session.context().connection().generation == 1
            {
                return;
            }
        }
        panic!("the migration did not finish");
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
