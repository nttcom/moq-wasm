use super::task_steps::TaskSteps;

/// Where the model-based test of
/// `docs/architecture/moqt/models/publish_namespace.qnt` stops a task: the
/// code after a stop is the model action `NamespaceStep` names, up to the
/// task's next stop or its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamespaceStep {
    Record,
    /// With the `from` connection `forget_carried_namespaces` was given.
    ForgetCarried(Option<u64>),
    DoneFinish,
    MigrateFinish,
}

pub(crate) type NamespaceSteps = TaskSteps<NamespaceStep>;
