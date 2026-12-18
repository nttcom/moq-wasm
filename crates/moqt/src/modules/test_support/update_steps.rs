use std::sync::Mutex;

use tokio::task;

use super::task_steps::TaskSteps;

/// The SUBSCRIBE_UPDATE option a task computed from the subscription's
/// effective state, before it is recorded in `last_update`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UpdateOption {
    pub(crate) forward: bool,
    pub(crate) priority: u8,
    pub(crate) end_group: u64,
    pub(crate) start: u64,
}

/// The carried subscription option read by a migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UpdateCarried {
    pub(crate) present: bool,
    pub(crate) forward: bool,
    pub(crate) priority: u8,
    pub(crate) filter_end: u64,
    pub(crate) filter_start: u64,
}

/// Where the model-based test of
/// `docs/architecture/moqt/models/subscriber_forward_update.qnt` stops an
/// update task and the migration task: the code after a stop is the model
/// action `UpdateStep` names, up to the task's next stop or its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateStep {
    /// The option was computed from `last_update`, before it is recorded.
    Computed(UpdateOption),
    /// The option was recorded in `last_update`, before `read_carried`.
    Recorded,
    /// The carried option was updated; the mask names the connections
    /// snapshotted for the sends (generation 0 as bit 0, 1 as bit 1).
    Acquired { connections: u8 },
    /// One connection's SUBSCRIBE_UPDATE is about to be written.
    Send { generation: u64 },
    /// `migrate()` is about to wait for the carried write lock.
    MigrateWait,
    /// `migrate()` acquired the carried write lock.
    MigrateAcquire,
    /// `migrate()` read the carried subscriptions while holding the lock.
    MigrateRead { carried: UpdateCarried },
    /// `carry_subscription` subscribed the new connection; the lock is still
    /// held until `migrate()` moves to it.
    MigrateResubscribed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HoldMode {
    None,
    /// The original test stops only after computing an option.
    ComputedOnly,
    All,
}

/// Lets every task pass until `hold` or `hold_all`.
pub(crate) struct UpdateSteps {
    steps: TaskSteps<UpdateStep>,
    mode: Mutex<HoldMode>,
    send_preference: Mutex<Option<u64>>,
}

impl Default for UpdateSteps {
    fn default() -> Self {
        Self {
            steps: TaskSteps::default(),
            mode: Mutex::new(HoldMode::None),
            send_preference: Mutex::new(None),
        }
    }
}

impl UpdateSteps {
    pub(crate) fn hold(&self) {
        *self.mode.lock().unwrap() = HoldMode::ComputedOnly;
        self.steps.hold();
    }

    pub(crate) fn hold_all(&self) {
        *self.mode.lock().unwrap() = HoldMode::All;
        self.steps.hold();
    }

    pub(crate) async fn before(&self, step: UpdateStep) {
        let stops = match *self.mode.lock().unwrap() {
            HoldMode::None => false,
            HoldMode::ComputedOnly => matches!(step, UpdateStep::Computed(_)),
            HoldMode::All => true,
        };
        if stops {
            self.steps.before(step).await;
        }
    }

    pub(crate) fn held(&self) -> Vec<(task::Id, UpdateStep)> {
        self.steps.held()
    }

    pub(crate) fn release(&self, task: task::Id) {
        self.steps.release(task);
    }

    /// Makes the connection of `generation` the first written in the next
    /// update's snapshot.
    pub(crate) fn prefer_send(&self, generation: Option<u64>) {
        *self.send_preference.lock().unwrap() = generation;
    }

    pub(crate) fn take_send_preference(&self) -> Option<u64> {
        self.send_preference.lock().unwrap().take()
    }
}
