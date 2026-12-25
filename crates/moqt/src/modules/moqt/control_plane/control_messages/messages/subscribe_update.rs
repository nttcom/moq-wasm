use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::RangeFilterUpdate;
use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
    authorization_token::AuthorizationToken, location::Location,
};

#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeUpdate {
    pub request_id: u64,
    pub subscription_request_id: u64,
    pub start_location: Location,
    /// The end Group ID plus 1; 0 means open-ended.
    pub end_group: u64,
    pub subscriber_priority: u8,
    pub forward: bool,
    pub authorization_tokens: Vec<AuthorizationToken>,
    pub delivery_timeout: Option<u64>,
    /// The NEW_GROUP_REQUEST of a draft-18 REQUEST_UPDATE (§10.2.13);
    /// draft-14 has no such parameter.
    pub new_group_request: Option<u64>,
    /// The Range Filters a draft-23 REQUEST_UPDATE changes (§9.5).
    pub range_filters: RangeFilterUpdate,
}
