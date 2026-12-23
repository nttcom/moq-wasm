use moqt::publish::PublishDoneCode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublishDoneReason {
    pub(crate) status_code: PublishDoneCode,
    pub(crate) error_reason: String,
}

impl PublishDoneReason {
    pub(crate) fn publisher_session_closed() -> Self {
        Self {
            status_code: PublishDoneCode::TrackEnded,
            error_reason: "publisher session closed".to_string(),
        }
    }

    /// A relay forwards the reason of its upstream, so a downstream relay
    /// tells a lost publisher from one that ended the track (both are
    /// TRACK_ENDED).
    pub(crate) fn is_publisher_lost(&self) -> bool {
        *self == Self::publisher_session_closed()
    }

    pub(crate) fn subscription_ended() -> Self {
        Self {
            status_code: PublishDoneCode::SubscriptionEnded,
            error_reason: "end of subscription range reached".to_string(),
        }
    }

    pub(crate) fn malformed_track() -> Self {
        Self {
            status_code: PublishDoneCode::MalformedTrack,
            error_reason: "malformed track".to_string(),
        }
    }

    /// The subscriber's draft cannot carry an object's Group ID or Object ID
    /// (a draft-18 value of 2^62 or more toward draft-14), so no later object
    /// of the group can be sent; none of the draft-14 §13.1.3 codes says so.
    pub(crate) fn unencodable_object() -> Self {
        Self {
            status_code: PublishDoneCode::InternalError,
            error_reason: "object cannot be encoded for the subscriber's draft".to_string(),
        }
    }

    /// draft-14 §9.2.1.2: a subscription without a DELIVERY TIMEOUT delivers
    /// every object, so one whose subscriber stops taking its streams ends.
    pub(crate) fn too_far_behind() -> Self {
        Self {
            status_code: PublishDoneCode::TooFarBehind,
            error_reason: "subscriber too far behind".to_string(),
        }
    }

    /// draft-18 §10.9.1: a REQUEST_UPDATE that failed ends its subscription.
    pub(crate) fn update_failed() -> Self {
        Self {
            status_code: PublishDoneCode::UpdateFailed,
            error_reason: "subscription update failed".to_string(),
        }
    }
}
