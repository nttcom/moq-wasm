use crate::modules::{
    control_plane::upstream_publisher_resolver::UpstreamPublisher,
    directory::{TrackEntry, publisher_search::AttemptId},
};

/// Where a test stops a task of the relay (`Steps`), such as the model-based
/// test of `docs/architecture/relay/models/track.qnt`.
#[derive(Clone, Debug)]
pub(crate) enum TrackStep {
    Resolve,
    Dispatch,
    TaskBegin(UpstreamPublisher, TrackEntry, AttemptId),
    TaskAnswer,
    TaskIngest,
    TaskCheckGone,
    Register,
    Accept,
    Join,
    CleanUp,
    ForwardedPublishAnswered,
}
