use crate::modules::domain::{publish_done_reason::PublishDoneReason, track_key::TrackKey};

pub(crate) enum SessionEvent {
    MalformedTrackDetected(TrackKey),
    UpstreamForwardChanged(TrackKey),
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
