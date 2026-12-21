use std::sync::Mutex;

use super::task_steps::TaskSteps;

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

/// Lets every task pass until `hold`.
#[derive(Default)]
pub(crate) struct FollowSteps {
    steps: TaskSteps<FollowStep>,
    follower: Mutex<Option<FollowerKind>>,
}

impl FollowSteps {
    pub(crate) fn hold(&self) {
        self.steps.hold();
    }

    /// The follow task starts a turn of its loop with `follower`.
    pub(crate) fn turn(&self, follower: FollowerKind) {
        *self.follower.lock().unwrap() = Some(follower);
    }

    pub(crate) async fn before(&self, step: FollowStep) {
        self.steps.before(step).await;
    }

    /// The steps a task waits at; a `select!` branch dropped at its stop is
    /// not one.
    pub(crate) fn held(&self) -> Vec<FollowStep> {
        self.steps
            .held()
            .into_iter()
            .map(|(_, step)| step)
            .collect()
    }

    pub(crate) fn follower(&self) -> Option<FollowerKind> {
        *self.follower.lock().unwrap()
    }

    /// Releases every task waiting at `step`.
    pub(crate) fn release(&self, step: FollowStep) {
        self.steps.release_all_where(|held| *held == step);
    }
}
