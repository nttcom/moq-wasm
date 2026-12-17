use super::task_steps::TaskSteps;

/// Where the model-based test of
/// `docs/architecture/moqt/models/pending_fetch.qnt` stops the requester of
/// a FETCH, the notifier of its stream and the taker of its receiver. Each
/// step names the action that runs up to the next stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingFetchStep {
    /// `registerSender` and `registerReceiver`, once the Request ID is reserved.
    Register,
    /// `write`.
    Write,
    /// `keep`, or `dropGuard` after FETCH_ERROR or a lost answer.
    Answer,
    /// `notify`, holding the sender `route` took.
    Notify,
    /// `receive` after `recv` returned a stream, `abandon` after it returned
    /// None.
    Received { stream: bool },
}

pub(crate) type PendingFetchSteps = TaskSteps<PendingFetchStep>;
