use crate::modules::control_plane::upstream_publisher_resolver::UpstreamPublisher;

/// Where a test stops a task of the relay (`Steps`): the model-based test of
/// `docs/architecture/relay/models/track.qnt` stops the tasks of a track's
/// lifecycle, and the forwarded-PUBLISH tests stop it between `PUBLISH_OK`
/// and the downstream subscription's registration.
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
    ForwardedPublishAnswered,
}
