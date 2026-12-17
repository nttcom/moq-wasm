use super::task_steps::TaskSteps;

/// The SUBSCRIBE_UPDATE a subscriber task is about to record, so a test can
/// stop it between reading `last_update` and storing the new option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RecordedUpdate {
    pub(crate) end_group: u64,
    pub(crate) forward: bool,
}

pub(crate) type UpdateSteps = TaskSteps<RecordedUpdate>;
