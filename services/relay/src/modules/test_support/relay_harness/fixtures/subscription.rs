use bytes::Bytes;
use moqt::object::{KeyValuePair, VariantType};
use std::time::Duration;

use crate::modules::domain::track_key::{TrackName, TrackNamespace};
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

/// A SUBSCRIBE of Largest Object in Forward State 1, answered with no object.
pub(crate) fn subscriber_initiated(
    request_id: u64,
    track_namespace: TrackNamespace,
    track_name: TrackName,
) -> moqt::SubscriberInitiatedSubscription {
    moqt::SubscriberInitiatedSubscription {
        request_id,
        track_namespace,
        track_name,
        track_alias: 0,
        expires: Duration::ZERO,
        group_order: moqt::object::GroupOrder::Ascending,
        subscriber_priority: 128,
        forward: true,
        content_exists: moqt::object::ContentExists::False,
        filter_type: moqt::subscribe::FilterType::LargestObject,
        track_properties: moqt::TrackProperties::default(),
        last_update: moqt::LastSubscribeUpdate::default(),
        end: moqt::SubscriptionEnd::default(),
    }
}

/// The PUBLISH counterpart of `subscriber_initiated`.
pub(crate) fn publisher_initiated(
    request_id: u64,
    track_namespace: TrackNamespace,
    track_name: TrackName,
) -> moqt::PublisherInitiatedSubscription {
    moqt::PublisherInitiatedSubscription {
        request_id,
        track_namespace,
        track_name,
        track_alias: 0,
        group_order: moqt::object::GroupOrder::Ascending,
        content_exists: moqt::object::ContentExists::False,
        subscriber_priority: 128,
        forward: true,
        filter_type: moqt::subscribe::FilterType::LargestObject,
        delivery_timeout: None,
        new_group_request: None,
        track_properties: moqt::TrackProperties::default(),
        last_update: moqt::LastSubscribeUpdate::default(),
        end: moqt::SubscriptionEnd::default(),
    }
}

fn default_subscription(request_id: u64) -> moqt::SubscriberInitiatedSubscription {
    subscriber_initiated(request_id, ns("ns"), TrackName::from("track"))
}

pub(crate) fn make_subscription(
    filter_type: moqt::subscribe::FilterType,
) -> DownstreamSubscription {
    DownstreamSubscription::from(moqt::Subscription::SubscriberInitiated(
        moqt::SubscriberInitiatedSubscription {
            filter_type,
            ..default_subscription(0)
        },
    ))
}

pub(crate) fn upstream_subscription(request_id: u64) -> UpstreamSubscription {
    upstream_subscription_with(request_id, |_| {})
}

pub(crate) fn upstream_subscription_with(
    request_id: u64,
    edit: impl FnOnce(&mut moqt::SubscriberInitiatedSubscription),
) -> UpstreamSubscription {
    let mut subscription = default_subscription(request_id);
    edit(&mut subscription);
    UpstreamSubscription::from(moqt::Subscription::SubscriberInitiated(subscription))
}
