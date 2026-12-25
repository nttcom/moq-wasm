use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::RangeFilters;
use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
    authorization_token::AuthorizationToken, filter_type::FilterType, group_order::GroupOrder,
};
use crate::modules::moqt::names::{FullTrackName, TrackName, TrackNamespace};

#[derive(Debug, PartialEq)]
#[cfg_attr(test, derive(Clone))]
pub struct Subscribe {
    pub request_id: u64,
    pub track_namespace: TrackNamespace,
    pub track_name: TrackName,
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub forward: bool,
    pub filter_type: FilterType,
    pub authorization_tokens: Vec<AuthorizationToken>,
    pub delivery_timeout: Option<u64>,
    /// RENDEZVOUS_TIMEOUT (draft-18 §10.2.6) in milliseconds: how long the
    /// subscriber is willing to wait for a publisher to appear. Draft-14 has
    /// no such parameter and sends none.
    pub rendezvous_timeout: Option<u64>,
    /// NEW_GROUP_REQUEST (draft-18 §10.2.13): the largest Group ID the
    /// subscriber knows plus 1, 0 when it knows none. Draft-14 has no such
    /// parameter and sends none.
    pub new_group_request: Option<u64>,
    pub trace_context: Option<TraceContext>,
    /// draft-23 §3.3.2; other drafts have none.
    pub range_filters: RangeFilters,
}

impl Subscribe {
    pub(crate) fn full_track_name(&self) -> FullTrackName {
        (self.track_namespace.clone(), self.track_name.clone())
    }
}
