use super::task_steps::TaskSteps;

/// Where a test stops the session's router while it retires a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetireStep {
    /// Before it handles the events still queued of that connection.
    BeforeDrain,
    /// Before it closes that connection, after the queued events.
    BeforeClose,
}

/// Lets the router pass until `hold`.
pub(crate) type RetireSteps = TaskSteps<RetireStep>;
