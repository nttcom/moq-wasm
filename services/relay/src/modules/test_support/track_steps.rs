use crate::modules::control_plane::upstream_publisher_resolver::UpstreamPublisher;

/// Where the model-based test of `docs/architecture/relay/models/track.qnt`
/// stops a task of the relay (`Steps`).
#[derive(Clone, Debug)]
pub(crate) enum TrackStep {
    Resolve,
    Dispatch,
    TaskBegin(UpstreamPublisher),
    TaskAnswer,
    TaskIngest,
    TaskCheckGone,
    Register,
    Accept,
    Join,
    CleanUp,
}
