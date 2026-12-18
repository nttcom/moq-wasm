use std::sync::Mutex;

use tokio::sync::oneshot;

/// Where the model-based test of
/// `docs/architecture/moqt/models/client_routes.qnt` stops the client route
/// task: the code after a stop is the model action that runs up to the next
/// stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RouteStep {
    /// Before `session.receive_event().await`.
    Waiting,
    /// `pass_handlers` copied the handler list; `first` and `second` are the
    /// handler ids in order, `u64::MAX` when absent.
    Snapshot { first: u64, second: u64 },
    /// One custom `EventHandler::handle(event)` is about to be called.
    Handler { id: u64 },
    /// Before `OriginalPublisher::handle(event).await`.
    BeforeOrigin,
    /// Before `NamespaceWatchers::handle(event).await`.
    BeforeWatchers,
    /// Before `Routes::answer(event).await`.
    BeforeAnswer,
}

struct HeldStep {
    step: RouteStep,
    release_sender: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    held: Option<Vec<HeldStep>>,
}

/// Lets the route task pass until `hold`.
#[derive(Default)]
pub(crate) struct RouteSteps {
    state: Mutex<State>,
}

impl RouteSteps {
    pub(crate) fn hold(&self) {
        self.state.lock().unwrap().held = Some(Vec::new());
    }

    pub(crate) async fn before(&self, step: RouteStep) {
        let released_receiver = {
            let mut state = self.state.lock().unwrap();
            let Some(held) = state.held.as_mut() else {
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

    /// The steps the route task waits at; a step dropped with an aborted task
    /// is not one.
    pub(crate) fn held(&self) -> Vec<RouteStep> {
        let state = self.state.lock().unwrap();
        state
            .held
            .iter()
            .flatten()
            .filter(|held| !held.release_sender.is_closed())
            .map(|held| held.step)
            .collect()
    }

    pub(crate) fn release(&self, step: RouteStep) {
        let mut state = self.state.lock().unwrap();
        let held = state.held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|held| !held.release_sender.is_closed() && held.step == step)
            .unwrap_or_else(|| panic!("the route task waits at {step:?}"));
        let held = held.remove(index);
        let _ = held.release_sender.send(());
    }
}
