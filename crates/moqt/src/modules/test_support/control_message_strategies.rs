use std::ops::RangeInclusive;

use bytes::Bytes;
use proptest::{collection::vec, option, prelude::*, sample::select};

use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::{
    FilterKind, FilterTarget, RangeFilter, RangeFilterChange, RangeFilterUpdate, RangeFilters,
};
use crate::modules::moqt::control_plane::{
    control_messages::{
        key_value_pair::{KeyValuePair, VariantType},
        messages::{
            fetch::{Fetch, FetchParams},
            parameters::{
                authorization_token::AuthorizationToken,
                content_exists::ContentExists,
                filter_type::FilterType,
                group_order::GroupOrder,
                location::Location,
                trace_context::TraceContext,
                track_properties::{
                    DEFAULT_PUBLISHER_GROUP_ORDER, DEFAULT_PUBLISHER_PRIORITY, DYNAMIC_GROUPS,
                    IMMUTABLE_PROPERTIES, TrackProperties,
                },
            },
            publish::Publish,
            publish_done::PublishDone,
            publish_namespace::PublishNamespace,
            subscribe::Subscribe,
            subscribe_namespace::SubscribeNamespace,
            subscribe_update::SubscribeUpdate,
        },
    },
    error_codes::PublishDoneCode,
    redirect::Redirect,
};
use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::test_support::object_strategies::vi64;

type Integer = fn() -> BoxedStrategy<u64>;

fn draft14_integer() -> BoxedStrategy<u64> {
    varint().boxed()
}

fn draft18_integer() -> BoxedStrategy<u64> {
    vi64().boxed()
}

pub(crate) fn varint() -> impl Strategy<Value = u64> {
    const LENGTH_EDGES: [u64; 7] = [
        (1 << 6) - 1,
        1 << 6,
        (1 << 14) - 1,
        1 << 14,
        (1 << 30) - 1,
        1 << 30,
        (1 << 62) - 1,
    ];
    prop_oneof![
        0..1u64 << 6,
        1u64 << 6..1 << 14,
        1u64 << 14..1 << 30,
        1u64 << 30..1 << 62,
        proptest::sample::select(&LENGTH_EDGES[..]),
    ]
}

fn short_text() -> impl Strategy<Value = String> {
    vec(any::<char>(), 0..=16).prop_map(String::from_iter)
}

/// A byte of a Track Namespace field or Track Name, which may be any byte
/// (§2.4.1): weighted to bytes outside UTF-8 and to the separators and
/// escapes of the text forms.
fn name_byte() -> impl Strategy<Value = u8> {
    prop_oneof![
        proptest::sample::select(&b"\x80\xbf\xc0\xc3\xf8\xff\x00-./%"[..]),
        any::<u8>(),
    ]
}

/// `len` bytes of `name_byte`.
fn name_bytes(len: RangeInclusive<usize>) -> impl Strategy<Value = Vec<u8>> {
    vec(name_byte(), len)
}

fn track_namespace() -> impl Strategy<Value = TrackNamespace> {
    vec(name_bytes(0..=16), 1..=32).prop_map(TrackNamespace::from)
}

fn track_name() -> impl Strategy<Value = TrackName> {
    name_bytes(0..=16).prop_map(TrackName::from)
}

fn location(integer: Integer) -> impl Strategy<Value = Location> {
    (integer(), integer()).prop_map(|(group_id, object_id)| Location {
        group_id,
        object_id,
    })
}

fn group_order() -> impl Strategy<Value = GroupOrder> {
    prop_oneof![
        Just(GroupOrder::Publisher),
        Just(GroupOrder::Ascending),
        Just(GroupOrder::Descending),
    ]
}

fn filter_type() -> impl Strategy<Value = FilterType> {
    prop_oneof![
        Just(FilterType::LargestObject),
        Just(FilterType::NextGroupStart),
        location(draft14_integer).prop_map(|location| FilterType::AbsoluteStart { location }),
        (location(draft14_integer), varint()).prop_map(|(location, end_group)| {
            FilterType::AbsoluteRange {
                location,
                end_group,
            }
        }),
    ]
}

fn token_value() -> impl Strategy<Value = Bytes> {
    vec(any::<u8>(), 0..64).prop_map(Bytes::from)
}

/// Often 0, the lowest alias, and otherwise any integer of the draft.
fn token_alias(integer: Integer) -> impl Strategy<Value = u64> {
    prop_oneof![Just(0), integer()]
}

fn authorization_token(integer: Integer) -> impl Strategy<Value = AuthorizationToken> {
    prop_oneof![
        token_alias(integer).prop_map(|token_alias| AuthorizationToken::Delete { token_alias }),
        (token_alias(integer), integer(), token_value()).prop_map(
            |(token_alias, token_type, token_value)| AuthorizationToken::Register {
                token_alias,
                token_type,
                token_value,
            }
        ),
        token_alias(integer).prop_map(|token_alias| AuthorizationToken::UseAlias { token_alias }),
        (integer(), token_value()).prop_map(|(token_type, token_value)| {
            AuthorizationToken::UseValue {
                token_type,
                token_value,
            }
        }),
    ]
}

pub(crate) fn draft14_authorization_token() -> impl Strategy<Value = AuthorizationToken> {
    authorization_token(draft14_integer)
}

pub(crate) fn draft18_authorization_token() -> impl Strategy<Value = AuthorizationToken> {
    authorization_token(draft18_integer)
}

fn authorization_tokens(integer: Integer) -> impl Strategy<Value = Vec<AuthorizationToken>> {
    vec(authorization_token(integer), 0..4)
}

fn trace_context() -> impl Strategy<Value = Option<TraceContext>> {
    option::of(
        "00-[0-9a-f]{32}-[0-9a-f]{16}-[0-9a-f]{2}"
            .prop_filter_map("a well-formed traceparent", |traceparent| {
                TraceContext::parse(traceparent.as_bytes())
            }),
    )
}

prop_compose! {
    pub(crate) fn subscribe()(
        request_id in varint(),
        track_namespace in track_namespace(),
        track_name in track_name(),
        subscriber_priority in any::<u8>(),
        group_order in group_order(),
        forward in any::<bool>(),
        filter_type in filter_type(),
        authorization_tokens in authorization_tokens(draft14_integer),
        delivery_timeout in option::of(varint()),
        trace_context in trace_context(),
    ) -> Subscribe {
        Subscribe {
            request_id,
            track_namespace,
            track_name,
            subscriber_priority,
            group_order,
            forward,
            filter_type,
            authorization_tokens,
            delivery_timeout,
            rendezvous_timeout: None,
            new_group_request: None,
            trace_context,
range_filters: Default::default(),
        }
    }
}

prop_compose! {
    pub(crate) fn subscribe_update()(
        request_id in varint(),
        subscription_request_id in varint(),
        start_location in location(draft14_integer),
        end_group in varint(),
        subscriber_priority in any::<u8>(),
        forward in any::<bool>(),
        authorization_tokens in authorization_tokens(draft14_integer),
        delivery_timeout in option::of(varint()),
    ) -> SubscribeUpdate {
        SubscribeUpdate {
            request_id,
            subscription_request_id,
            start_location,
            end_group,
            subscriber_priority,
            forward,
            authorization_tokens,
            delivery_timeout,
            new_group_request: None,
range_filters: Default::default(),
        }
    }
}

prop_compose! {
    pub(crate) fn subscribe_namespace()(
        request_id in varint(),
        track_namespace_prefix in track_namespace(),
        authorization_token in authorization_tokens(draft14_integer),
        trace_context in trace_context(),
    ) -> SubscribeNamespace {
        SubscribeNamespace {
            request_id,
            track_namespace_prefix,
            authorization_token,
            trace_context,
        }
    }
}

prop_compose! {
    pub(crate) fn publish_done()(
        request_id in varint(),
        status_code in varint(),
        stream_count in varint(),
        error_reason in vec(any::<char>(), 0..=256).prop_map(String::from_iter),
    ) -> PublishDone {
        PublishDone::new(request_id, status_code, stream_count, error_reason)
    }
}

fn draft18_track_namespace() -> impl Strategy<Value = TrackNamespace> {
    vec(name_bytes(1..=16), 1..=32).prop_map(TrackNamespace::from)
}

fn group_near(start: u64) -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(u64::MAX),
        Just(start.wrapping_sub(1)),
        Just(start),
        Just(start.wrapping_add(1)),
        vi64(),
    ]
}

pub(crate) fn draft18_filter_type() -> impl Strategy<Value = FilterType> {
    prop_oneof![
        Just(FilterType::LargestObject),
        Just(FilterType::NextGroupStart),
        location(draft18_integer).prop_map(|location| FilterType::AbsoluteStart { location }),
        location(draft18_integer).prop_flat_map(|location| {
            group_near(location.group_id).prop_map(move |end_group| FilterType::AbsoluteRange {
                location,
                end_group,
            })
        }),
    ]
}

prop_compose! {
    pub(crate) fn draft18_subscribe()(
        request_id in vi64(),
        track_namespace in draft18_track_namespace(),
        track_name in track_name(),
        subscriber_priority in any::<u8>(),
        group_order in group_order(),
        forward in any::<bool>(),
        filter_type in draft18_filter_type(),
        authorization_tokens in authorization_tokens(draft18_integer),
        delivery_timeout in option::of(vi64()),
        rendezvous_timeout in option::of(vi64()),
        new_group_request in option::of(vi64()),
        trace_context in trace_context(),
    ) -> Subscribe {
        Subscribe {
            request_id,
            track_namespace,
            track_name,
            subscriber_priority,
            group_order,
            forward,
            filter_type,
            authorization_tokens,
            delivery_timeout,
            rendezvous_timeout,
            new_group_request,
            trace_context,
range_filters: Default::default(),
        }
    }
}

pub(crate) fn draft18_subscribe_update() -> impl Strategy<Value = SubscribeUpdate> {
    (
        (vi64(), vi64(), location(draft18_integer)),
        any::<u8>(),
        any::<bool>(),
        authorization_tokens(draft18_integer),
        option::of(vi64()),
        option::of(vi64()),
    )
        .prop_flat_map(
            |(
                (request_id, subscription_request_id, start_location),
                subscriber_priority,
                forward,
                authorization_tokens,
                delivery_timeout,
                new_group_request,
            )| {
                let start = start_location.group_id;
                prop_oneof![
                    Just(0),
                    Just(start),
                    Just(start.wrapping_add(1)),
                    Just(start.wrapping_add(2)),
                    vi64(),
                ]
                .prop_map(move |end_group| SubscribeUpdate {
                    request_id,
                    subscription_request_id,
                    start_location,
                    end_group,
                    subscriber_priority,
                    forward,
                    authorization_tokens: authorization_tokens.clone(),
                    delivery_timeout,
                    new_group_request,
                    range_filters: Default::default(),
                })
            },
        )
}

prop_compose! {
    pub(crate) fn draft18_subscribe_namespace()(
        request_id in vi64(),
        track_namespace_prefix in draft18_track_namespace(),
        authorization_token in authorization_tokens(draft18_integer),
        trace_context in trace_context(),
    ) -> SubscribeNamespace {
        SubscribeNamespace {
            request_id,
            track_namespace_prefix,
            authorization_token,
            trace_context,
        }
    }
}

pub(crate) fn publish_done_code() -> impl Strategy<Value = PublishDoneCode> {
    proptest::sample::select(
        &[
            PublishDoneCode::InternalError,
            PublishDoneCode::Unauthorized,
            PublishDoneCode::TrackEnded,
            PublishDoneCode::SubscriptionEnded,
            PublishDoneCode::GoingAway,
            PublishDoneCode::Expired,
            PublishDoneCode::TooFarBehind,
            PublishDoneCode::MalformedTrack,
            PublishDoneCode::UpdateFailed,
            PublishDoneCode::ExcessiveLoad,
        ][..],
    )
}

pub(crate) fn reason_phrase() -> impl Strategy<Value = String> {
    let character = || prop_oneof![any::<char>(), proptest::char::range(' ', '~')];
    prop_oneof![
        vec(character(), 0..=64).prop_map(String::from_iter),
        (1016..=1024usize, vec(character(), 0..=8))
            .prop_map(|(ascii, tail)| { "a".repeat(ascii) + &String::from_iter(tail) }),
    ]
}

/// Text of `len` bytes for each length in `lens`: lengths just under, at
/// and just over a byte limit.
fn text_of_lengths(lens: std::ops::RangeInclusive<usize>) -> impl Strategy<Value = String> {
    lens.prop_map(|len| "a".repeat(len))
}

/// A Redirect (draft-18 §10.6.1) whose fields are empty, short, or on either
/// side of their limits: a Connect URI of 8,192 bytes, 32 namespace fields,
/// a Full Track Name of 4,096 bytes.
pub(crate) fn redirect() -> impl Strategy<Value = Redirect> {
    let connect_uri = prop_oneof![
        Just(String::new()),
        short_text(),
        text_of_lengths(8191..=8193),
    ];
    let track_namespace = prop_oneof![
        Just(TrackNamespace::default()),
        draft18_track_namespace(),
        vec(Just("n".to_string()), 32..=33).prop_map(TrackNamespace::from),
        text_of_lengths(4095..=4097).prop_map(|field| TrackNamespace::from([field])),
    ];
    let track_name = prop_oneof![
        Just(Vec::new()),
        name_bytes(0..=16),
        text_of_lengths(1..=2).prop_map(String::into_bytes),
    ]
    .prop_map(TrackName::from);
    (connect_uri, track_namespace, track_name).prop_map(
        |(connect_uri, track_namespace, track_name)| Redirect {
            connect_uri,
            track_namespace,
            track_name,
        },
    )
}

fn fetch_params() -> impl Strategy<Value = FetchParams> {
    prop_oneof![
        (
            draft18_track_namespace(),
            track_name(),
            location(draft18_integer),
            location(draft18_integer),
        )
            .prop_map(
                |(track_namespace, track_name, start_location, end_location)| {
                    FetchParams::Standalone {
                        track_namespace,
                        track_name,
                        start_location,
                        end_location,
                    }
                }
            ),
        (vi64(), vi64()).prop_map(|(joining_request_id, joining_start)| {
            FetchParams::RelativeJoining {
                joining_request_id,
                joining_start,
            }
        }),
        (vi64(), vi64()).prop_map(|(joining_request_id, joining_start)| {
            FetchParams::AbsoluteJoining {
                joining_request_id,
                joining_start,
            }
        }),
    ]
}

prop_compose! {
    pub(crate) fn draft18_fetch()(
        request_id in vi64(),
        subscriber_priority in any::<u8>(),
        group_order in group_order(),
        fetch_params in fetch_params(),
        authorization_tokens in authorization_tokens(draft18_integer),
        fill_timeout in option::of(vi64()),
        trace_context in trace_context(),
    ) -> Fetch {
        Fetch {
            request_id,
            subscriber_priority,
            group_order,
            fetch_params,
            authorization_tokens,
            fill_timeout,
            trace_context,
range_filters: Default::default(),
        }
    }
}

fn track_properties() -> impl Strategy<Value = TrackProperties> {
    let checked = [
        IMMUTABLE_PROPERTIES,
        DEFAULT_PUBLISHER_PRIORITY,
        DEFAULT_PUBLISHER_GROUP_ORDER,
        DYNAMIC_GROUPS,
    ];
    let other = prop_oneof![0..64u64, vi64()]
        .prop_filter("a type without a value check", move |key| {
            !checked.contains(key)
        })
        .prop_flat_map(|key| {
            let value = if key % 2 == 0 {
                vi64().prop_map(VariantType::Even).boxed()
            } else {
                token_value().prop_map(VariantType::Odd).boxed()
            };
            value.prop_map(move |value| KeyValuePair { key, value })
        });
    let even = |key: u64, values: BoxedStrategy<u64>| {
        option::of(values.prop_map(move |value| KeyValuePair {
            key,
            value: VariantType::Even(value),
        }))
    };
    (
        vec(other, 0..4),
        even(
            DEFAULT_PUBLISHER_PRIORITY,
            prop_oneof![Just(0u64), Just(255), 0..=255u64].boxed(),
        ),
        even(DEFAULT_PUBLISHER_GROUP_ORDER, (1..=2u64).boxed()),
        even(DYNAMIC_GROUPS, (0..=1u64).boxed()),
    )
        .prop_map(|(mut pairs, priority, group_order, dynamic_groups)| {
            pairs.extend(
                [priority, group_order, dynamic_groups]
                    .into_iter()
                    .flatten(),
            );
            TrackProperties::from_pairs(pairs)
        })
}

fn content_exists() -> impl Strategy<Value = ContentExists> {
    prop_oneof![
        Just(ContentExists::False),
        location(draft18_integer).prop_map(|location| ContentExists::True { location }),
    ]
}

prop_compose! {
    pub(crate) fn draft18_publish()(
        request_id in vi64(),
        track_namespace_tuple in draft18_track_namespace(),
        track_name in track_name(),
        track_alias in vi64(),
        content_exists in content_exists(),
        forward in any::<bool>(),
        authorization_tokens in authorization_tokens(draft18_integer),
        track_properties in track_properties(),
        trace_context in trace_context(),
    ) -> Publish {
        Publish {
            request_id,
            track_namespace_tuple,
            track_name,
            track_alias,
            content_exists,
            forward,
            authorization_tokens,
            track_properties,
            trace_context,
        }
    }
}

fn cross_draft_integer() -> BoxedStrategy<u64> {
    const DRAFT_EDGES: [u64; 5] = [0, (1 << 62) - 1, 1 << 62, u64::MAX - 1, u64::MAX];
    prop_oneof![varint(), vi64(), proptest::sample::select(&DRAFT_EDGES[..])].boxed()
}

const MAX_NAMESPACE_FIELDS: usize = 32;
const MAX_NAME_BYTES: usize = 4096;

fn cross_draft_track_namespace() -> impl Strategy<Value = Vec<Vec<u8>>> {
    prop_oneof![
        Just(0usize),
        Just(1),
        Just(MAX_NAMESPACE_FIELDS),
        Just(MAX_NAMESPACE_FIELDS + 1),
        0..=MAX_NAMESPACE_FIELDS + 1,
    ]
    .prop_flat_map(|count| {
        (
            vec(name_bytes(1..=16), count),
            option::of(any::<proptest::sample::Index>()),
            option::of((
                any::<proptest::sample::Index>(),
                MAX_NAME_BYTES - 1..=MAX_NAME_BYTES + 1,
            )),
        )
    })
    .prop_map(|(mut namespace, emptied, filled)| {
        if namespace.is_empty() {
            return namespace;
        }
        if let Some(index) = emptied {
            let emptied = index.index(namespace.len());
            namespace[emptied].clear();
        }
        if let Some((index, total)) = filled {
            let used: usize = namespace.iter().map(Vec::len).sum();
            let filled = index.index(namespace.len());
            namespace[filled].extend(b"n".repeat(total.saturating_sub(used)));
        }
        namespace
    })
}

fn cross_draft_full_track_name() -> impl Strategy<Value = (TrackNamespace, TrackName)> {
    cross_draft_track_namespace().prop_flat_map(|namespace| {
        let used: usize = namespace.iter().map(Vec::len).sum();
        let at_limit =
            move |offset: usize| b"n".repeat((MAX_NAME_BYTES - 1 + offset).saturating_sub(used));
        let name = prop_oneof![
            name_bytes(0..=16).boxed(),
            (0..=2usize).prop_map(at_limit).boxed(),
        ];
        (
            Just(TrackNamespace::from(namespace)),
            name.prop_map(TrackName::from),
        )
    })
}

fn cross_draft_filter_type() -> impl Strategy<Value = FilterType> {
    prop_oneof![
        Just(FilterType::LargestObject),
        Just(FilterType::NextGroupStart),
        location(cross_draft_integer).prop_map(|location| FilterType::AbsoluteStart { location }),
        location(cross_draft_integer).prop_flat_map(|location| {
            prop_oneof![group_near(location.group_id).boxed(), cross_draft_integer()].prop_map(
                move |end_group| FilterType::AbsoluteRange {
                    location,
                    end_group,
                },
            )
        }),
    ]
}

prop_compose! {
    pub(crate) fn cross_draft_subscribe()(
        request_id in cross_draft_integer(),
        (track_namespace, track_name) in cross_draft_full_track_name(),
        subscriber_priority in any::<u8>(),
        group_order in group_order(),
        forward in any::<bool>(),
        filter_type in cross_draft_filter_type(),
        authorization_tokens in authorization_tokens(cross_draft_integer),
        delivery_timeout in option::of(cross_draft_integer()),
        rendezvous_timeout in option::of(cross_draft_integer()),
        new_group_request in option::of(cross_draft_integer()),
        trace_context in trace_context(),
    ) -> Subscribe {
        Subscribe {
            request_id,
            track_namespace,
            track_name,
            subscriber_priority,
            group_order,
            forward,
            filter_type,
            authorization_tokens,
            delivery_timeout,
            rendezvous_timeout,
            new_group_request,
            trace_context,
range_filters: Default::default(),
        }
    }
}

prop_compose! {
    pub(crate) fn cross_draft_subscribe_namespace()(
        request_id in cross_draft_integer(),
        track_namespace_prefix in cross_draft_track_namespace().prop_map(TrackNamespace::from),
        authorization_token in authorization_tokens(cross_draft_integer),
        trace_context in trace_context(),
    ) -> SubscribeNamespace {
        SubscribeNamespace {
            request_id,
            track_namespace_prefix,
            authorization_token,
            trace_context,
        }
    }
}

prop_compose! {
    pub(crate) fn cross_draft_publish_namespace()(
        request_id in cross_draft_integer(),
        track_namespace in cross_draft_track_namespace().prop_map(TrackNamespace::from),
        authorization_token in authorization_tokens(cross_draft_integer),
        trace_context in trace_context(),
    ) -> PublishNamespace {
        PublishNamespace {
            request_id,
            track_namespace,
            authorization_token,
            trace_context,
        }
    }
}

fn cross_draft_track_properties() -> impl Strategy<Value = TrackProperties> {
    (
        track_properties(),
        option::of(group_order()),
        option::of(option::of(cross_draft_integer())),
        option::of(option::of(cross_draft_integer())),
    )
        .prop_map(
            |(mut properties, group_order, delivery_timeout, max_cache_duration)| {
                if let Some(group_order) = group_order {
                    properties.set_group_order(Some(group_order));
                }
                if let Some(delivery_timeout) = delivery_timeout {
                    properties.set_delivery_timeout(delivery_timeout);
                }
                if let Some(max_cache_duration) = max_cache_duration {
                    properties.set_max_cache_duration(max_cache_duration);
                }
                properties
            },
        )
}

prop_compose! {
    pub(crate) fn cross_draft_publish()(
        request_id in cross_draft_integer(),
        (track_namespace_tuple, track_name) in cross_draft_full_track_name(),
        track_alias in cross_draft_integer(),
        content_exists in prop_oneof![
            Just(ContentExists::False),
            location(cross_draft_integer).prop_map(|location| ContentExists::True { location }),
        ],
        forward in any::<bool>(),
        authorization_tokens in authorization_tokens(cross_draft_integer),
        track_properties in cross_draft_track_properties(),
        trace_context in trace_context(),
    ) -> Publish {
        Publish {
            request_id,
            track_namespace_tuple,
            track_name,
            track_alias,
            content_exists,
            forward,
            authorization_tokens,
            track_properties,
            trace_context,
        }
    }
}

fn cross_draft_reason_phrase() -> impl Strategy<Value = String> {
    prop_oneof![
        reason_phrase(),
        (
            1020..=1025usize,
            proptest::sample::select(&["", "é", "あ", "😀"][..]),
        )
            .prop_map(|(ascii, tail)| "r".repeat(ascii) + tail),
    ]
}

pub(crate) fn cross_draft_publish_done() -> impl Strategy<Value = (PublishDoneCode, u64, String)> {
    (
        publish_done_code(),
        cross_draft_integer(),
        cross_draft_reason_phrase(),
    )
}

fn cross_draft_fetch_params() -> impl Strategy<Value = FetchParams> {
    prop_oneof![
        (
            cross_draft_full_track_name(),
            location(cross_draft_integer),
            location(cross_draft_integer),
        )
            .prop_map(
                |((track_namespace, track_name), start_location, end_location)| {
                    FetchParams::Standalone {
                        track_namespace,
                        track_name,
                        start_location,
                        end_location,
                    }
                }
            ),
        (cross_draft_integer(), cross_draft_integer()).prop_map(
            |(joining_request_id, joining_start)| FetchParams::RelativeJoining {
                joining_request_id,
                joining_start,
            }
        ),
        (cross_draft_integer(), cross_draft_integer()).prop_map(
            |(joining_request_id, joining_start)| FetchParams::AbsoluteJoining {
                joining_request_id,
                joining_start,
            }
        ),
    ]
}

prop_compose! {
    pub(crate) fn cross_draft_fetch()(
        request_id in cross_draft_integer(),
        subscriber_priority in any::<u8>(),
        group_order in group_order(),
        fetch_params in cross_draft_fetch_params(),
        authorization_tokens in authorization_tokens(cross_draft_integer),
        fill_timeout in option::of(cross_draft_integer()),
        trace_context in trace_context(),
    ) -> Fetch {
        Fetch {
            request_id,
            subscriber_priority,
            group_order,
            fetch_params,
            authorization_tokens,
            fill_timeout,
            trace_context,
range_filters: Default::default(),
        }
    }
}

pub(crate) const FILTER_KINDS: [FilterKind; 5] = [
    FilterKind::SubgroupId,
    FilterKind::ObjectId,
    FilterKind::PublisherPriority,
    FilterKind::ObjectProperty,
    FilterKind::TrackProperty,
];

/// Small values so that ranges and objects meet, and the edges.
pub(crate) fn number() -> impl Strategy<Value = u64> {
    prop_oneof![
        4 => 0u64..8,
        1 => 253u64..258,
        1 => select(vec![u64::MAX - 1, u64::MAX]),
        1 => any::<u64>(),
    ]
}

fn priority() -> impl Strategy<Value = u64> {
    prop_oneof![0u64..8, 250u64..=255]
}

fn target() -> impl Strategy<Value = FilterTarget> {
    let property_type = || select(vec![2u64, 0x0C, 0x4000]);
    prop_oneof![
        Just(FilterTarget::SubgroupId),
        Just(FilterTarget::ObjectId),
        Just(FilterTarget::PublisherPriority),
        property_type().prop_map(FilterTarget::ObjectProperty),
        property_type().prop_map(FilterTarget::TrackProperty),
    ]
}

/// Sorted bounds paired up; a bound left over starts an open range.
fn ranges(
    bound: impl Strategy<Value = u64>,
    open_end: u64,
) -> impl Strategy<Value = Vec<RangeInclusive<u64>>> {
    vec(bound, 1..6).prop_map(move |mut bounds| {
        bounds.sort_unstable();
        bounds
            .chunks(2)
            .map(|pair| pair[0]..=pair.get(1).copied().unwrap_or(open_end))
            .collect()
    })
}

pub(crate) fn range_filter() -> impl Strategy<Value = RangeFilter> {
    (select(vec![0u8, 1, 2, 255]), target()).prop_flat_map(|(set_id, target)| {
        let ranges = match target {
            FilterTarget::PublisherPriority => ranges(priority(), 255).boxed(),
            _ => ranges(number(), u64::MAX).boxed(),
        };
        ranges.prop_map(move |ranges| RangeFilter::new(set_id, target, ranges).unwrap())
    })
}

/// Filters no two of which repeat a (SetID, target).
pub(crate) fn range_filter_list() -> impl Strategy<Value = Vec<RangeFilter>> {
    vec(range_filter(), 0..5).prop_map(|filters| {
        let mut unique: Vec<RangeFilter> = Vec::new();
        for filter in filters {
            if !unique
                .iter()
                .any(|other| (other.set_id(), other.target()) == (filter.set_id(), filter.target()))
            {
                unique.push(filter);
            }
        }
        unique
    })
}

/// The filters SUBSCRIBE and FETCH take.
pub(crate) fn object_range_filters() -> impl Strategy<Value = RangeFilters> {
    range_filter_list().prop_map(|mut filters| {
        filters.retain(|filter| filter.target().kind() != FilterKind::TrackProperty);
        RangeFilters::new(filters).unwrap()
    })
}

pub(crate) fn range_filter_update() -> impl Strategy<Value = RangeFilterUpdate> {
    (
        range_filter_list(),
        vec(select(FILTER_KINDS.to_vec()), 0..3),
    )
        .prop_map(|(filters, removed)| {
            let changes = removed
                .into_iter()
                .map(RangeFilterChange::Remove)
                .chain(filters.into_iter().map(RangeFilterChange::Set))
                .collect();
            RangeFilterUpdate::new(changes).unwrap()
        })
}
