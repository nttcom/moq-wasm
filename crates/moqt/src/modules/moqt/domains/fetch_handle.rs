use std::time::Duration;

use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::{
    TrackProperties,
    fetch::FetchOption,
    modules::{
        executor,
        moqt::control_plane::control_messages::messages::{
            fetch_ok::FetchOk, parameters::range_filter::RangeFilters,
        },
    },
    object::{GroupOrder, Location},
};

#[derive(Clone, Debug)]
pub struct FetchHandle {
    pub request_id: u64,
    pub group_order: GroupOrder,
    pub end_of_track: bool,
    pub end_location: Location,
    pub track_properties: TrackProperties,
    /// The LARGEST_OBJECT of a draft-23 FETCH_OK (§3.2); `None` when it names
    /// none, as on draft-14 and draft-18.
    pub largest_object: Option<Location>,
    /// Set by a session that follows GOAWAY for a FETCH it can send again;
    /// `None` for a handle built outside a session.
    pub remainder: Option<FetchRemainder>,
}

/// What a FETCH sent again on the next connection asks for: the same track
/// from `start` on, up to the FETCH_OK's End Location.
#[derive(Clone, Debug)]
pub struct FetchRemainder {
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) track_name: TrackName,
    pub(crate) start: Location,
    pub(crate) subscriber_priority: u8,
    pub(crate) fill_deadline: Option<Duration>,
    pub(crate) range_filters: RangeFilters,
}

impl FetchRemainder {
    pub(crate) fn new(
        track_namespace: TrackNamespace,
        track_name: TrackName,
        start: Location,
        option: &FetchOption,
    ) -> Self {
        Self {
            track_namespace,
            track_name,
            start,
            subscriber_priority: option.subscriber_priority,
            fill_deadline: option
                .fill_timeout
                .map(|fill_timeout| executor::now() + fill_timeout),
            range_filters: option.range_filters.clone(),
        }
    }

    pub(crate) fn fill_timeout_left(&self) -> Option<Duration> {
        self.fill_deadline
            .map(|deadline| deadline.saturating_sub(executor::now()))
    }
}

impl FetchHandle {
    pub(crate) fn new(fetch_ok: FetchOk) -> Self {
        Self {
            request_id: fetch_ok.request_id,
            group_order: fetch_ok.group_order,
            end_of_track: fetch_ok.end_of_track,
            end_location: fetch_ok.end_location,
            track_properties: fetch_ok.track_properties,
            largest_object: None,
            remainder: None,
        }
    }
}
