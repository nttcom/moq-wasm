use std::time::Duration;

use crate::{
    TrackProperties,
    modules::moqt::control_plane::control_messages::messages::parameters::{
        content_exists::ContentExists, range_filter::RangeFilters,
    },
    object::{GroupOrder, Location},
    subscribe::FilterType,
};

#[derive(Clone)]
pub struct PublishOption {
    pub content_exists: ContentExists,
    pub forward: bool,
    /// Sent in the PUBLISH, with the track's group order (§12.5).
    pub track_properties: TrackProperties,
}

impl Default for PublishOption {
    fn default() -> Self {
        Self {
            content_exists: ContentExists::False,
            forward: true,
            track_properties: TrackProperties::default(),
        }
    }
}

pub struct FetchOption {
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    /// Sent as FILL_TIMEOUT (draft-18 §10.2.5): the most a relay should wait
    /// for objects it must fetch upstream before it reports them as unknown,
    /// `ZERO` asking for only what it holds. Millisecond precision; draft-14
    /// has no such parameter and sends none.
    pub fill_timeout: Option<Duration>,
    /// Range Filters on the fetched objects (draft-23 §3.3.2). The FETCH
    /// fails with `RequestFailure::RangeFiltersUnsupported` unless the peer
    /// allows their ranges. A gap in the response then means the object is
    /// unknown, not that it does not exist (§3.2.2).
    pub range_filters: RangeFilters,
}

impl Default for FetchOption {
    fn default() -> Self {
        Self {
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            fill_timeout: None,
            range_filters: RangeFilters::default(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SubscribeUpdateOption {
    pub(crate) start_location: Location,
    pub(crate) end_group: u64,
    pub(crate) subscriber_priority: u8,
    pub(crate) forward: bool,
}

#[derive(Clone)]
pub struct SubscribeOption {
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub forward: bool,
    pub filter_type: FilterType,
    /// Sent as NEW_GROUP_REQUEST (draft-18 §10.2.13) to ask the Original
    /// Publisher for a new group: the largest Group ID the subscriber knows
    /// plus 1, or 0 when it knows none. A track without dynamic groups
    /// ignores it. Draft-14 has no such parameter and sends none.
    pub new_group_request: Option<u64>,
    /// DELIVERY TIMEOUT in milliseconds (draft-14 §9.2.1.2, draft-18 §10.2.4
    /// OBJECT_DELIVERY_TIMEOUT): how long after receiving an object the
    /// publisher keeps trying to deliver it. `None` sends no parameter, and
    /// every object is delivered.
    pub delivery_timeout: Option<u64>,
    /// Sent as RENDEZVOUS_TIMEOUT (draft-18 §10.2.6) in milliseconds: how long
    /// the subscriber is willing to wait for a publisher to appear; 0 asks
    /// for an immediate answer. `None` sends no parameter, which also means 0.
    /// Draft-14 has no such parameter and sends none.
    pub rendezvous_timeout: Option<u64>,
    /// Range Filters on the objects the publisher sends (draft-23 §3.3.2).
    /// The SUBSCRIBE fails with `RequestFailure::RangeFiltersUnsupported`
    /// unless the peer allows their ranges.
    /// `Subscriber::update_range_filters` changes them.
    pub range_filters: RangeFilters,
}

impl Default for SubscribeOption {
    fn default() -> Self {
        Self {
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: true,
            filter_type: FilterType::LargestObject,
            new_group_request: None,
            delivery_timeout: None,
            rendezvous_timeout: None,
            range_filters: RangeFilters::default(),
        }
    }
}

/// The Subscription parameters a SUBSCRIBE_TRACKS asks its PUBLISHes to start
/// with (draft-23 §3.6.2), and its filters. Draft-18 sends only `forward`, and
/// draft-14 none.
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeTracksOption {
    pub forward: bool,
    pub subscriber_priority: Option<u8>,
    /// `GroupOrder::Publisher` asks for none.
    pub group_order: GroupOrder,
    pub filter_type: Option<FilterType>,
    /// OBJECT_DELIVERY_TIMEOUT in milliseconds.
    pub delivery_timeout: Option<u64>,
    /// The Track Property filters pick the tracks (§3.6.1); the others filter
    /// the objects of each subscription. Fails with
    /// `RequestFailure::RangeFiltersUnsupported` unless the peer allows their
    /// ranges.
    pub range_filters: RangeFilters,
}

impl Default for SubscribeTracksOption {
    fn default() -> Self {
        Self {
            forward: true,
            subscriber_priority: None,
            group_order: GroupOrder::Publisher,
            filter_type: None,
            delivery_timeout: None,
            range_filters: RangeFilters::default(),
        }
    }
}
