use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;

use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
    authorization_token::AuthorizationToken, content_exists::ContentExists,
    track_properties::TrackProperties,
};
use crate::modules::moqt::names::{FullTrackName, TrackName, TrackNamespace};

#[derive(Debug, PartialEq)]
#[cfg_attr(test, derive(Clone))]
pub struct Publish {
    pub request_id: u64,
    pub track_namespace_tuple: TrackNamespace,
    pub track_name: TrackName,
    pub track_alias: u64,
    pub content_exists: ContentExists,
    pub forward: bool,
    pub authorization_tokens: Vec<AuthorizationToken>,
    /// Holds the Group Order and the DELIVERY_TIMEOUT and MAX_CACHE_DURATION
    /// parameters of a draft-14 PUBLISH.
    pub track_properties: TrackProperties,
    pub trace_context: Option<TraceContext>,
}

impl Publish {
    pub(crate) fn full_track_name(&self) -> FullTrackName {
        (self.track_namespace_tuple.clone(), self.track_name.clone())
    }
}
