use super::task_steps::TaskSteps;

/// Where the model-based test of `docs/architecture/moqt/models/subscription.qnt`
/// stops the subscribing caller and `PublishDoneExpiryTask`, which would
/// otherwise run through actions the model separates. Each step names the
/// action that runs up to the next stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// Lets every step pass until `hold`.
pub(crate) type SubscriptionSteps = TaskSteps<SubscriptionStep>;
