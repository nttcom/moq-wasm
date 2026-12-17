use std::sync::Mutex;

use tokio::{sync::oneshot, task};

use crate::modules::control_plane::upstream_publisher_resolver::UpstreamPublisher;

/// Where the model-based test of `docs/architecture/relay/models/track.qnt`
/// stops a task of the relay: the code after a stop is the model action
/// `TrackStep` names, up to the task's next stop or its end. Without
/// the stops, two tasks on the test's one thread interleave only where an
/// await suspends.
#[derive(Clone, Debug)]
pub(crate) enum TrackStep {
    Resolve,
    Dispatch,
    TaskBegin(UpstreamPublisher),
    TaskAnswer,
    TaskIngest,
    TaskCheckGone,
    Register,
    Accept,
    Join,
    CleanUp,
}

struct HeldStep {
    task: task::Id,
    step: TrackStep,
    release_sender: oneshot::Sender<()>,
}

/// Lets every task pass until `hold`.
#[derive(Default)]
pub(crate) struct TrackSteps {
    held: Mutex<Option<Vec<HeldStep>>>,
}

impl TrackSteps {
    pub(crate) fn hold(&self) {
        *self.held.lock().unwrap() = Some(Vec::new());
    }

    pub(crate) async fn before(&self, step: TrackStep) {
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

    pub(crate) fn held(&self) -> Vec<(task::Id, TrackStep)> {
        let held = self.held.lock().unwrap();
        held.iter()
            .flatten()
            .map(|held| (held.task, held.step.clone()))
            .collect()
    }

    pub(crate) fn step_of(&self, task: task::Id) -> Option<TrackStep> {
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
