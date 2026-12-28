use crate::modules::moqt::names::TrackNamespace;

#[derive(Debug, Clone, PartialEq)]
pub struct PublishNamespaceDone {
    pub track_namespace: TrackNamespace,
}

impl PublishNamespaceDone {
    pub fn new(track_namespace: TrackNamespace) -> Self {
        Self { track_namespace }
    }
}
