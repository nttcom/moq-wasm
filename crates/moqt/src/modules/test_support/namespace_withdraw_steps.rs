use super::task_steps::TaskSteps;

/// Where the namespace withdrawal tests stop a task: after it decided from
/// which connections a namespace subscription is withdrawn, before it writes
/// the UNSUBSCRIBE_NAMESPACEs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamespaceWithdrawStep {
    Write,
}

pub(crate) type NamespaceWithdrawSteps = TaskSteps<NamespaceWithdrawStep>;
