use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
    group_order::GroupOrder, location::Location, track_properties::TrackProperties,
};

#[derive(Debug, Clone, PartialEq)]
pub struct FetchOk {
    pub request_id: u64,
    pub group_order: GroupOrder,
    pub end_of_track: bool,
    pub end_location: Location,
    pub track_properties: TrackProperties,
}
