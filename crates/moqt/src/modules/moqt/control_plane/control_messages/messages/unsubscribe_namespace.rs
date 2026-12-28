use crate::modules::moqt::names::TrackNamespace;

#[derive(Debug, Clone, PartialEq)]
pub struct UnsubscribeNamespace {
    pub track_namespace_prefix: TrackNamespace,
}

impl UnsubscribeNamespace {
    pub fn new(track_namespace_prefix: TrackNamespace) -> Self {
        Self {
            track_namespace_prefix,
        }
    }
}
