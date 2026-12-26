use crate::modules::domain::{publish_done_reason::PublishDoneReason, track_key::TrackKey};

pub(crate) enum SessionEvent {
    MalformedTrackDetected(TrackKey),
    UpstreamForwardChanged(TrackKey),
    /// The draft-23 fill of a SUBSCRIBE just accepted, for the worker to run
    /// among the FETCHes it cancels with the session or the subscription.
    FillRequested {
        track_key: TrackKey,
        fill: moqt::fetch::Fill,
    },
    ProtocolViolationDetected {
        reason: String,
    },
    ReleaseUnwatchedPublishes,
    DownstreamSubscriptionEnded {
        request_id: u64,
    },
    ForwardedPublishEnded,
    UpstreamSubscriptionDrained {
        request_id: u64,
        reason: PublishDoneReason,
    },
}
