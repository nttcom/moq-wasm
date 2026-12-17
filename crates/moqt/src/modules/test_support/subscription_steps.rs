use std::sync::Mutex;

use tokio::sync::oneshot;

/// Where the model-based test of `docs/architecture/moqt/models/subscription.qnt`
/// stops the subscribing caller and `PublishDoneExpiryTask`, which would
/// otherwise run through actions the model separates. Each step names the
/// action that runs up to the next stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SubscriptionStep {
    /// `callerRegisters`.
    Register,
    /// `callerReturns`.
    Return,
    /// `expiryLooksUp`.
    LookUp { stream_count: u64 },
    /// `expiryForgets`; `counting` is whether the look-up found the
    /// subscription's sink (`Countdown::Counting`).
    Forget { stream_count: u64, counting: bool },
    /// `expiryFires`, once the countdown or the grace period ended.
    End,
}

type HeldStep = (SubscriptionStep, oneshot::Sender<()>);

/// Lets every step pass until `hold`.
#[derive(Default)]
pub(crate) struct SubscriptionSteps {
    held: Mutex<Option<Vec<HeldStep>>>,
}

impl SubscriptionSteps {
    pub(crate) fn hold(&self) {
        *self.held.lock().unwrap() = Some(Vec::new());
    }

    pub(crate) async fn before(&self, step: SubscriptionStep) {
        let released_receiver = {
            let mut held = self.held.lock().unwrap();
            let Some(held) = held.as_mut() else {
                return;
            };
            let (release_sender, released_receiver) = oneshot::channel();
            held.push((step, release_sender));
            released_receiver
        };
        let _ = released_receiver.await;
    }

    pub(crate) fn held(&self) -> Vec<SubscriptionStep> {
        let held = self.held.lock().unwrap();
        held.iter()
            .flatten()
            .map(|(step, _)| step.clone())
            .collect()
    }

    pub(crate) fn release(&self, matches: impl Fn(&SubscriptionStep) -> bool) -> SubscriptionStep {
        let mut held = self.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        let index = held
            .iter()
            .position(|(step, _)| matches(step))
            .expect("a task waits at the step");
        let (step, release_sender) = held.remove(index);
        let _ = release_sender.send(());
        step
    }
}
