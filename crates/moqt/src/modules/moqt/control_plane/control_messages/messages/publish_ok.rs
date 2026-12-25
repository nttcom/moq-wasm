use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
    filter_type::FilterType, group_order::GroupOrder,
};

#[derive(Debug, PartialEq, Clone)]
pub struct PublishOk {
    pub request_id: u64,
    pub forward: bool,
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub filter_type: FilterType,
    pub delivery_timeout: Option<u64>,
    /// Draft-18 §10.2.13. Not encoded on draft-14, which decodes it as `None`.
    pub new_group_request: Option<u64>,
}
