use std::sync::Mutex;

use tokio::sync::oneshot;

/// Where the model-based test of `docs/architecture/moqt/models/draft18_fetch.qnt`
/// holds a task serving a FETCH: the code after a hold is the model action
/// the step names. Without the holds, the test's tasks run on to their end
/// and the model's interleavings within them are never replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchStep {
    OkAdvance,
    ReportEnded,
    NoticeStop,
}

struct HeldStep {
    step: FetchStep,
    release_sender: oneshot::Sender<()>,
}

/// Lets every task pass until `hold`.
#[derive(Default)]
pub(crate) struct FetchSteps {
    held: Mutex<Option<Vec<HeldStep>>>,
}

impl FetchSteps {
    pub(crate) fn hold(&self) {
        *self.held.lock().unwrap() = Some(Vec::new());
    }

    /// Releases every held task and lets the later ones pass.
    pub(crate) fn pass(&self) {
        *self.held.lock().unwrap() = None;
    }

    pub(crate) async fn before(&self, step: FetchStep) {
        let released_receiver = {
            let mut held = self.held.lock().unwrap();
            let Some(held) = held.as_mut() else {
                return;
            };
            let (release_sender, released_receiver) = oneshot::channel();
            held.push(HeldStep {
                step,
                release_sender,
            });
            released_receiver
        };
        let _ = released_receiver.await;
    }

    pub(crate) fn held(&self) -> Vec<FetchStep> {
        let held = self.held.lock().unwrap();
        held.iter().flatten().map(|held| held.step).collect()
    }

    pub(crate) fn release(&self, step: FetchStep) {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|held| held.step == step)
            .unwrap_or_else(|| panic!("no task waits at {step:?}"));
        let _ = held.remove(index).release_sender.send(());
    }
}
