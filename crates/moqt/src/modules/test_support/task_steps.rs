use std::{fmt::Debug, sync::Mutex};

use tokio::{sync::oneshot, task};

struct HeldStep<S> {
    task: Option<task::Id>,
    step: S,
    release_sender: oneshot::Sender<()>,
}

/// Where a model-based test stops tasks: the code after a stop is the model
/// action the step `S` names, up to the task's next stop or its end. Without
/// the stops, two tasks on the test's one thread interleave only where an
/// await suspends. Lets every task pass until `hold`.
pub(crate) struct TaskSteps<S> {
    held: Mutex<Option<Vec<HeldStep<S>>>>,
}

impl<S> Default for TaskSteps<S> {
    fn default() -> Self {
        Self {
            held: Mutex::new(None),
        }
    }
}

impl<S: Copy + Debug + PartialEq> TaskSteps<S> {
    pub(crate) fn hold(&self) {
        *self.held.lock().unwrap() = Some(Vec::new());
    }

    /// Releases every held task and lets the later ones pass.
    pub(crate) fn pass(&self) {
        *self.held.lock().unwrap() = None;
    }

    pub(crate) async fn before(&self, step: S) {
        let released_receiver = {
            let mut held = self.held.lock().unwrap();
            let Some(held) = held.as_mut() else {
                return;
            };
            let (release_sender, released_receiver) = oneshot::channel();
            held.push(HeldStep {
                task: task::try_id(),
                step,
                release_sender,
            });
            released_receiver
        };
        let _ = released_receiver.await;
    }

    /// The held tasks, in the order they reached their step.
    pub(crate) fn held(&self) -> Vec<(Option<task::Id>, S)> {
        let held = self.held.lock().unwrap();
        held.iter()
            .flatten()
            .map(|held| (held.task, held.step))
            .collect()
    }

    /// The held tasks whose waiting future is still alive, in the order they
    /// reached their step. A task dropped while held is not one.
    pub(crate) fn held_live(&self) -> Vec<(Option<task::Id>, S)> {
        let held = self.held.lock().unwrap();
        held.iter()
            .flatten()
            .filter(|held| !held.release_sender.is_closed())
            .map(|held| (held.task, held.step))
            .collect()
    }

    pub(crate) fn release(&self, task: task::Id) {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|held| held.task == Some(task))
            .expect("the task waits at a step");
        let _ = held.remove(index).release_sender.send(());
    }

    /// Releases the first task waiting at a step `matches` accepts and returns
    /// that step.
    pub(crate) fn release_where(&self, matches: impl Fn(&S) -> bool) -> S {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|held| matches(&held.step))
            .expect("a task waits at the step");
        let held = held.remove(index);
        let _ = held.release_sender.send(());
        held.step
    }

    /// Releases the first task waiting at `step`.
    pub(crate) fn release_step(&self, step: S) {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|held| held.step == step)
            .unwrap_or_else(|| panic!("no task waits at {step:?}"));
        let _ = held.remove(index).release_sender.send(());
    }

    /// Releases the first live task waiting at `step`.
    pub(crate) fn release_live_step(&self, step: S) {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|held| !held.release_sender.is_closed() && held.step == step)
            .unwrap_or_else(|| panic!("no task waits at {step:?}"));
        let _ = held.remove(index).release_sender.send(());
    }

    /// Releases every live task waiting at `step`.
    pub(crate) fn release_all_live_steps(&self, step: S) {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let (released, kept): (Vec<_>, Vec<_>) = held
            .drain(..)
            .filter(|held| !held.release_sender.is_closed())
            .partition(|held| held.step == step);
        assert!(!released.is_empty(), "no task waits at {step:?}");
        *held = kept;
        for held in released {
            let _ = held.release_sender.send(());
        }
    }

    /// Releases the oldest held task, whether or not its waiting future is
    /// still alive.
    pub(crate) fn release_oldest(&self) {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        assert!(!held.is_empty(), "no task waits at the awaited stream");
        let held = held.remove(0);
        let _ = held.release_sender.send(());
    }
}
