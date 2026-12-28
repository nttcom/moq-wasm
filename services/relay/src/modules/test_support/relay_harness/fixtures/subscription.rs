use bytes::Bytes;
use moqt::object::{KeyValuePair, VariantType};
use std::time::Duration;

use crate::modules::domain::track_key::TrackName;
use crate::modules::session::subscription::{DownstreamSubscription, UpstreamSubscription};
use crate::modules::test_support::ns;

/// Track Properties the relay does not understand (draft-18 §2.5): Immutable
/// Properties whose contents keep a two-byte encoding of 5 (§12.7), and an
/// application property carrying `mark`.
pub(crate) fn unknown_track_properties(mark: u64) -> moqt::TrackProperties {
    moqt::TrackProperties::from_pairs(vec![
        KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(Bytes::from_static(&[0x38, 0x80, 0x05])),
        },
        KeyValuePair {
            key: 0x38,
            value: VariantType::Even(mark),
        },
    ])
}

fn subscriber_initiated(
    request_id: u64,
    filter_type: moqt::subscribe::FilterType,
) -> moqt::Subscription {
    moqt::Subscription::SubscriberInitiated(moqt::SubscriberInitiatedSubscription {
        request_id,
        track_namespace: ns("ns"),
        track_name: TrackName::from("track"),
        track_alias: 0,
        expires: Duration::ZERO,
        group_order: moqt::object::GroupOrder::Ascending,
        subscriber_priority: 128,
        forward: true,
        content_exists: moqt::object::ContentExists::False,
        filter_type,
        track_properties: moqt::TrackProperties::default(),
        last_update: moqt::LastSubscribeUpdate::default(),
        end: moqt::SubscriptionEnd::default(),
    })
}

pub(crate) fn make_subscription(
    filter_type: moqt::subscribe::FilterType,
) -> DownstreamSubscription {
    DownstreamSubscription::from(subscriber_initiated(0, filter_type))
}

pub(crate) fn upstream_subscription(request_id: u64) -> UpstreamSubscription {
    UpstreamSubscription::from(subscriber_initiated(
        request_id,
        moqt::subscribe::FilterType::LargestObject,
    ))
}

pub(crate) fn upstream_subscription_with(
    request_id: u64,
    edit: impl FnOnce(&mut moqt::SubscriberInitiatedSubscription),
) -> UpstreamSubscription {
    let mut subscription =
        subscriber_initiated(request_id, moqt::subscribe::FilterType::LargestObject);
    if let moqt::Subscription::SubscriberInitiated(subscriber_initiated) = &mut subscription {
        edit(subscriber_initiated);
    }
    UpstreamSubscription::from(subscription)
}
