use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
    content_exists::ContentExists, group_order::GroupOrder, track_properties::TrackProperties,
};

#[derive(Debug, PartialEq, Clone)]
pub struct SubscribeOk {
    pub request_id: u64,
    pub track_alias: u64,
    pub expires: u64,
    /// The order the subscription is delivered in. Draft-18 sends DEFAULT
    /// PUBLISHER GROUP ORDER in `track_properties` instead.
    pub group_order: GroupOrder,
    pub content_exists: ContentExists,
    pub track_properties: TrackProperties,
}
