use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::names::TrackNamespace;
use crate::modules::moqt::control_plane::control_messages::messages::parameters::authorization_token::AuthorizationToken;

#[derive(Debug, Clone, PartialEq)]
pub struct PublishNamespace {
    pub request_id: u64,
    pub track_namespace: TrackNamespace,
    pub authorization_token: Vec<AuthorizationToken>,
    pub trace_context: Option<TraceContext>,
}

impl PublishNamespace {
    pub fn new(
        request_id: u64,
        track_namespace: TrackNamespace,
        authorization_token: Vec<AuthorizationToken>,
    ) -> Self {
        PublishNamespace {
            request_id,
            track_namespace,
            authorization_token,
            trace_context: None,
        }
    }
}
