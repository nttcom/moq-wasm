/// Where the model-based test of `docs/architecture/relay/models/track_route.qnt`
/// stops a task of the relay.
#[derive(Clone, Debug)]
pub(crate) enum TrackRouteStep {
    Reconcile,
    RollBack,
    PublishOk,
}
