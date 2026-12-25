use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::RangeFilters;
use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;

use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::{
    extensions::wire_enum::wire_enum,
    moqt::control_plane::control_messages::messages::parameters::{
        authorization_token::AuthorizationToken, group_order::GroupOrder, location::Location,
    },
};

wire_enum! {
    #[derive(Debug, Clone)]
    enum FetchTypeValue: u64 {
        Standalone = 0x1,
        RelativeJoining = 0x2,
        AbsoluteJoining = 0x3,
    }
}

/// Fetch Type plus its type-specific fields from the FETCH message
/// (draft-14 §9.16): the wire's Fetch Type (i) discriminant merged with the
/// Standalone/Joining Fetch structure it selects.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchParams {
    Standalone {
        track_namespace: TrackNamespace,
        track_name: TrackName,
        start_location: Location,
        end_location: Location,
    },
    RelativeJoining {
        joining_request_id: u64,
        joining_start: u64,
    },
    AbsoluteJoining {
        joining_request_id: u64,
        joining_start: u64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fetch {
    pub request_id: u64,
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub fetch_params: FetchParams,
    pub authorization_tokens: Vec<AuthorizationToken>,
    /// FILL_TIMEOUT in milliseconds (draft-18 §10.2.5); draft-14 has none.
    pub fill_timeout: Option<u64>,
    pub trace_context: Option<TraceContext>,
    /// draft-23 §3.3.2; other drafts have none.
    pub range_filters: RangeFilters,
}
