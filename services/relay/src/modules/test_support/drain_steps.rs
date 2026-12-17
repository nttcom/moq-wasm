/// Where the model-based test of
/// `docs/architecture/relay/models/upstream_drain.qnt` stops a task of the
/// relay (`Steps`).
#[derive(Clone, Debug)]
pub(crate) enum DrainStep {
    JoinReader,
    FinishRead,
}
