use crate::modules::test_support::task_steps::TaskSteps;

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

/// Lets every task pass until `hold`.
pub(crate) type FetchSteps = TaskSteps<FetchStep>;
