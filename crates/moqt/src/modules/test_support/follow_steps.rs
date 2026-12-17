use std::sync::Mutex;

use tokio::sync::oneshot;

/// Where the model-based test of `docs/architecture/moqt/models/track_follower.qnt`
/// stops the follow task of a `TrackFollower` and the client session's event
/// loop: the code after a stop is the model action the test releases it for.
/// Without the stops, the follow task's `select!` takes any ready source and
/// the event loop ends the routes as soon as the session ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FollowStep {
    /// A `select!` branch of `Follow::run` before it reads its source.
    Take(FollowSource),
    /// `Follow::subscribe` has the answer to its SUBSCRIBE.
    Answered,
    EndRoutes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FollowSource {
    Announcements,
    Publishes,
    /// The followed subscription: its objects and its end.
    Followed,
}

/// `Follower` without its subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FollowerKind {
    Idle,
    Following,
    FollowingWithHandover,
}

struct HeldStep {
    step: FollowStep,
    release_sender: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    held: Option<Vec<HeldStep>>,
    follower: Option<FollowerKind>,
}

/// Lets every task pass until `hold`.
#[derive(Default)]
pub(crate) struct FollowSteps {
    state: Mutex<State>,
}

impl FollowSteps {
    pub(crate) fn hold(&self) {
        self.state.lock().unwrap().held = Some(Vec::new());
    }

    /// The follow task starts a turn of its loop with `follower`.
    pub(crate) fn turn(&self, follower: FollowerKind) {
        self.state.lock().unwrap().follower = Some(follower);
    }

    pub(crate) async fn before(&self, step: FollowStep) {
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

    /// The steps a task waits at; a `select!` branch dropped at its stop is
    /// not one.
    pub(crate) fn held(&self) -> Vec<FollowStep> {
        let state = self.state.lock().unwrap();
        state
            .held
            .iter()
            .flatten()
            .filter(|held| !held.release_sender.is_closed())
            .map(|held| held.step)
            .collect()
    }

    pub(crate) fn follower(&self) -> Option<FollowerKind> {
        self.state.lock().unwrap().follower
    }

    /// Releases every task waiting at `step`.
    pub(crate) fn release(&self, step: FollowStep) {
        let mut state = self.state.lock().unwrap();
        let held = state.held.as_mut().expect("the test holds the steps");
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
}
