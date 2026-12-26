use crate::modules::moqt::version::draft18::Revision;
use std::fmt::Debug;
use std::io::Cursor;

use bytes::{Bytes, BytesMut};
use proptest::prelude::*;

use super::draft14::error_codes::{publish_done_code_from_wire, publish_done_code_to_wire};
use super::draft18::messages::{
    Message, decode_message, encode_fetch, encode_publish, encode_publish_done,
    encode_publish_namespace, encode_subscribe, encode_subscribe_namespace, encode_track_status,
    take_message,
};
use crate::modules::extensions::name_reader::MAX_REASON_PHRASE_LENGTH;
use crate::modules::moqt::control_plane::control_messages::messages::{
    fetch::{Fetch, FetchParams},
    parameters::{
        authorization_token::AuthorizationToken, content_exists::ContentExists,
        filter_type::FilterType, group_order::GroupOrder, location::Location,
        track_properties::TrackProperties,
    },
    publish::Publish,
    publish_done::PublishDone,
    publish_namespace::PublishNamespace,
    subscribe::Subscribe,
    subscribe_namespace::SubscribeNamespace,
};
use crate::modules::moqt::control_plane::error_codes::PublishDoneCode;
use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::test_support::control_message_strategies::{
    cross_draft_fetch, cross_draft_publish, cross_draft_publish_done,
    cross_draft_publish_namespace, cross_draft_subscribe, cross_draft_subscribe_namespace,
};

type Done = (PublishDoneCode, u64, String);

struct Draft<M> {
    name: &'static str,
    encode: fn(&M) -> anyhow::Result<Bytes>,
    decode: fn(Bytes) -> anyhow::Result<M>,
    expresses: fn(&M) -> bool,
    carries: fn(&M) -> M,
}

fn hop<M: PartialEq + Debug>(draft: &Draft<M>, message: &M) -> Result<Option<M>, TestCaseError> {
    let encoded = (draft.encode)(message);
    prop_assert_eq!(
        encoded.is_ok(),
        (draft.expresses)(message),
        "{} encoded {:?} into {:?}",
        draft.name,
        message,
        encoded,
    );
    let Ok(bytes) = encoded else {
        return Ok(None);
    };
    let received = (draft.decode)(bytes)
        .map_err(|error| TestCaseError::fail(format!("{} receiver: {error:#}", draft.name)))?;
    prop_assert_eq!(&received, &(draft.carries)(message), "over {}", draft.name);
    Ok(Some(received))
}

fn crosses_both_ways<M: PartialEq + Debug>(
    message: &M,
    draft14: Draft<M>,
    draft18: Draft<M>,
    draft23: Draft<M>,
) -> Result<(), TestCaseError> {
    let drafts = [draft14, draft18, draft23];
    for from in &drafts {
        if let Some(received) = hop(from, message)? {
            for to in drafts.iter().filter(|to| to.name != from.name) {
                hop(to, &received)?;
            }
        }
    }
    Ok(())
}

fn draft14_expresses(integers: &[u64]) -> bool {
    integers.iter().all(|integer| *integer < 1 << 62)
}

const MAX_NAMESPACE_FIELDS: usize = 32;
const MAX_NAME_BYTES: usize = 4096;

fn namespace_bytes(namespace: &TrackNamespace) -> usize {
    namespace.fields().iter().map(Bytes::len).sum()
}

fn full_track_name_fits(namespace: &TrackNamespace, name: &TrackName) -> bool {
    namespace_bytes(namespace) + name.as_bytes().len() <= MAX_NAME_BYTES
}

fn draft14_expresses_namespace(namespace: &TrackNamespace) -> bool {
    (1..=MAX_NAMESPACE_FIELDS).contains(&namespace.fields().len())
        && namespace_bytes(namespace) <= MAX_NAME_BYTES
}

fn draft18_expresses_namespace(namespace: &TrackNamespace) -> bool {
    namespace.fields().len() <= MAX_NAMESPACE_FIELDS
        && !namespace.fields().iter().any(Bytes::is_empty)
        && namespace_bytes(namespace) <= MAX_NAME_BYTES
}

fn token_integers(tokens: &[AuthorizationToken]) -> Vec<u64> {
    tokens
        .iter()
        .flat_map(|token| match token {
            AuthorizationToken::Register {
                token_alias,
                token_type,
                ..
            } => vec![*token_alias, *token_type],
            AuthorizationToken::Delete { token_alias }
            | AuthorizationToken::UseAlias { token_alias } => vec![*token_alias],
            AuthorizationToken::UseValue { token_type, .. } => vec![*token_type],
        })
        .collect()
}

fn location_integers(location: &Location) -> [u64; 2] {
    [location.group_id, location.object_id]
}

fn cut_reason(reason: &str) -> String {
    let end = reason
        .char_indices()
        .map(|(start, character)| start + character.len_utf8())
        .take_while(|end| *end <= MAX_REASON_PHRASE_LENGTH as usize)
        .last()
        .unwrap_or(0);
    reason[..end].to_string()
}

fn draft14_decode<M>(
    decode: fn(&mut Cursor<&[u8]>) -> anyhow::Result<M>,
    bytes: &[u8],
) -> anyhow::Result<M> {
    let mut cursor = Cursor::new(bytes);
    let message = decode(&mut cursor)?;
    anyhow::ensure!(
        cursor.position() == bytes.len() as u64,
        "bytes after the message"
    );
    Ok(message)
}

/// The request stream codec's revision for the const argument of its drafts.
const fn revision(draft23: bool) -> Revision {
    if draft23 {
        Revision::Draft23
    } else {
        Revision::Draft18
    }
}

const fn name(draft23: bool) -> &'static str {
    if draft23 { "draft-23" } else { "draft-18" }
}

fn request_stream_decode<const DRAFT23: bool>(bytes: Bytes) -> anyhow::Result<Message> {
    let mut framed = BytesMut::from(&bytes[..]);
    let (message_type, payload) =
        take_message(revision(DRAFT23), &mut framed).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(framed.is_empty(), "bytes after the message");
    decode_message(revision(DRAFT23), message_type, payload).map_err(anyhow::Error::msg)
}

fn filter_integers(filter: &FilterType) -> Vec<u64> {
    match filter {
        FilterType::LargestObject | FilterType::NextGroupStart => vec![],
        FilterType::AbsoluteStart { location } => location_integers(location).to_vec(),
        FilterType::AbsoluteRange {
            location,
            end_group,
        } => [location.group_id, location.object_id, *end_group].to_vec(),
    }
}

fn draft14_expresses_subscribe(subscribe: &Subscribe) -> bool {
    let mut integers = vec![subscribe.request_id];
    integers.extend(filter_integers(&subscribe.filter_type));
    integers.extend(token_integers(&subscribe.authorization_tokens));
    integers.extend(subscribe.delivery_timeout);
    draft14_expresses_namespace(&subscribe.track_namespace)
        && full_track_name_fits(&subscribe.track_namespace, &subscribe.track_name)
        && draft14_expresses(&integers)
}

fn draft14_subscribe() -> Draft<Subscribe> {
    Draft {
        name: "draft-14",
        encode: |subscribe| Ok(subscribe.encode()?.freeze()),
        decode: |bytes| draft14_decode(Subscribe::decode, &bytes),
        expresses: draft14_expresses_subscribe,
        carries: |subscribe| Subscribe {
            new_group_request: None,
            rendezvous_timeout: None,
            ..subscribe.clone()
        },
    }
}

fn request_stream_subscribe<const DRAFT23: bool>() -> Draft<Subscribe> {
    Draft {
        name: name(DRAFT23),
        encode: |subscribe| Ok(encode_subscribe(revision(DRAFT23), subscribe)?.freeze()),
        decode: |bytes| match request_stream_decode::<DRAFT23>(bytes)? {
            Message::Subscribe(subscribe, _) => Ok(subscribe),
            message => anyhow::bail!("decoded {message:?}"),
        },
        expresses: |subscribe| {
            draft18_expresses_namespace(&subscribe.track_namespace)
                && full_track_name_fits(&subscribe.track_namespace, &subscribe.track_name)
                && !matches!(
                    subscribe.filter_type,
                    FilterType::AbsoluteRange { location, end_group } if end_group < location.group_id
                )
        },
        carries: Subscribe::clone,
    }
}

fn request_stream_track_status<const DRAFT23: bool>() -> Draft<Subscribe> {
    Draft {
        name: name(DRAFT23),
        encode: |track_status| Ok(encode_track_status(revision(DRAFT23), track_status)?.freeze()),
        decode: |bytes| match request_stream_decode::<DRAFT23>(bytes)? {
            Message::TrackStatus(track_status) => Ok(track_status),
            message => anyhow::bail!("decoded {message:?}"),
        },
        expresses: |track_status| {
            draft18_expresses_namespace(&track_status.track_namespace)
                && full_track_name_fits(&track_status.track_namespace, &track_status.track_name)
        },
        carries: |track_status| Subscribe {
            request_id: track_status.request_id,
            track_namespace: track_status.track_namespace.clone(),
            track_name: track_status.track_name.clone(),
            subscriber_priority: 128,
            group_order: GroupOrder::Publisher,
            forward: true,
            filter_type: FilterType::AbsoluteStart {
                location: Location {
                    group_id: 0,
                    object_id: 0,
                },
            },
            authorization_tokens: track_status.authorization_tokens.clone(),
            delivery_timeout: None,
            rendezvous_timeout: None,
            new_group_request: None,
            trace_context: None,
            range_filters: Default::default(),
        },
    }
}

fn draft14_subscribe_namespace() -> Draft<SubscribeNamespace> {
    Draft {
        name: "draft-14",
        encode: |message| Ok(message.encode()?.freeze()),
        decode: |bytes| draft14_decode(SubscribeNamespace::decode, &bytes),
        expresses: |message| {
            let mut integers = vec![message.request_id];
            integers.extend(token_integers(&message.authorization_token));
            draft14_expresses_namespace(&message.track_namespace_prefix)
                && draft14_expresses(&integers)
        },
        carries: SubscribeNamespace::clone,
    }
}

fn request_stream_subscribe_namespace<const DRAFT23: bool>() -> Draft<SubscribeNamespace> {
    Draft {
        name: name(DRAFT23),
        encode: |message| Ok(encode_subscribe_namespace(revision(DRAFT23), message)?.freeze()),
        decode: |bytes| match request_stream_decode::<DRAFT23>(bytes)? {
            Message::SubscribeNamespace(message) => Ok(message),
            message => anyhow::bail!("decoded {message:?}"),
        },
        expresses: |message| draft18_expresses_namespace(&message.track_namespace_prefix),
        carries: SubscribeNamespace::clone,
    }
}

fn draft14_publish_namespace() -> Draft<PublishNamespace> {
    Draft {
        name: "draft-14",
        encode: |message| Ok(message.encode()?.freeze()),
        decode: |bytes| draft14_decode(PublishNamespace::decode, &bytes),
        expresses: |message| {
            let mut integers = vec![message.request_id];
            integers.extend(token_integers(&message.authorization_token));
            draft14_expresses_namespace(&message.track_namespace) && draft14_expresses(&integers)
        },
        carries: PublishNamespace::clone,
    }
}

fn request_stream_publish_namespace<const DRAFT23: bool>() -> Draft<PublishNamespace> {
    Draft {
        name: name(DRAFT23),
        encode: |message| Ok(encode_publish_namespace(revision(DRAFT23), message)?.freeze()),
        decode: |bytes| match request_stream_decode::<DRAFT23>(bytes)? {
            Message::PublishNamespace(message) => Ok(message),
            message => anyhow::bail!("decoded {message:?}"),
        },
        expresses: |message| draft18_expresses_namespace(&message.track_namespace),
        carries: PublishNamespace::clone,
    }
}

fn draft14_expresses_publish(publish: &Publish) -> bool {
    let mut integers = vec![publish.request_id, publish.track_alias];
    if let ContentExists::True { location } = &publish.content_exists {
        integers.extend(location_integers(location));
    }
    integers.extend(token_integers(&publish.authorization_tokens));
    integers.extend(publish.track_properties.delivery_timeout());
    integers.extend(publish.track_properties.max_cache_duration());
    draft14_expresses_namespace(&publish.track_namespace_tuple)
        && full_track_name_fits(&publish.track_namespace_tuple, &publish.track_name)
        && draft14_expresses(&integers)
}

fn draft14_publish() -> Draft<Publish> {
    Draft {
        name: "draft-14",
        encode: |publish| Ok(publish.encode()?.freeze()),
        decode: |bytes| draft14_decode(Publish::decode, &bytes),
        expresses: draft14_expresses_publish,
        carries: |publish| {
            let sent = &publish.track_properties;
            let mut track_properties = TrackProperties::default();
            track_properties
                .set_group_order(Some(sent.group_order().unwrap_or(GroupOrder::Ascending)));
            track_properties.set_delivery_timeout(sent.delivery_timeout());
            track_properties.set_max_cache_duration(sent.max_cache_duration());
            Publish {
                track_properties,
                ..publish.clone()
            }
        },
    }
}

fn request_stream_publish<const DRAFT23: bool>() -> Draft<Publish> {
    Draft {
        name: name(DRAFT23),
        encode: |publish| Ok(encode_publish(revision(DRAFT23), publish, None)?.freeze()),
        decode: |bytes| match request_stream_decode::<DRAFT23>(bytes)? {
            Message::Publish { publish, .. } => Ok(publish),
            message => anyhow::bail!("decoded {message:?}"),
        },
        expresses: |publish| {
            draft18_expresses_namespace(&publish.track_namespace_tuple)
                && full_track_name_fits(&publish.track_namespace_tuple, &publish.track_name)
        },
        carries: Publish::clone,
    }
}

fn draft14_publish_done() -> Draft<Done> {
    Draft {
        name: "draft-14",
        encode: |(code, stream_count, reason)| {
            let done = PublishDone::new(
                0,
                publish_done_code_to_wire(*code),
                *stream_count,
                reason.clone(),
            );
            Ok(done.encode()?.freeze())
        },
        decode: |bytes| {
            let done = draft14_decode(PublishDone::decode, &bytes)?;
            let code = publish_done_code_from_wire(done.status_code)
                .ok_or_else(|| anyhow::anyhow!("unknown status code {}", done.status_code))?;
            Ok((code, done.stream_count, done.error_reason))
        },
        expresses: |(_, stream_count, _)| draft14_expresses(&[*stream_count]),
        carries: |(code, stream_count, reason)| {
            let code = match code {
                PublishDoneCode::UpdateFailed | PublishDoneCode::ExcessiveLoad => {
                    PublishDoneCode::InternalError
                }
                code => *code,
            };
            (code, *stream_count, cut_reason(reason))
        },
    }
}

fn request_stream_publish_done<const DRAFT23: bool>() -> Draft<Done> {
    Draft {
        name: name(DRAFT23),
        encode: |(code, stream_count, reason)| {
            Ok(encode_publish_done(revision(DRAFT23), *code, *stream_count, reason)?.freeze())
        },
        decode: |bytes| match request_stream_decode::<DRAFT23>(bytes)? {
            Message::PublishDone(done) => Ok((done.code, done.stream_count, done.reason)),
            message => anyhow::bail!("decoded {message:?}"),
        },
        expresses: |_| true,
        carries: |(code, stream_count, reason)| {
            // draft-23 has no SUBSCRIPTION_ENDED.
            let code = match code {
                PublishDoneCode::SubscriptionEnded if DRAFT23 => PublishDoneCode::TrackEnded,
                code => *code,
            };
            (code, *stream_count, cut_reason(reason))
        },
    }
}

fn fetch_name(fetch: &Fetch) -> Option<(&TrackNamespace, &TrackName)> {
    match &fetch.fetch_params {
        FetchParams::Standalone {
            track_namespace,
            track_name,
            ..
        } => Some((track_namespace, track_name)),
        FetchParams::RelativeJoining { .. } | FetchParams::AbsoluteJoining { .. } => None,
    }
}

fn draft14_expresses_fetch(fetch: &Fetch) -> bool {
    let mut integers = vec![fetch.request_id];
    match &fetch.fetch_params {
        FetchParams::Standalone {
            start_location,
            end_location,
            ..
        } => {
            integers.extend(location_integers(start_location));
            integers.extend(location_integers(end_location));
        }
        FetchParams::RelativeJoining {
            joining_request_id,
            joining_start,
        }
        | FetchParams::AbsoluteJoining {
            joining_request_id,
            joining_start,
        } => integers.extend([*joining_request_id, *joining_start]),
    }
    integers.extend(token_integers(&fetch.authorization_tokens));
    fetch_name(fetch).is_none_or(|(namespace, name)| {
        draft14_expresses_namespace(namespace) && full_track_name_fits(namespace, name)
    }) && draft14_expresses(&integers)
}

fn draft14_fetch() -> Draft<Fetch> {
    Draft {
        name: "draft-14",
        encode: |fetch| Ok(fetch.encode()?.freeze()),
        decode: |bytes| draft14_decode(Fetch::decode, &bytes),
        expresses: draft14_expresses_fetch,
        carries: |fetch| Fetch {
            fill_timeout: None,
            ..fetch.clone()
        },
    }
}

fn request_stream_fetch<const DRAFT23: bool>() -> Draft<Fetch> {
    Draft {
        name: name(DRAFT23),
        encode: |fetch| Ok(encode_fetch(revision(DRAFT23), fetch)?.freeze()),
        decode: |bytes| match request_stream_decode::<DRAFT23>(bytes)? {
            Message::Fetch(fetch) => Ok(fetch),
            message => anyhow::bail!("decoded {message:?}"),
        },
        expresses: |fetch| {
            let (namespace, name) = fetch_name(fetch)
                .map(|(namespace, name)| (namespace.clone(), name.clone()))
                .unwrap_or_default();
            draft18_expresses_namespace(&namespace)
                && full_track_name_fits(&namespace, &name)
                // draft-23 has no Joining FETCH, and no range that ends in a
                // group before the one it starts in.
                && (!DRAFT23
                    || matches!(
                        fetch.fetch_params,
                        FetchParams::Standalone { start_location, end_location, .. }
                            if end_location.group_id >= start_location.group_id
                    ))
        },
        carries: |fetch| Fetch {
            group_order: match fetch.group_order {
                GroupOrder::Publisher => GroupOrder::Ascending,
                order => order,
            },
            ..fetch.clone()
        },
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn a_subscribe_crosses_between_drafts(message in cross_draft_subscribe()) {
        // Act / Assert
        crosses_both_ways(&message, draft14_subscribe(), request_stream_subscribe::<false>(), request_stream_subscribe::<true>())?;
    }

    #[test]
    fn a_track_status_crosses_between_drafts(message in cross_draft_subscribe()) {
        // Act / Assert
        crosses_both_ways(&message, draft14_subscribe(), request_stream_track_status::<false>(), request_stream_track_status::<true>())?;
    }

    #[test]
    fn a_subscribe_namespace_crosses_between_drafts(message in cross_draft_subscribe_namespace()) {
        // Act / Assert
        crosses_both_ways(&message, draft14_subscribe_namespace(), request_stream_subscribe_namespace::<false>(), request_stream_subscribe_namespace::<true>())?;
    }

    #[test]
    fn a_publish_namespace_crosses_between_drafts(message in cross_draft_publish_namespace()) {
        // Act / Assert
        crosses_both_ways(&message, draft14_publish_namespace(), request_stream_publish_namespace::<false>(), request_stream_publish_namespace::<true>())?;
    }

    #[test]
    fn a_publish_crosses_between_drafts(message in cross_draft_publish()) {
        // Act / Assert
        crosses_both_ways(&message, draft14_publish(), request_stream_publish::<false>(), request_stream_publish::<true>())?;
    }

    #[test]
    fn a_publish_done_crosses_between_drafts(message in cross_draft_publish_done()) {
        // Act / Assert
        crosses_both_ways(&message, draft14_publish_done(), request_stream_publish_done::<false>(), request_stream_publish_done::<true>())?;
    }

    #[test]
    fn a_fetch_crosses_between_drafts(message in cross_draft_fetch()) {
        // Act / Assert
        crosses_both_ways(&message, draft14_fetch(), request_stream_fetch::<false>(), request_stream_fetch::<true>())?;
    }
}
