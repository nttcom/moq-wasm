use std::sync::Mutex;

use tokio::{sync::oneshot, task};

/// Where the model-based test of
/// `docs/architecture/moqt/models/publish_namespace.qnt` stops a task: the
/// code after a stop is the model action `NamespaceStep` names, up to the
/// task's next stop or its end. Without the stops, two tasks on the test's
/// one thread interleave only where an await suspends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamespaceStep {
    Record,
    /// With the `from` connection `forget_carried_namespaces` was given.
    ForgetCarried(Option<u64>),
    DoneFinish,
    MigrateFinish,
}

struct HeldStep {
    task: task::Id,
    step: NamespaceStep,
    release_sender: oneshot::Sender<()>,
}

/// Lets every task pass until `hold`.
#[derive(Default)]
pub(crate) struct NamespaceSteps {
    held: Mutex<Option<Vec<HeldStep>>>,
}

impl NamespaceSteps {
    pub(crate) fn hold(&self) {
        *self.held.lock().unwrap() = Some(Vec::new());
    }

    pub(crate) async fn before(&self, step: NamespaceStep) {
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

    /// The held tasks, in the order they reached their step.
    pub(crate) fn held(&self) -> Vec<(task::Id, NamespaceStep)> {
        let held = self.held.lock().unwrap();
        held.iter()
            .flatten()
            .map(|held| (held.task, held.step))
            .collect()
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
