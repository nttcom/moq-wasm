use std::{sync::Mutex, time::Duration};

use tokio::{sync::oneshot, task};

struct HeldStep<S> {
    task: task::Id,
    step: S,
    release_sender: oneshot::Sender<()>,
}

/// Where a model-based test stops the relay's tasks (`TrackStep`,
/// `NamespaceStep`, `TrackRouteStep`, `DrainStep`): the code after a stop is
/// the model action the step names, up to the task's next stop or its end.
/// Without the stops, two tasks on the test's one thread interleave only where
/// an await suspends. Lets every task pass until `hold`.
pub(crate) struct Steps<S> {
    held: Mutex<Option<Vec<HeldStep<S>>>>,
}

/// Runs every task up to its next stop: the paused clock advances only once
/// nothing else can run.
pub(crate) async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

impl<S> Default for Steps<S> {
    fn default() -> Self {
        Self {
            held: Mutex::new(None),
        }
    }
}

impl<S: Clone> Steps<S> {
    pub(crate) fn hold(&self) {
        *self.held.lock().unwrap() = Some(Vec::new());
    }

    pub(crate) async fn before(&self, step: S) {
        let released_receiver = {
            let mut held = self.held.lock().unwrap();
            let Some(held) = held.as_mut() else {
                return;
            };
            let (release_sender, released_receiver) = oneshot::channel();
            held.push(HeldStep {
                task: task::id(),
                step,
                release_sender,
            });
            released_receiver
        };
        let _ = released_receiver.await;
    }

    pub(crate) fn held(&self) -> Vec<(task::Id, S)> {
        let held = self.held.lock().unwrap();
        held.iter()
            .flatten()
            .map(|held| (held.task, held.step.clone()))
            .collect()
    }

    pub(crate) fn step_of(&self, task: task::Id) -> Option<S> {
        self.held()
            .into_iter()
            .find_map(|(held, step)| (held == task).then_some(step))
    }

    pub(crate) fn release(&self, task: task::Id) {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|held| held.task == task)
            .expect("the task waits at a step");
        let _ = held.remove(index).release_sender.send(());
    }
}
