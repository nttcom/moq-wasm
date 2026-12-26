use bytes::{Buf, BufMut, Bytes, BytesMut};

mod draft23;
pub(super) use draft23::fetch_range;

use super::{
    Revision,
    codec::{
        CloseCode, DecodeError, get_full_track_name, get_key_value_pairs, get_location,
        get_reason_phrase, get_track_namespace, get_u8, get_vi64, put_full_track_name,
        put_key_value_pairs, put_location, put_reason_phrase, put_track_namespace,
        put_track_properties, put_vi64, take,
    },
    error_codes::{
        publish_done_code_from_wire, publish_done_code_to_wire, request_error_code_from_wire,
        request_error_code_to_wire,
    },
    parameters::{
        AUTHORIZATION_TOKEN, EXPIRES, FILL_TIMEOUT, FORWARD, GROUP_ORDER, LARGEST_OBJECT,
        LocationFilter, NEW_GROUP_REQUEST, OBJECT_DELIVERY_TIMEOUT, Parameter, RENDEZVOUS_TIMEOUT,
        SUBGROUP_DELIVERY_TIMEOUT, SUBSCRIBER_PRIORITY, SUBSCRIPTION_FILTER, TRACE_CONTEXT,
        TRACK_NAMESPACE_PREFIX, decode_token, encode_token, get_parameters, put_parameters,
    },
};
use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::{
    RangeFilterChange, RangeFilterUpdate, RangeFilters,
};
use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
use crate::modules::moqt::control_plane::{
    control_messages::key_value_pair::{KeyValuePair, VariantType},
    control_messages::messages::{
        fetch::{Fetch, FetchParams},
        fetch_ok::FetchOk,
        parameters::{
            authorization_token::AuthorizationToken,
            content_exists::ContentExists,
            filter_type::FilterType,
            group_order::GroupOrder,
            location::Location,
            trace_context::TraceContext,
            track_properties::{
                DEFAULT_PUBLISHER_GROUP_ORDER, DEFAULT_PUBLISHER_PRIORITY as PRIORITY_PROPERTY,
                DYNAMIC_GROUPS, IMMUTABLE_PROPERTIES, TrackProperties,
            },
        },
        publish::Publish,
        publish_namespace::PublishNamespace,
        publish_ok::PublishOk,
        subscribe::Subscribe,
        subscribe_namespace::SubscribeNamespace,
        subscribe_ok::SubscribeOk,
        subscribe_update::SubscribeUpdate,
    },
    enums::RequestRejection,
    error_codes::{PublishDoneCode, RequestErrorCode},
    redirect::Redirect,
};
use crate::modules::moqt::domains::fetch_range::{last_object, response_end_location};
use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::moqt::version::Version;

pub(crate) const SETUP: u64 = 0x2F00;
pub(crate) const GOAWAY: u64 = 0x10;
pub(crate) const SUBSCRIBE: u64 = 0x3;
pub(crate) const SUBSCRIBE_OK: u64 = 0x4;
pub(crate) const PUBLISH: u64 = 0x1D;
/// Table 5 still lists PUBLISH_OK; the changelog made it a REQUEST_OK
/// alias, so it is only accepted.
const PUBLISH_OK: u64 = 0x1E;
pub(crate) const PUBLISH_DONE: u64 = 0xB;
pub(crate) const FETCH: u64 = 0x16;
pub(crate) const FETCH_OK: u64 = 0x18;
pub(crate) const TRACK_STATUS: u64 = 0xD;
pub(crate) const PUBLISH_NAMESPACE: u64 = 0x6;
pub(crate) const SUBSCRIBE_NAMESPACE: u64 = 0x50;
pub(crate) const SUBSCRIBE_TRACKS: u64 = 0x51;
pub(crate) const NAMESPACE: u64 = 0x8;
pub(crate) const NAMESPACE_DONE: u64 = 0xE;
pub(crate) const PUBLISH_BLOCKED: u64 = 0xF;
pub(crate) const REQUEST_UPDATE: u64 = 0x2;
pub(crate) const REQUEST_OK: u64 = 0x7;
pub(crate) const REQUEST_ERROR: u64 = 0x5;

const SUBSCRIBE_PARAMETERS: &[u64] = &[
    AUTHORIZATION_TOKEN,
    OBJECT_DELIVERY_TIMEOUT,
    SUBGROUP_DELIVERY_TIMEOUT,
    RENDEZVOUS_TIMEOUT,
    SUBSCRIBER_PRIORITY,
    GROUP_ORDER,
    SUBSCRIPTION_FILTER,
    FORWARD,
    NEW_GROUP_REQUEST,
    TRACE_CONTEXT,
];
const PUBLISH_PARAMETERS: &[u64] = &[
    AUTHORIZATION_TOKEN,
    EXPIRES,
    LARGEST_OBJECT,
    FORWARD,
    TRACE_CONTEXT,
];
const FETCH_PARAMETERS: &[u64] = &[
    AUTHORIZATION_TOKEN,
    SUBSCRIBER_PRIORITY,
    GROUP_ORDER,
    FILL_TIMEOUT,
    TRACE_CONTEXT,
];
const NAMESPACE_PARAMETERS: &[u64] = &[AUTHORIZATION_TOKEN, TRACE_CONTEXT];
const TRACK_STATUS_PARAMETERS: &[u64] = &[AUTHORIZATION_TOKEN];
const SUBSCRIBE_TRACKS_PARAMETERS: &[u64] = &[AUTHORIZATION_TOKEN, FORWARD, TRACE_CONTEXT];
const REQUEST_UPDATE_PARAMETERS: &[u64] = &[
    AUTHORIZATION_TOKEN,
    OBJECT_DELIVERY_TIMEOUT,
    SUBGROUP_DELIVERY_TIMEOUT,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    FORWARD,
    NEW_GROUP_REQUEST,
    TRACK_NAMESPACE_PREFIX,
];
const SUBSCRIBE_OK_PARAMETERS: &[u64] = &[EXPIRES, LARGEST_OBJECT];
const REQUEST_OK_PARAMETERS: &[u64] = &[
    OBJECT_DELIVERY_TIMEOUT,
    SUBGROUP_DELIVERY_TIMEOUT,
    SUBSCRIBER_PRIORITY,
    GROUP_ORDER,
    SUBSCRIPTION_FILTER,
    EXPIRES,
    LARGEST_OBJECT,
    FORWARD,
    NEW_GROUP_REQUEST,
];

pub(crate) const DEFAULT_PUBLISHER_PRIORITY: u8 = 128;
const MANDATORY_TRACK_PROPERTIES: std::ops::RangeInclusive<u64> = 0x4000..=0x7FFF;

const MAX_URI_LENGTH: u64 = 8192;

pub(crate) fn frame(
    revision: Revision,
    message_type: u64,
    payload: &[u8],
) -> anyhow::Result<BytesMut> {
    let length = u16::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("control message longer than 2^16-1 bytes"))?;
    let mut buf = BytesMut::new();
    put_vi64(&mut buf, message_type);
    match revision {
        Revision::Draft18 => buf.put_u16(length),
        // Every peer accepts 65535 bytes (MAX_CONTROL_MESSAGE_SIZE §9.1.8).
        Revision::Draft23 => put_vi64(&mut buf, u64::from(length)),
    }
    buf.put_slice(payload);
    Ok(buf)
}

pub(crate) fn take_message(
    revision: Revision,
    buf: &mut BytesMut,
) -> Result<(u64, Bytes), DecodeError> {
    let mut peek = &buf[..];
    let message_type = get_vi64(&mut peek)?;
    let length = match revision {
        Revision::Draft18 => peek.try_get_u16().map_err(|_| DecodeError::NeedMoreData)? as usize,
        Revision::Draft23 => u16::try_from(get_vi64(&mut peek)?).map_err(|_| {
            DecodeError::violation(
                CloseCode::FieldLengthExceeded,
                "control message longer than 65535 bytes",
            )
        })? as usize,
    };
    if peek.remaining() < length {
        return Err(DecodeError::NeedMoreData);
    }
    let header = buf.len() - peek.len();
    buf.advance(header);
    Ok((message_type, buf.split_to(length).freeze()))
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct SetupMessage {
    pub(crate) path: Option<String>,
    pub(crate) authority: Option<String>,
    pub(crate) authorization_tokens: Vec<AuthorizationToken>,
    pub(crate) implementation: Option<String>,
    pub(crate) declares_trace_context: bool,
    pub(crate) traceparent: Option<TraceContext>,
    /// draft-23 MAX_REQUEST_UPDATES of the peer, 0 for no limit. Never sent.
    pub(crate) max_request_updates: u64,
    /// draft-23 MAX_FILTER_RANGES, 0 when the endpoint allows no Range
    /// Filter.
    pub(crate) max_filter_ranges: u64,
}

const PATH_OPTION: u64 = 0x01;
const AUTHORIZATION_TOKEN_OPTION: u64 = 0x03;
const AUTHORITY_OPTION: u64 = 0x05;
const MOQT_IMPLEMENTATION_OPTION: u64 = 0x07;
const MAX_FILTER_RANGES_OPTION: u64 = 0x06;
const MAX_REQUEST_UPDATES_OPTION: u64 = 0x08;
const MAX_CONTROL_MESSAGE_SIZE_OPTION: u64 = 0x09;
/// Not in draft-18: declares the TRACE_CONTEXT Message Parameter (§3.2).
/// Same type as the draft-14 Setup Option, since Setup Options share one
/// namespace across versions (§10.3).
const TRACE_CONTEXT_OPTION: u64 = 0x1fff;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GoAwayMessage {
    pub(crate) new_session_uri: String,
    pub(crate) request_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SubscribeOkMessage {
    pub(crate) track_alias: u64,
    pub(crate) parameters: Vec<Parameter>,
    pub(crate) track_properties: TrackProperties,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FetchOkMessage {
    pub(crate) end_of_track: bool,
    pub(crate) end_location: Location,
    pub(crate) parameters: Vec<Parameter>,
    pub(crate) track_properties: TrackProperties,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RequestOkMessage {
    pub(crate) parameters: Vec<Parameter>,
    pub(crate) track_properties: TrackProperties,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RequestErrorMessage {
    pub(crate) code: RequestErrorCode,
    pub(crate) reason: String,
    /// Set exactly when `code` is REDIRECT (§10.6.2).
    pub(crate) redirect: Option<Redirect>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PublishDoneMessage {
    pub(crate) code: PublishDoneCode,
    pub(crate) stream_count: u64,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RequestUpdateMessage {
    pub(crate) request_id: u64,
    pub(crate) parameters: Vec<Parameter>,
    pub(crate) range_filters: RangeFilterUpdate,
    pub(crate) fill: Option<Box<super::served_fill::FillRequest>>,
    /// The draft-23 Parameter Types as sent, which the updated request must
    /// take (§9.5). Empty on draft-18.
    pub(crate) parameter_types: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PublishBlockedMessage {
    pub(crate) track_namespace_suffix: TrackNamespace,
    pub(crate) track_name: TrackName,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Message {
    Setup(SetupMessage),
    GoAway(GoAwayMessage),
    /// With the FILL_PARAMETERS a draft-23 SUBSCRIBE carried, boxed to keep
    /// `Message` small.
    Subscribe(Subscribe, Option<Box<super::served_fill::FillRequest>>),
    SubscribeOk(SubscribeOkMessage),
    RequestUpdate(RequestUpdateMessage),
    Publish {
        publish: Publish,
        settings: Box<PublishSettings>,
    },
    PublishDone(PublishDoneMessage),
    Fetch(Fetch),
    FetchOk(FetchOkMessage),
    TrackStatus(Subscribe),
    PublishNamespace(PublishNamespace),
    Namespace(TrackNamespace),
    NamespaceDone(TrackNamespace),
    SubscribeNamespace(SubscribeNamespace),
    SubscribeTracks {
        request: SubscribeNamespace,
        option: Box<SubscribeTracksOption>,
    },
    PublishBlocked(PublishBlockedMessage),
    /// draft-23 PUBLISH_STATE_NOTIFY, which is informative.
    PublishStateNotify,
    /// A well-formed request asking for something this endpoint does not
    /// serve, to be answered with REQUEST_ERROR.
    Refused {
        request_id: u64,
        code: RequestErrorCode,
        reason: &'static str,
    },
    /// `Refused` for a REQUEST_UPDATE, which also ends its subscription.
    RefusedUpdate {
        request_id: u64,
        code: RequestErrorCode,
        reason: &'static str,
        parameter_types: Vec<u64>,
    },
    RequestOk(RequestOkMessage),
    RequestError(RequestErrorMessage),
}

pub(crate) fn decode_message(
    revision: Revision,
    message_type: u64,
    payload: Bytes,
) -> Result<Message, DecodeError> {
    let mut buf = payload;
    let length_mismatch = || {
        DecodeError::violation(
            CloseCode::MalformedMessage,
            "control message length does not match",
        )
    };
    let decoded = match revision {
        Revision::Draft18 => decode_payload(message_type, &mut buf),
        Revision::Draft23 => draft23::decode_payload(message_type, &mut buf),
    };
    let message = decoded.map_err(|error| match error {
        DecodeError::NeedMoreData => length_mismatch(),
        violation => violation,
    })?;
    if buf.has_remaining() {
        return Err(length_mismatch());
    }
    Ok(message)
}

/// The draft-18 control messages.
fn decode_payload(message_type: u64, buf: &mut Bytes) -> Result<Message, DecodeError> {
    let revision = Revision::Draft18;
    Ok(match message_type {
        SETUP => Message::Setup(decode_setup(revision, buf)?),
        GOAWAY => Message::GoAway(decode_go_away(buf)?),
        SUBSCRIBE => {
            Message::Subscribe(decode_subscribe(revision, buf, SUBSCRIBE_PARAMETERS)?, None)
        }
        TRACK_STATUS => {
            Message::TrackStatus(decode_subscribe(revision, buf, TRACK_STATUS_PARAMETERS)?)
        }
        SUBSCRIBE_OK => Message::SubscribeOk(SubscribeOkMessage {
            track_alias: get_vi64(buf)?,
            parameters: get_parameters(revision, buf, SUBSCRIBE_OK_PARAMETERS)?,
            track_properties: get_track_properties(buf)?,
        }),
        REQUEST_UPDATE => Message::RequestUpdate(RequestUpdateMessage {
            request_id: get_vi64(buf)?,
            parameters: get_parameters(revision, buf, REQUEST_UPDATE_PARAMETERS)?,
            range_filters: RangeFilterUpdate::default(),
            fill: None,
            parameter_types: Vec::new(),
        }),
        PUBLISH => decode_publish(revision, buf, PUBLISH_PARAMETERS)?,
        PUBLISH_DONE => Message::PublishDone(PublishDoneMessage {
            code: publish_done_code_from_wire(revision, get_vi64(buf)?),
            stream_count: get_vi64(buf)?,
            reason: get_reason_phrase(buf)?,
        }),
        FETCH => Message::Fetch(decode_fetch(revision, buf)?),
        FETCH_OK => Message::FetchOk(FetchOkMessage {
            end_of_track: match get_u8(buf)? {
                0 => false,
                1 => true,
                _ => {
                    return Err(DecodeError::protocol_violation(
                        "End Of Track other than 0 or 1",
                    ));
                }
            },
            end_location: get_location(buf)?,
            parameters: get_parameters(revision, buf, &[])?,
            track_properties: get_track_properties(buf)?,
        }),
        PUBLISH_NAMESPACE => Message::PublishNamespace(publish_namespace(
            decode_namespace_request(revision, buf, NAMESPACE_PARAMETERS)?,
        )),
        SUBSCRIBE_NAMESPACE => Message::SubscribeNamespace(subscribe_namespace(
            decode_namespace_request(revision, buf, NAMESPACE_PARAMETERS)?,
        )),
        SUBSCRIBE_TRACKS => {
            let (request_id, track_namespace_prefix, parameters) =
                decode_namespace_request(revision, buf, SUBSCRIBE_TRACKS_PARAMETERS)?;
            let forward = !parameters
                .iter()
                .any(|parameter| *parameter == Parameter::Forward(false));
            Message::SubscribeTracks {
                request: SubscribeNamespace {
                    request_id,
                    track_namespace_prefix,
                    trace_context: trace_context(&parameters),
                    authorization_token: tokens(parameters),
                },
                option: Box::new(SubscribeTracksOption {
                    forward,
                    ..SubscribeTracksOption::default()
                }),
            }
        }
        NAMESPACE => Message::Namespace(get_track_namespace(buf)?),
        NAMESPACE_DONE => Message::NamespaceDone(get_track_namespace(buf)?),
        PUBLISH_BLOCKED => {
            let (track_namespace_suffix, track_name) = get_full_track_name(buf)?;
            Message::PublishBlocked(PublishBlockedMessage {
                track_namespace_suffix,
                track_name,
            })
        }
        REQUEST_OK | PUBLISH_OK => Message::RequestOk(RequestOkMessage {
            parameters: get_parameters(revision, buf, REQUEST_OK_PARAMETERS)?,
            track_properties: get_track_properties(buf)?,
        }),
        REQUEST_ERROR => Message::RequestError(decode_request_error(revision, buf)?),
        _ => {
            return Err(DecodeError::protocol_violation(
                "unknown control message type",
            ));
        }
    })
}

type NamespaceRequest = (u64, TrackNamespace, Vec<Parameter>);

fn publish_namespace(
    (request_id, track_namespace, parameters): NamespaceRequest,
) -> PublishNamespace {
    PublishNamespace {
        request_id,
        track_namespace,
        trace_context: trace_context(&parameters),
        authorization_token: tokens(parameters),
    }
}

fn subscribe_namespace(
    (request_id, track_namespace_prefix, parameters): NamespaceRequest,
) -> SubscribeNamespace {
    SubscribeNamespace {
        request_id,
        track_namespace_prefix,
        trace_context: trace_context(&parameters),
        authorization_token: tokens(parameters),
    }
}

fn tokens(parameters: Vec<Parameter>) -> Vec<AuthorizationToken> {
    parameters
        .into_iter()
        .filter_map(|parameter| match parameter {
            Parameter::AuthorizationToken(token) => Some(token),
            _ => None,
        })
        .collect()
}

fn trace_context(parameters: &[Parameter]) -> Option<TraceContext> {
    parameters.iter().find_map(|parameter| match parameter {
        Parameter::TraceContext(trace_context) => trace_context.clone(),
        _ => None,
    })
}

fn decode_namespace_request(
    revision: Revision,
    buf: &mut Bytes,
    allowed: &[u64],
) -> Result<(u64, TrackNamespace, Vec<Parameter>), DecodeError> {
    let request_id = get_vi64(buf)?;
    let track_namespace = get_track_namespace(buf)?;
    let parameters = get_parameters(revision, buf, allowed)?;
    Ok((request_id, track_namespace, parameters))
}

fn trace_context_parameter(trace_context: &Option<TraceContext>) -> Option<Parameter> {
    trace_context
        .clone()
        .map(|trace_context| Parameter::TraceContext(Some(trace_context)))
}

fn token_parameters(tokens: &[AuthorizationToken]) -> Vec<Parameter> {
    tokens
        .iter()
        .cloned()
        .map(Parameter::AuthorizationToken)
        .collect()
}

fn get_uri(buf: &mut Bytes) -> Result<String, DecodeError> {
    let len = get_vi64(buf)?;
    if len > MAX_URI_LENGTH {
        return Err(DecodeError::violation(
            CloseCode::FieldLengthExceeded,
            "URI longer than 8192 bytes",
        ));
    }
    String::from_utf8(take(buf, len as usize)?.to_vec())
        .map_err(|_| DecodeError::violation(CloseCode::InvalidField, "string is not UTF-8"))
}

fn put_string(buf: &mut BytesMut, value: &str) {
    put_vi64(buf, value.len() as u64);
    buf.put_slice(value.as_bytes());
}

fn decode_setup(revision: Revision, buf: &mut Bytes) -> Result<SetupMessage, DecodeError> {
    let mut setup = SetupMessage::default();
    for option in get_key_value_pairs(buf)? {
        match (option.key, option.value) {
            (MAX_FILTER_RANGES_OPTION, VariantType::Even(value))
                if revision == Revision::Draft23 =>
            {
                setup.max_filter_ranges = value
            }
            (MAX_REQUEST_UPDATES_OPTION, VariantType::Even(value))
                if revision == Revision::Draft23 =>
            {
                setup.max_request_updates = value
            }
            (MAX_CONTROL_MESSAGE_SIZE_OPTION, VariantType::Odd(mut value))
                if revision == Revision::Draft23 =>
            {
                let size = match get_vi64(&mut value) {
                    Ok(size) if value.is_empty() => size,
                    _ => {
                        return Err(DecodeError::violation(
                            CloseCode::MalformedKeyValue,
                            "MAX_CONTROL_MESSAGE_SIZE is not one integer",
                        ));
                    }
                };
                if size < u64::from(u16::MAX) {
                    return Err(DecodeError::violation(
                        CloseCode::InvalidField,
                        "MAX_CONTROL_MESSAGE_SIZE below 65535",
                    ));
                }
            }
            (PATH_OPTION, VariantType::Odd(value)) => {
                setup.path = Some(String::from_utf8_lossy(&value).into_owned())
            }
            (AUTHORITY_OPTION, VariantType::Odd(value)) => {
                setup.authority = Some(String::from_utf8_lossy(&value).into_owned())
            }
            (MOQT_IMPLEMENTATION_OPTION, VariantType::Odd(value)) => {
                setup.implementation = Some(String::from_utf8_lossy(&value).into_owned())
            }
            (AUTHORIZATION_TOKEN_OPTION, VariantType::Odd(value)) => {
                setup.authorization_tokens.push(decode_token(value)?)
            }
            (TRACE_CONTEXT_OPTION, VariantType::Odd(value)) => {
                setup.declares_trace_context = true;
                setup.traceparent = TraceContext::parse(&value);
            }
            _ => {}
        }
    }
    Ok(setup)
}

pub(crate) fn encode_setup(revision: Revision, setup: &SetupMessage) -> anyhow::Result<BytesMut> {
    let mut options = Vec::new();
    let bytes_option = |key, value: &str| KeyValuePair {
        key,
        value: VariantType::Odd(Bytes::copy_from_slice(value.as_bytes())),
    };
    if let Some(path) = &setup.path {
        options.push(bytes_option(PATH_OPTION, path));
    }
    for token in &setup.authorization_tokens {
        options.push(KeyValuePair {
            key: AUTHORIZATION_TOKEN_OPTION,
            value: VariantType::Odd(encode_token(token).freeze()),
        });
    }
    if let Some(authority) = &setup.authority {
        options.push(bytes_option(AUTHORITY_OPTION, authority));
    }
    if revision == Revision::Draft23 && setup.max_filter_ranges != 0 {
        options.push(KeyValuePair::even(
            MAX_FILTER_RANGES_OPTION,
            setup.max_filter_ranges,
        ));
    }
    if let Some(implementation) = &setup.implementation {
        options.push(bytes_option(MOQT_IMPLEMENTATION_OPTION, implementation));
    }
    if setup.declares_trace_context {
        let traceparent = setup.traceparent.as_ref().map_or("", TraceContext::as_str);
        options.push(bytes_option(TRACE_CONTEXT_OPTION, traceparent));
    }
    let mut payload = BytesMut::new();
    put_key_value_pairs(&mut payload, &options)?;
    frame(revision, SETUP, &payload)
}

fn decode_go_away(buf: &mut Bytes) -> Result<GoAwayMessage, DecodeError> {
    let new_session_uri = get_uri(buf)?;
    get_vi64(buf)?;
    let request_id = buf.has_remaining().then(|| get_vi64(buf)).transpose()?;
    Ok(GoAwayMessage {
        new_session_uri,
        request_id,
    })
}

pub(crate) fn encode_go_away(
    revision: Revision,
    go_away: &GoAwayMessage,
) -> anyhow::Result<BytesMut> {
    let payload = match revision {
        Revision::Draft18 => {
            let mut payload = draft23::go_away_payload(go_away);
            if let Some(request_id) = go_away.request_id {
                put_vi64(&mut payload, request_id);
            }
            payload
        }
        Revision::Draft23 => draft23::go_away_payload(go_away),
    };
    frame(revision, GOAWAY, &payload)
}

const UNFILTERED: FilterType = FilterType::AbsoluteStart {
    location: Location {
        group_id: 0,
        object_id: 0,
    },
};
const DEFAULT_SUBSCRIBER_PRIORITY: u8 = 128;

/// The Request ID and Full Track Name a track request starts with.
type TrackRequestHead = (u64, TrackNamespace, TrackName);

fn decode_subscribe_head(buf: &mut Bytes) -> Result<TrackRequestHead, DecodeError> {
    let request_id = get_vi64(buf)?;
    let (track_namespace, track_name) = get_full_track_name(buf)?;
    Ok((request_id, track_namespace, track_name))
}

fn decode_subscribe(
    revision: Revision,
    buf: &mut Bytes,
    allowed: &[u64],
) -> Result<Subscribe, DecodeError> {
    let head = decode_subscribe_head(buf)?;
    Ok(subscribe_from(
        head,
        get_parameters(revision, buf, allowed)?,
    ))
}

fn subscribe_from(
    (request_id, track_namespace, track_name): TrackRequestHead,
    parameters: Vec<Parameter>,
) -> Subscribe {
    let mut subscribe = Subscribe {
        request_id,
        track_namespace,
        track_name,
        subscriber_priority: DEFAULT_SUBSCRIBER_PRIORITY,
        group_order: GroupOrder::Publisher,
        forward: true,
        filter_type: UNFILTERED,
        authorization_tokens: vec![],
        delivery_timeout: None,
        rendezvous_timeout: None,
        new_group_request: None,
        trace_context: None,
        range_filters: RangeFilters::default(),
    };
    for parameter in parameters {
        match parameter {
            Parameter::SubscriberPriority(priority) => subscribe.subscriber_priority = priority,
            Parameter::GroupOrder(order) => subscribe.group_order = order,
            Parameter::Forward(forward) => subscribe.forward = forward,
            Parameter::SubscriptionFilter(filter) => subscribe.filter_type = filter,
            Parameter::AuthorizationToken(token) => subscribe.authorization_tokens.push(token),
            Parameter::ObjectDeliveryTimeout(timeout) => subscribe.delivery_timeout = Some(timeout),
            Parameter::RendezvousTimeout(timeout) => subscribe.rendezvous_timeout = Some(timeout),
            Parameter::NewGroupRequest(group) => subscribe.new_group_request = Some(group),
            Parameter::TraceContext(trace_context) => subscribe.trace_context = trace_context,
            Parameter::SubgroupDeliveryTimeout(_) => {}
            Parameter::Expires(_)
            | Parameter::LargestObject(_)
            | Parameter::FillTimeout(_)
            | Parameter::TrackNamespacePrefix(_)
            | Parameter::LocationFilter(_)
            | Parameter::FillParameters(_)
            | Parameter::RangeFilter { .. }
            | Parameter::IncludeProperties(_)
            | Parameter::SubscribeTracksId(_) => {}
        }
    }
    subscribe
}

fn subscribe_parameters(subscribe: &Subscribe) -> Vec<Parameter> {
    let mut parameters = vec![
        Parameter::SubscriberPriority(subscribe.subscriber_priority),
        Parameter::Forward(subscribe.forward),
        Parameter::SubscriptionFilter(subscribe.filter_type),
    ];
    if subscribe.group_order != GroupOrder::Publisher {
        parameters.push(Parameter::GroupOrder(subscribe.group_order));
    }
    if let Some(timeout) = subscribe.delivery_timeout {
        parameters.push(Parameter::ObjectDeliveryTimeout(timeout));
    }
    if let Some(timeout) = subscribe.rendezvous_timeout {
        parameters.push(Parameter::RendezvousTimeout(timeout));
    }
    if let Some(group) = subscribe.new_group_request {
        parameters.push(Parameter::NewGroupRequest(group));
    }
    parameters.extend(token_parameters(&subscribe.authorization_tokens));
    parameters.extend(trace_context_parameter(&subscribe.trace_context));
    parameters.extend(range_filter_parameters(subscribe.range_filters.changes()));
    parameters
}

fn range_filter_parameters(
    changes: impl Iterator<Item = RangeFilterChange>,
) -> impl Iterator<Item = Parameter> {
    changes.map(|change| Parameter::range_filter(&change))
}

fn encode_full_track_name_request(
    revision: Revision,
    message_type: u64,
    request_id: u64,
    namespace: &TrackNamespace,
    name: &TrackName,
    parameters: &[Parameter],
) -> anyhow::Result<BytesMut> {
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, request_id);
    put_full_track_name(&mut payload, namespace, name)?;
    put_parameters(revision, &mut payload, parameters)?;
    frame(revision, message_type, &payload)
}

pub(crate) fn encode_subscribe(
    revision: Revision,
    subscribe: &Subscribe,
) -> anyhow::Result<BytesMut> {
    encode_full_track_name_request(
        revision,
        SUBSCRIBE,
        subscribe.request_id,
        &subscribe.track_namespace,
        &subscribe.track_name,
        &subscribe_parameters(subscribe),
    )
}

pub(crate) fn encode_track_status(
    revision: Revision,
    track_status: &Subscribe,
) -> anyhow::Result<BytesMut> {
    encode_full_track_name_request(
        revision,
        TRACK_STATUS,
        track_status.request_id,
        &track_status.track_namespace,
        &track_status.track_name,
        &token_parameters(&track_status.authorization_tokens),
    )
}

fn get_track_properties(buf: &mut Bytes) -> Result<TrackProperties, DecodeError> {
    let properties = super::codec::get_track_properties(buf)?;
    for property in properties.searched() {
        let KeyValuePair {
            key,
            value: VariantType::Even(value),
        } = property
        else {
            continue;
        };
        let out_of_range =
            |reason| Err(DecodeError::violation(CloseCode::MalformedKeyValue, reason));
        match key {
            PRIORITY_PROPERTY if value > u64::from(u8::MAX) => {
                return out_of_range("DEFAULT PUBLISHER PRIORITY above 255");
            }
            DEFAULT_PUBLISHER_GROUP_ORDER if !matches!(value, 0x1 | 0x2) => {
                return out_of_range(
                    "DEFAULT PUBLISHER GROUP ORDER is neither Ascending nor Descending",
                );
            }
            DYNAMIC_GROUPS if value > 1 => return out_of_range("DYNAMIC_GROUPS above 1"),
            _ => {}
        }
    }
    Ok(properties)
}

pub(crate) fn default_publisher_priority(properties: &TrackProperties) -> u8 {
    properties
        .default_publisher_priority()
        .unwrap_or(DEFAULT_PUBLISHER_PRIORITY)
}

pub(crate) fn has_malformed_immutable_properties<'a>(
    properties: impl IntoIterator<Item = &'a KeyValuePair>,
) -> bool {
    properties.into_iter().any(|property| match property {
        KeyValuePair {
            key: IMMUTABLE_PROPERTIES,
            value: VariantType::Odd(contents),
        } => get_key_value_pairs(&mut contents.clone()).map_or(true, |immutable| {
            immutable
                .iter()
                .any(|property| property.key == IMMUTABLE_PROPERTIES)
        }),
        _ => false,
    })
}

pub(crate) fn has_mandatory_track_property(version: Version, properties: &TrackProperties) -> bool {
    mandatory_track_property(version, properties).is_some()
}

/// The first Mandatory Track Property in `properties`. Draft-23 §3.7: grease
/// values (0x7f * N + 0x9D) are not Mandatory Track Properties.
pub(crate) fn mandatory_track_property(
    version: Version,
    properties: &TrackProperties,
) -> Option<u64> {
    properties
        .searched()
        .iter()
        .map(|property| property.key)
        .find(|key| {
            let greased = version == Version::Draft23 && *key >= 0x9D && (*key - 0x9D) % 0x7F == 0;
            MANDATORY_TRACK_PROPERTIES.contains(key) && !greased
        })
}

fn content_exists(parameters: &[Parameter]) -> ContentExists {
    parameters
        .iter()
        .find_map(|parameter| match parameter {
            Parameter::LargestObject(location) => Some(ContentExists::True {
                location: *location,
            }),
            _ => None,
        })
        .unwrap_or(ContentExists::False)
}

fn largest_object(content_exists: &ContentExists) -> Option<Parameter> {
    match content_exists {
        ContentExists::True { location } => Some(Parameter::LargestObject(*location)),
        ContentExists::False => None,
    }
}

/// The settings a draft-23 PUBLISH starts its subscription with (§9.8),
/// besides PAUSED; `None` for what it leaves out.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct PublishSettings {
    pub(crate) subscriber_priority: Option<u8>,
    pub(crate) location_filter: Option<LocationFilter>,
    pub(crate) delivery_timeout: Option<u64>,
    pub(crate) group_order: Option<GroupOrder>,
    pub(crate) subscribe_tracks_id: Option<u64>,
}

impl PublishSettings {
    /// Sets on a draft-23 PUBLISH_OK, which carries none, what its PUBLISH did.
    pub(crate) fn apply_to(self, publish_ok: &mut PublishOk) {
        if let Some(priority) = self.subscriber_priority {
            publish_ok.subscriber_priority = priority;
        }
        if let Some(Ok(filter)) = self.location_filter.map(draft23::subscription_filter) {
            publish_ok.filter_type = filter;
        }
        publish_ok.delivery_timeout = self.delivery_timeout.or(publish_ok.delivery_timeout);
        publish_ok.group_order = self.group_order.unwrap_or(publish_ok.group_order);
    }
}

fn decode_publish(
    revision: Revision,
    buf: &mut Bytes,
    allowed: &[u64],
) -> Result<Message, DecodeError> {
    let request_id = get_vi64(buf)?;
    let (track_namespace_tuple, track_name) = get_full_track_name(buf)?;
    let track_alias = get_vi64(buf)?;
    let parameters = get_parameters(revision, buf, allowed)?;
    let properties = get_track_properties(buf)?;
    let forward = parameters
        .iter()
        .find_map(|parameter| match parameter {
            Parameter::Forward(forward) => Some(*forward),
            _ => None,
        })
        .unwrap_or(true);
    let mut settings = PublishSettings::default();
    for parameter in &parameters {
        match parameter {
            Parameter::SubscriberPriority(priority) => {
                settings.subscriber_priority = Some(*priority);
            }
            Parameter::LocationFilter(filter) => settings.location_filter = Some(*filter),
            Parameter::ObjectDeliveryTimeout(timeout) => settings.delivery_timeout = Some(*timeout),
            Parameter::GroupOrder(order) => settings.group_order = Some(*order),
            Parameter::SubscribeTracksId(id) => settings.subscribe_tracks_id = Some(*id),
            _ => {}
        }
    }
    Ok(Message::Publish {
        publish: Publish {
            request_id,
            track_namespace_tuple,
            track_name,
            track_alias,
            content_exists: content_exists(&parameters),
            forward,
            trace_context: trace_context(&parameters),
            authorization_tokens: tokens(parameters),
            track_properties: properties,
        },
        settings: Box::new(settings),
    })
}

/// `subscribe_tracks` is the SUBSCRIBE_TRACKS this PUBLISH answers, whose
/// Request ID and parameters a draft-23 PUBLISH carries (§3.6.2). Its Range
/// Filters are not among them: §9.8 takes none.
pub(crate) fn encode_publish(
    revision: Revision,
    publish: &Publish,
    subscribe_tracks: Option<(u64, &SubscribeTracksOption)>,
) -> anyhow::Result<BytesMut> {
    let mut parameters = vec![Parameter::Forward(publish.forward)];
    if let Some((request_id, option)) = subscribe_tracks
        && revision == Revision::Draft23
    {
        parameters.push(Parameter::SubscribeTracksId(request_id));
        parameters.extend(initial_parameters(option));
    }
    parameters.extend(largest_object(&publish.content_exists));
    parameters.extend(token_parameters(&publish.authorization_tokens));
    parameters.extend(trace_context_parameter(&publish.trace_context));
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, publish.request_id);
    put_full_track_name(
        &mut payload,
        &publish.track_namespace_tuple,
        &publish.track_name,
    )?;
    put_vi64(&mut payload, publish.track_alias);
    put_parameters(revision, &mut payload, &parameters)?;
    put_track_properties(&mut payload, &publish.track_properties)?;
    frame(revision, PUBLISH, &payload)
}

const STANDALONE: u64 = 0x1;
const RELATIVE_JOINING: u64 = 0x2;
const ABSOLUTE_JOINING: u64 = 0x3;

fn decode_fetch(revision: Revision, buf: &mut Bytes) -> Result<Fetch, DecodeError> {
    let request_id = get_vi64(buf)?;
    let fetch_params = match get_vi64(buf)? {
        STANDALONE => {
            let (track_namespace, track_name) = get_full_track_name(buf)?;
            FetchParams::Standalone {
                track_namespace,
                track_name,
                start_location: get_location(buf)?,
                end_location: get_location(buf)?,
            }
        }
        RELATIVE_JOINING => FetchParams::RelativeJoining {
            joining_request_id: get_vi64(buf)?,
            joining_start: get_vi64(buf)?,
        },
        ABSOLUTE_JOINING => FetchParams::AbsoluteJoining {
            joining_request_id: get_vi64(buf)?,
            joining_start: get_vi64(buf)?,
        },
        _ => return Err(DecodeError::protocol_violation("unknown fetch type")),
    };
    let mut fetch = Fetch {
        request_id,
        subscriber_priority: DEFAULT_SUBSCRIBER_PRIORITY,
        group_order: GroupOrder::Ascending,
        fetch_params,
        authorization_tokens: vec![],
        fill_timeout: None,
        trace_context: None,
        range_filters: RangeFilters::default(),
    };
    for parameter in get_parameters(revision, buf, FETCH_PARAMETERS)? {
        match parameter {
            Parameter::SubscriberPriority(priority) => fetch.subscriber_priority = priority,
            Parameter::GroupOrder(order) => fetch.group_order = order,
            Parameter::AuthorizationToken(token) => fetch.authorization_tokens.push(token),
            Parameter::FillTimeout(milliseconds) => fetch.fill_timeout = Some(milliseconds),
            Parameter::TraceContext(trace_context) => fetch.trace_context = trace_context,
            Parameter::ObjectDeliveryTimeout(_)
            | Parameter::RendezvousTimeout(_)
            | Parameter::SubgroupDeliveryTimeout(_)
            | Parameter::Expires(_)
            | Parameter::LargestObject(_)
            | Parameter::Forward(_)
            | Parameter::SubscriptionFilter(_)
            | Parameter::NewGroupRequest(_)
            | Parameter::TrackNamespacePrefix(_)
            | Parameter::LocationFilter(_)
            | Parameter::FillParameters(_)
            | Parameter::RangeFilter { .. }
            | Parameter::IncludeProperties(_)
            | Parameter::SubscribeTracksId(_) => {}
        }
    }
    Ok(fetch)
}

pub(crate) fn encode_fetch(revision: Revision, fetch: &Fetch) -> anyhow::Result<BytesMut> {
    if revision == Revision::Draft23 {
        return frame(revision, FETCH, &draft23::fetch_payload(fetch)?);
    }
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, fetch.request_id);
    match &fetch.fetch_params {
        FetchParams::Standalone {
            track_namespace,
            track_name,
            start_location,
            end_location,
        } => {
            put_vi64(&mut payload, STANDALONE);
            put_full_track_name(&mut payload, track_namespace, track_name)?;
            put_location(&mut payload, start_location);
            put_location(&mut payload, end_location);
        }
        FetchParams::RelativeJoining {
            joining_request_id,
            joining_start,
        } => {
            put_vi64(&mut payload, RELATIVE_JOINING);
            put_vi64(&mut payload, *joining_request_id);
            put_vi64(&mut payload, *joining_start);
        }
        FetchParams::AbsoluteJoining {
            joining_request_id,
            joining_start,
        } => {
            put_vi64(&mut payload, ABSOLUTE_JOINING);
            put_vi64(&mut payload, *joining_request_id);
            put_vi64(&mut payload, *joining_start);
        }
    }
    let mut parameters = vec![Parameter::SubscriberPriority(fetch.subscriber_priority)];
    if fetch.group_order != GroupOrder::Publisher {
        parameters.push(Parameter::GroupOrder(fetch.group_order));
    }
    parameters.extend(fetch.fill_timeout.map(Parameter::FillTimeout));
    parameters.extend(token_parameters(&fetch.authorization_tokens));
    parameters.extend(trace_context_parameter(&fetch.trace_context));
    put_parameters(revision, &mut payload, &parameters)?;
    frame(revision, FETCH, &payload)
}

fn encode_namespace_request(
    revision: Revision,
    message_type: u64,
    request_id: u64,
    namespace: &TrackNamespace,
    tokens: &[AuthorizationToken],
    trace_context: &Option<TraceContext>,
) -> anyhow::Result<BytesMut> {
    let mut parameters = token_parameters(tokens);
    parameters.extend(trace_context_parameter(trace_context));
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, request_id);
    put_track_namespace(&mut payload, namespace)?;
    put_parameters(revision, &mut payload, &parameters)?;
    frame(revision, message_type, &payload)
}

pub(crate) fn encode_publish_namespace(
    revision: Revision,
    message: &PublishNamespace,
) -> anyhow::Result<BytesMut> {
    encode_namespace_request(
        revision,
        PUBLISH_NAMESPACE,
        message.request_id,
        &message.track_namespace,
        &message.authorization_token,
        &message.trace_context,
    )
}

pub(crate) fn encode_subscribe_namespace(
    revision: Revision,
    message: &SubscribeNamespace,
) -> anyhow::Result<BytesMut> {
    encode_namespace_request(
        revision,
        SUBSCRIBE_NAMESPACE,
        message.request_id,
        &message.track_namespace_prefix,
        &message.authorization_token,
        &message.trace_context,
    )
}

pub(crate) fn encode_subscribe_tracks(
    revision: Revision,
    message: &SubscribeNamespace,
    option: &SubscribeTracksOption,
) -> anyhow::Result<BytesMut> {
    let mut parameters = token_parameters(&message.authorization_token);
    if !option.forward {
        parameters.push(Parameter::Forward(false));
    }
    parameters.extend(trace_context_parameter(&message.trace_context));
    if revision == Revision::Draft23 {
        parameters.extend(initial_parameters(option));
        parameters.extend(range_filter_parameters(option.range_filters.changes()));
    }
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, message.request_id);
    put_track_namespace(&mut payload, &message.track_namespace_prefix)?;
    put_parameters(revision, &mut payload, &parameters)?;
    frame(revision, SUBSCRIBE_TRACKS, &payload)
}

/// The parameters that a SUBSCRIBE_TRACKS and the PUBLISHes it leads to both
/// carry (draft-23 §3.6.2), PAUSED aside.
fn initial_parameters(option: &SubscribeTracksOption) -> impl Iterator<Item = Parameter> {
    [
        option
            .subscriber_priority
            .map(Parameter::SubscriberPriority),
        (option.group_order != GroupOrder::Publisher)
            .then_some(Parameter::GroupOrder(option.group_order)),
        option.filter_type.map(Parameter::SubscriptionFilter),
        option
            .delivery_timeout
            .map(Parameter::ObjectDeliveryTimeout),
    ]
    .into_iter()
    .flatten()
}

pub(crate) fn encode_publish_blocked(
    revision: Revision,
    suffix: &TrackNamespace,
    track_name: &TrackName,
) -> anyhow::Result<BytesMut> {
    let mut payload = BytesMut::new();
    put_full_track_name(&mut payload, suffix, track_name)?;
    frame(revision, PUBLISH_BLOCKED, &payload)
}

pub(crate) fn encode_namespace(
    revision: Revision,
    message_type: u64,
    suffix: &TrackNamespace,
) -> anyhow::Result<BytesMut> {
    let mut payload = BytesMut::new();
    put_track_namespace(&mut payload, suffix)?;
    if revision == Revision::Draft23 && message_type == NAMESPACE {
        put_parameters(revision, &mut payload, &[])?;
    }
    frame(revision, message_type, &payload)
}

pub(crate) fn encode_subscribe_ok(
    revision: Revision,
    subscribe_ok: &SubscribeOk,
) -> anyhow::Result<BytesMut> {
    let mut parameters = Vec::new();
    if subscribe_ok.expires != 0 {
        parameters.push(Parameter::Expires(subscribe_ok.expires));
    }
    parameters.extend(largest_object(&subscribe_ok.content_exists));
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, subscribe_ok.track_alias);
    put_parameters(revision, &mut payload, &parameters)?;
    put_track_properties(&mut payload, &subscribe_ok.track_properties)?;
    frame(revision, SUBSCRIBE_OK, &payload)
}

impl SubscribeOkMessage {
    pub(crate) fn into_subscribe_ok(self, request_id: u64) -> SubscribeOk {
        let expires = self
            .parameters
            .iter()
            .find_map(|parameter| match parameter {
                Parameter::Expires(expires) => Some(*expires),
                _ => None,
            })
            .unwrap_or(0);
        SubscribeOk {
            request_id,
            track_alias: self.track_alias,
            expires,
            group_order: self
                .track_properties
                .group_order()
                .unwrap_or(GroupOrder::Ascending),
            content_exists: content_exists(&self.parameters),
            track_properties: self.track_properties,
        }
    }
}

fn encode_request_ok(
    revision: Revision,
    parameters: &[Parameter],
    properties: &TrackProperties,
) -> anyhow::Result<BytesMut> {
    let mut payload = BytesMut::new();
    put_parameters(revision, &mut payload, parameters)?;
    put_track_properties(&mut payload, properties)?;
    frame(revision, REQUEST_OK, &payload)
}

pub(crate) fn encode_empty_request_ok(revision: Revision) -> anyhow::Result<BytesMut> {
    encode_request_ok(revision, &[], &TrackProperties::default())
}

pub(crate) fn encode_request_update_ok(
    revision: Revision,
    largest: Option<Location>,
) -> anyhow::Result<BytesMut> {
    encode_request_ok(
        revision,
        largest.map(Parameter::LargestObject).as_slice(),
        &TrackProperties::default(),
    )
}

pub(crate) fn encode_publish_ok(
    revision: Revision,
    publish_ok: &PublishOk,
) -> anyhow::Result<BytesMut> {
    // A draft-23 PUBLISH_OK carries no subscription parameters; a
    // REQUEST_UPDATE follows it with those that differ.
    if revision == Revision::Draft23 {
        return encode_empty_request_ok(revision);
    }
    let mut parameters = vec![
        Parameter::Forward(publish_ok.forward),
        Parameter::SubscriberPriority(publish_ok.subscriber_priority),
        Parameter::SubscriptionFilter(publish_ok.filter_type),
    ];
    if publish_ok.group_order != GroupOrder::Publisher {
        parameters.push(Parameter::GroupOrder(publish_ok.group_order));
    }
    if let Some(timeout) = publish_ok.delivery_timeout {
        parameters.push(Parameter::ObjectDeliveryTimeout(timeout));
    }
    if let Some(new_group_request) = publish_ok.new_group_request {
        parameters.push(Parameter::NewGroupRequest(new_group_request));
    }
    encode_request_ok(revision, &parameters, &TrackProperties::default())
}

/// The parameters of the draft-23 REQUEST_UPDATE that follows a PUBLISH_OK:
/// none when the PUBLISH_OK asks for nothing but what the PUBLISH carried, or
/// the default for what the PUBLISH left out.
pub(crate) fn publish_ok_changes(
    publish_ok: &PublishOk,
    published_forward: bool,
    published: PublishSettings,
) -> Vec<Parameter> {
    let mut parameters = Vec::new();
    if publish_ok.forward != published_forward {
        parameters.push(Parameter::Forward(publish_ok.forward));
    }
    let published_priority = published
        .subscriber_priority
        .unwrap_or(DEFAULT_SUBSCRIBER_PRIORITY);
    if publish_ok.subscriber_priority != published_priority {
        parameters.push(Parameter::SubscriberPriority(
            publish_ok.subscriber_priority,
        ));
    }
    // A published filter a subscription cannot express matches nothing.
    let published_filter = match published.location_filter {
        Some(filter) => draft23::subscription_filter(filter).ok(),
        None => Some(UNFILTERED),
    };
    if Some(publish_ok.filter_type) != published_filter {
        parameters.push(Parameter::SubscriptionFilter(publish_ok.filter_type));
    }
    parameters.extend(
        publish_ok
            .delivery_timeout
            .filter(|timeout| Some(*timeout) != published.delivery_timeout)
            .map(Parameter::ObjectDeliveryTimeout),
    );
    parameters.extend(publish_ok.new_group_request.map(Parameter::NewGroupRequest));
    parameters
}

/// The draft-23 REQUEST_UPDATE that carries `changes` after PUBLISH_OK.
pub(crate) fn encode_publish_ok_update(
    request_id: u64,
    changes: &[Parameter],
) -> anyhow::Result<BytesMut> {
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, request_id);
    put_parameters(Revision::Draft23, &mut payload, changes)?;
    frame(Revision::Draft23, REQUEST_UPDATE, &payload)
}

pub(crate) fn encode_track_status_ok(
    revision: Revision,
    track_status_ok: &SubscribeOk,
) -> anyhow::Result<BytesMut> {
    encode_request_ok(
        revision,
        largest_object(&track_status_ok.content_exists).as_slice(),
        &track_status_ok.track_properties,
    )
}

impl RequestOkMessage {
    pub(crate) fn largest_object(&self) -> Option<Location> {
        match content_exists(&self.parameters) {
            ContentExists::True { location } => Some(location),
            ContentExists::False => None,
        }
    }

    /// The draft-23 FETCH_OK: the response ends at `requested_end` unless the
    /// Largest Object named here comes before it.
    pub(crate) fn into_fetch_ok(
        self,
        request_id: u64,
        group_order: GroupOrder,
        requested_end: Location,
    ) -> FetchOk {
        let end_location = match content_exists(&self.parameters) {
            ContentExists::True { location } => response_end_location(requested_end, location),
            ContentExists::False => requested_end,
        };
        FetchOk {
            request_id,
            group_order: group_order.delivered(),
            end_of_track: false,
            end_location,
            track_properties: self.track_properties,
        }
    }

    pub(crate) fn into_publish_ok(self, request_id: u64) -> PublishOk {
        let mut publish_ok = PublishOk {
            request_id,
            forward: true,
            subscriber_priority: DEFAULT_SUBSCRIBER_PRIORITY,
            group_order: GroupOrder::Publisher,
            filter_type: UNFILTERED,
            delivery_timeout: None,
            new_group_request: None,
        };
        for parameter in self.parameters {
            match parameter {
                Parameter::Forward(forward) => publish_ok.forward = forward,
                Parameter::SubscriberPriority(priority) => {
                    publish_ok.subscriber_priority = priority
                }
                Parameter::GroupOrder(order) => publish_ok.group_order = order,
                Parameter::SubscriptionFilter(filter) => publish_ok.filter_type = filter,
                Parameter::ObjectDeliveryTimeout(timeout) => {
                    publish_ok.delivery_timeout = Some(timeout)
                }
                Parameter::NewGroupRequest(group) => publish_ok.new_group_request = Some(group),
                Parameter::SubgroupDeliveryTimeout(_)
                | Parameter::Expires(_)
                | Parameter::LargestObject(_) => {}
                Parameter::AuthorizationToken(_)
                | Parameter::RendezvousTimeout(_)
                | Parameter::FillTimeout(_)
                | Parameter::TrackNamespacePrefix(_)
                | Parameter::TraceContext(_)
                | Parameter::LocationFilter(_)
                | Parameter::FillParameters(_)
                | Parameter::RangeFilter { .. }
                | Parameter::IncludeProperties(_)
                | Parameter::SubscribeTracksId(_) => {}
            }
        }
        publish_ok
    }

    pub(crate) fn into_track_status_ok(self, request_id: u64) -> SubscribeOk {
        SubscribeOkMessage {
            track_alias: 0,
            parameters: self.parameters,
            track_properties: self.track_properties,
        }
        .into_subscribe_ok(request_id)
    }
}

/// draft-23 answers a FETCH with REQUEST_OK, which names the Largest Object
/// when it is in the range up to `requested_end`, its end included (§3.2).
/// Without `largest`, one is known only for a response cut short or for the
/// end of the track.
pub(crate) fn encode_fetch_ok(
    revision: Revision,
    fetch_ok: &FetchOk,
    requested_end: Option<Location>,
    largest: Option<Location>,
) -> anyhow::Result<BytesMut> {
    if revision == Revision::Draft23 {
        let largest = match largest {
            Some(largest) => requested_end
                .is_none_or(|end| largest <= last_object(end))
                .then_some(largest),
            None => (fetch_ok.end_of_track || requested_end != Some(fetch_ok.end_location))
                .then(|| last_object(fetch_ok.end_location)),
        }
        .map(Parameter::LargestObject);
        return encode_request_ok(revision, largest.as_slice(), &fetch_ok.track_properties);
    }
    let mut payload = BytesMut::new();
    payload.put_u8(u8::from(fetch_ok.end_of_track));
    put_location(&mut payload, &fetch_ok.end_location);
    put_parameters(revision, &mut payload, &[])?;
    put_track_properties(&mut payload, &fetch_ok.track_properties)?;
    frame(revision, FETCH_OK, &payload)
}

impl FetchOkMessage {
    pub(crate) fn into_fetch_ok(self, request_id: u64, group_order: GroupOrder) -> FetchOk {
        FetchOk {
            request_id,
            group_order: group_order.delivered(),
            end_of_track: self.end_of_track,
            end_location: self.end_location,
            track_properties: self.track_properties,
        }
    }
}

impl RequestErrorMessage {
    pub(crate) fn into_rejection(self, request_id: u64) -> RequestRejection {
        RequestRejection {
            request_id,
            code: self.code,
            reason: self.reason,
            redirect: self.redirect,
        }
    }
}

fn decode_request_error(
    revision: Revision,
    buf: &mut Bytes,
) -> Result<RequestErrorMessage, DecodeError> {
    let code = request_error_code_from_wire(revision, get_vi64(buf)?);
    get_vi64(buf)?;
    let reason = get_reason_phrase(buf)?;
    let redirect = match code {
        RequestErrorCode::Redirect => Some(get_redirect(buf)?),
        _ => None,
    };
    Ok(RequestErrorMessage {
        code,
        reason,
        redirect,
    })
}

/// REDIRECT goes as INTERNAL_ERROR: only `encode_redirect` has the Redirect
/// structure it needs.
pub(crate) fn encode_request_error(
    revision: Revision,
    code: RequestErrorCode,
    reason: &str,
) -> anyhow::Result<BytesMut> {
    let code = match code {
        RequestErrorCode::Redirect => RequestErrorCode::InternalError,
        code => code,
    };
    frame(
        revision,
        REQUEST_ERROR,
        &request_error_payload(revision, code, 0, reason),
    )
}

/// REQUEST_ERROR for a track with the Mandatory Track Property `property`,
/// which draft-23 names in an Error Detail.
pub(crate) fn encode_unsupported_property(
    revision: Revision,
    reason: &str,
    property: u64,
) -> anyhow::Result<BytesMut> {
    let mut payload =
        request_error_payload(revision, RequestErrorCode::UnsupportedExtension, 0, reason);
    if revision == Revision::Draft23 {
        draft23::put_unsupported_property_detail(&mut payload, property);
    }
    frame(revision, REQUEST_ERROR, &payload)
}

/// A REQUEST_ERROR with REDIRECT, sent with Retry Interval 1: the requester
/// retries at once at the redirect's target (§10.6). Fails, writing nothing,
/// on a Connect URI over 8192 bytes or a Full Track Name
/// `put_full_track_name` refuses.
pub(crate) fn encode_redirect(
    revision: Revision,
    redirect: &Redirect,
    reason: &str,
) -> anyhow::Result<BytesMut> {
    let mut payload = request_error_payload(revision, RequestErrorCode::Redirect, 1, reason);
    match revision {
        Revision::Draft18 => put_redirect(&mut payload, redirect)?,
        Revision::Draft23 => draft23::put_redirect_detail(&mut payload, redirect)?,
    }
    frame(revision, REQUEST_ERROR, &payload)
}

fn request_error_payload(
    revision: Revision,
    code: RequestErrorCode,
    retry_interval: u64,
    reason: &str,
) -> BytesMut {
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, request_error_code_to_wire(revision, code));
    put_vi64(&mut payload, retry_interval);
    put_reason_phrase(&mut payload, reason);
    payload
}

/// §10.6.1.
fn get_redirect(buf: &mut Bytes) -> Result<Redirect, DecodeError> {
    let connect_uri = get_uri(buf)?;
    let (track_namespace, track_name) = get_full_track_name(buf)?;
    Ok(Redirect {
        connect_uri,
        track_namespace,
        track_name,
    })
}

fn put_redirect(buf: &mut BytesMut, redirect: &Redirect) -> anyhow::Result<()> {
    anyhow::ensure!(
        redirect.connect_uri.len() as u64 <= MAX_URI_LENGTH,
        "Connect URI longer than 8192 bytes"
    );
    put_string(buf, &redirect.connect_uri);
    put_full_track_name(buf, &redirect.track_namespace, &redirect.track_name)
}

pub(crate) fn encode_publish_done(
    revision: Revision,
    code: PublishDoneCode,
    stream_count: u64,
    reason: &str,
) -> anyhow::Result<BytesMut> {
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, publish_done_code_to_wire(revision, code));
    put_vi64(&mut payload, stream_count);
    put_reason_phrase(&mut payload, reason);
    frame(revision, PUBLISH_DONE, &payload)
}

pub(crate) fn encode_request_update(
    revision: Revision,
    request_id: u64,
    update: &SubscribeUpdate,
) -> anyhow::Result<BytesMut> {
    let filter = match update.end_group {
        0 => FilterType::AbsoluteStart {
            location: update.start_location,
        },
        end_group => FilterType::AbsoluteRange {
            location: update.start_location,
            end_group: end_group - 1,
        },
    };
    let mut parameters = vec![
        Parameter::SubscriberPriority(update.subscriber_priority),
        Parameter::Forward(update.forward),
        Parameter::SubscriptionFilter(filter),
    ];
    if let Some(timeout) = update.delivery_timeout {
        parameters.push(Parameter::ObjectDeliveryTimeout(timeout));
    }
    parameters.extend(token_parameters(&update.authorization_tokens));
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, request_id);
    put_parameters(revision, &mut payload, &parameters)?;
    frame(revision, REQUEST_UPDATE, &payload)
}

pub(crate) fn encode_new_group_request(
    revision: Revision,
    request_id: u64,
    new_group_request: u64,
) -> anyhow::Result<BytesMut> {
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, request_id);
    put_parameters(
        revision,
        &mut payload,
        &[Parameter::NewGroupRequest(new_group_request)],
    )?;
    frame(revision, REQUEST_UPDATE, &payload)
}

/// The REQUEST_UPDATE that changes only the Range Filters (draft-23 §9.5).
pub(crate) fn encode_range_filter_update(
    revision: Revision,
    request_id: u64,
    update: &RangeFilterUpdate,
) -> anyhow::Result<BytesMut> {
    let parameters: Vec<Parameter> = range_filter_parameters(update.changes()).collect();
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, request_id);
    put_parameters(revision, &mut payload, &parameters)?;
    frame(revision, REQUEST_UPDATE, &payload)
}

#[cfg(test)]
pub(super) fn immutable_application_property() -> KeyValuePair {
    KeyValuePair {
        key: 0x0B,
        value: VariantType::Odd(Bytes::from_static(&[0x38, 0x80, 0x05])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::moqt::control_plane::{
        constants::TerminationErrorCode,
        control_messages::messages::parameters::trace_context::TEST_TRACEPARENT,
    };
    use crate::modules::test_support::location;

    fn traceparent() -> Option<TraceContext> {
        TraceContext::parse(TEST_TRACEPARENT.as_bytes())
    }

    fn varint_property(key: u64, value: u64) -> KeyValuePair {
        KeyValuePair {
            key,
            value: VariantType::Even(value),
        }
    }

    fn varint_properties(properties: &[(u64, u64)]) -> TrackProperties {
        TrackProperties::from_pairs(
            properties
                .iter()
                .map(|&(key, value)| varint_property(key, value))
                .collect(),
        )
    }

    fn decode(framed: BytesMut) -> Message {
        let mut buf = framed;
        let (message_type, payload) = take_message(Revision::Draft18, &mut buf).unwrap();
        assert!(buf.is_empty());
        decode_message(Revision::Draft18, message_type, payload).unwrap()
    }

    fn subscribe() -> Subscribe {
        Subscribe {
            request_id: 4,
            track_namespace: TrackNamespace::from(["live", "room"]),
            track_name: TrackName::from("video"),
            subscriber_priority: 7,
            group_order: GroupOrder::Descending,
            forward: false,
            filter_type: FilterType::AbsoluteRange {
                location: location(3, 1),
                end_group: 9,
            },
            authorization_tokens: vec![AuthorizationToken::use_value_utf8("jwt")],
            delivery_timeout: Some(1500),
            rendezvous_timeout: Some(500),
            new_group_request: Some(8),
            trace_context: None,
            range_filters: Default::default(),
        }
    }

    #[test]
    fn setup_round_trips() {
        // Arrange
        let setup = SetupMessage {
            path: Some("/moq".to_string()),
            authority: Some("relay.example:443".to_string()),
            authorization_tokens: vec![AuthorizationToken::use_value_utf8("jwt")],
            implementation: Some("moq-wasm".to_string()),
            declares_trace_context: true,
            traceparent: traceparent(),
            max_request_updates: 0,
            max_filter_ranges: 0,
        };

        // Act
        let decoded = decode(encode_setup(Revision::Draft18, &setup).unwrap());

        // Assert
        assert_eq!(decoded, Message::Setup(setup));
    }

    #[test]
    fn setup_ignores_unknown_options() {
        // Arrange: PATH among unknown options and MAX_AUTH_TOKEN_CACHE_SIZE (0x04), which moqt does not read
        let mut payload = BytesMut::new();
        let options = [
            varint_property(0x00, 7),
            KeyValuePair {
                key: PATH_OPTION,
                value: VariantType::Odd(Bytes::from_static(b"/moq")),
            },
            varint_property(0x04, 16),
            KeyValuePair {
                key: 0x9D,
                value: VariantType::Odd(Bytes::from_static(b"grease")),
            },
        ];
        put_key_value_pairs(&mut payload, &options).unwrap();

        // Act
        let decoded = decode(frame(Revision::Draft18, SETUP, &payload).unwrap());

        // Assert: §10.3
        assert_eq!(
            decoded,
            Message::Setup(SetupMessage {
                path: Some("/moq".to_string()),
                ..Default::default()
            })
        );
    }

    #[test]
    fn requests_round_trip_through_the_shared_model() {
        // Arrange
        let publish = Publish {
            request_id: 2,
            track_namespace_tuple: TrackNamespace::from(["live"]),
            track_name: TrackName::from("audio"),
            track_alias: 11,
            content_exists: ContentExists::True {
                location: location(5, 6),
            },
            forward: true,
            authorization_tokens: vec![],
            track_properties: varint_properties(&[(0x02, 200), (0x04, 60_000), (0x22, 2)]),
            trace_context: traceparent(),
        };
        let fetch = Fetch {
            request_id: 6,
            subscriber_priority: 9,
            group_order: GroupOrder::Descending,
            fetch_params: FetchParams::Standalone {
                track_namespace: TrackNamespace::from(["live"]),
                track_name: TrackName::from("video"),
                start_location: location(1, 0),
                end_location: location(4, 0),
            },
            authorization_tokens: vec![],
            fill_timeout: None,
            trace_context: traceparent(),
            range_filters: Default::default(),
        };
        let joining = Fetch {
            fetch_params: FetchParams::RelativeJoining {
                joining_request_id: 4,
                joining_start: 2,
            },
            ..fetch.clone()
        };
        let absolute_joining = Fetch {
            fetch_params: FetchParams::AbsoluteJoining {
                joining_request_id: 4,
                joining_start: 3,
            },
            ..fetch.clone()
        };
        let publish_namespace = PublishNamespace {
            request_id: 8,
            track_namespace: TrackNamespace::from(["live"]),
            authorization_token: vec![AuthorizationToken::use_value_utf8("jwt")],
            trace_context: traceparent(),
        };
        let subscribe_namespace = SubscribeNamespace {
            request_id: 10,
            track_namespace_prefix: TrackNamespace::default(),
            authorization_token: vec![],
            trace_context: traceparent(),
        };

        let traced_subscribe = Subscribe {
            trace_context: traceparent(),
            ..subscribe()
        };

        // Act / Assert
        assert_eq!(
            decode(encode_subscribe(Revision::Draft18, &traced_subscribe).unwrap()),
            Message::Subscribe(traced_subscribe, None)
        );
        let Message::Publish {
            publish: decoded_publish,
            ..
        } = decode(encode_publish(Revision::Draft18, &publish, None).unwrap())
        else {
            panic!("expected PUBLISH");
        };
        assert_eq!(decoded_publish, publish);
        assert_eq!(
            decode(encode_fetch(Revision::Draft18, &fetch).unwrap()),
            Message::Fetch(fetch)
        );
        assert_eq!(
            decode(encode_fetch(Revision::Draft18, &joining).unwrap()),
            Message::Fetch(joining)
        );
        assert_eq!(
            decode(encode_fetch(Revision::Draft18, &absolute_joining).unwrap()),
            Message::Fetch(absolute_joining)
        );
        assert_eq!(
            decode(encode_publish_namespace(Revision::Draft18, &publish_namespace).unwrap()),
            Message::PublishNamespace(publish_namespace)
        );
        assert_eq!(
            decode(encode_subscribe_namespace(Revision::Draft18, &subscribe_namespace).unwrap()),
            Message::SubscribeNamespace(subscribe_namespace)
        );
    }

    #[test]
    fn publish_blocked_round_trips_with_its_full_track_name() {
        for revision in [Revision::Draft18, Revision::Draft23] {
            // Arrange
            let mut framed = encode_publish_blocked(
                revision,
                &TrackNamespace::from(["room"]),
                &TrackName::from("video"),
            )
            .unwrap();
            let (message_type, payload) = take_message(revision, &mut framed).unwrap();

            // Act
            let decoded = decode_message(revision, message_type, payload).unwrap();

            // Assert: §10.20, draft-23's PUBLISH_SKIPPED
            assert_eq!(
                decoded,
                Message::PublishBlocked(PublishBlockedMessage {
                    track_namespace_suffix: TrackNamespace::from(["room"]),
                    track_name: TrackName::from("video"),
                }),
                "{revision:?}"
            );
        }
    }

    #[test]
    fn subscribe_tracks_round_trips_with_its_forward_state() {
        for forward in [false, true] {
            // Arrange
            let request = SubscribeNamespace {
                request_id: 12,
                track_namespace_prefix: TrackNamespace::from(["live"]),
                authorization_token: vec![AuthorizationToken::use_value_utf8("jwt")],
                trace_context: traceparent(),
            };
            let option = SubscribeTracksOption {
                forward,
                ..SubscribeTracksOption::default()
            };

            // Act
            let decoded =
                decode(encode_subscribe_tracks(Revision::Draft18, &request, &option).unwrap());

            // Assert
            assert_eq!(
                decoded,
                Message::SubscribeTracks {
                    request,
                    option: Box::new(option),
                }
            );
        }
    }

    #[test]
    fn a_fetch_carries_its_fill_timeout() {
        for fill_timeout in [Some(0), Some(1500), None] {
            // Arrange
            let fetch = Fetch {
                request_id: 6,
                subscriber_priority: 9,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::Standalone {
                    track_namespace: TrackNamespace::from(["live"]),
                    track_name: TrackName::from("video"),
                    start_location: location(1, 0),
                    end_location: location(4, 0),
                },
                authorization_tokens: vec![],
                fill_timeout,
                trace_context: None,
                range_filters: Default::default(),
            };

            // Act
            let decoded = decode(encode_fetch(Revision::Draft18, &fetch).unwrap());

            // Assert: §10.2.5
            assert_eq!(decoded, Message::Fetch(fetch), "{fill_timeout:?}");
        }
    }

    #[test]
    fn track_status_carries_only_its_tokens() {
        // Act
        let decoded = decode(encode_track_status(Revision::Draft18, &subscribe()).unwrap());

        // Assert: defaults stand in for the parameters TRACK_STATUS omits
        let Message::TrackStatus(track_status) = decoded else {
            panic!("expected TRACK_STATUS");
        };
        assert_eq!(
            track_status.authorization_tokens,
            subscribe().authorization_tokens
        );
        assert_eq!(track_status.subscriber_priority, 128);
        assert!(track_status.forward);
    }

    #[test]
    fn track_status_with_a_subscribe_delivery_parameter_is_a_protocol_violation() {
        // Arrange: a SUBSCRIBE payload, which carries SUBSCRIBER_PRIORITY
        let mut framed = encode_subscribe(Revision::Draft18, &subscribe()).unwrap();
        let (_, payload) = take_message(Revision::Draft18, &mut framed).unwrap();

        // Act
        let result = decode_message(Revision::Draft18, TRACK_STATUS, payload);

        // Assert: §10.2.1, §10.2.7
        assert!(
            matches!(
                result,
                Err(DecodeError::Violation {
                    code: TerminationErrorCode::ProtocolViolation,
                    ..
                })
            ),
            "{result:?}"
        );
    }

    #[test]
    fn responses_map_back_to_the_shared_model_with_the_request_id() {
        // Arrange
        let subscribe_ok = SubscribeOk {
            request_id: 4,
            track_alias: 3,
            expires: 30_000,
            group_order: GroupOrder::Descending,
            content_exists: ContentExists::True {
                location: location(8, 2),
            },
            track_properties: varint_properties(&[(0x02, 100), (0x04, 5_000), (0x22, 2)]),
        };
        let publish_ok = PublishOk {
            request_id: 2,
            forward: false,
            subscriber_priority: 3,
            group_order: GroupOrder::Ascending,
            filter_type: FilterType::LargestObject,
            delivery_timeout: Some(50),
            new_group_request: Some(9),
        };
        let fetch_ok = FetchOk {
            request_id: 6,
            group_order: GroupOrder::Descending,
            end_of_track: true,
            end_location: location(4, 1),
            track_properties: varint_properties(&[(0x04, 10)]),
        };

        // Act
        let Message::SubscribeOk(decoded_subscribe_ok) =
            decode(encode_subscribe_ok(Revision::Draft18, &subscribe_ok).unwrap())
        else {
            panic!("expected SUBSCRIBE_OK");
        };
        let Message::RequestOk(decoded_publish_ok) =
            decode(encode_publish_ok(Revision::Draft18, &publish_ok).unwrap())
        else {
            panic!("expected REQUEST_OK");
        };
        let Message::RequestOk(decoded_track_status_ok) =
            decode(encode_track_status_ok(Revision::Draft18, &subscribe_ok).unwrap())
        else {
            panic!("expected REQUEST_OK");
        };
        let Message::FetchOk(decoded_fetch_ok) =
            decode(encode_fetch_ok(Revision::Draft18, &fetch_ok, None, None).unwrap())
        else {
            panic!("expected FETCH_OK");
        };

        // Assert
        assert_eq!(
            decoded_subscribe_ok.into_subscribe_ok(4),
            subscribe_ok.clone()
        );
        assert_eq!(decoded_publish_ok.into_publish_ok(2), publish_ok);
        assert_eq!(
            decoded_track_status_ok.into_track_status_ok(4),
            SubscribeOk {
                track_alias: 0,
                expires: 0,
                ..subscribe_ok
            }
        );
        assert_eq!(
            decoded_fetch_ok.into_fetch_ok(6, GroupOrder::Descending),
            fetch_ok
        );
    }

    #[test]
    fn request_error_and_publish_done_carry_draft18_codes() {
        // Act
        let error = decode(
            encode_request_error(
                Revision::Draft18,
                RequestErrorCode::TrackDoesNotExist,
                "gone",
            )
            .unwrap(),
        );
        let done = decode(
            encode_publish_done(Revision::Draft18, PublishDoneCode::UpdateFailed, 0, "bye")
                .unwrap(),
        );

        // Assert
        let Message::RequestError(error) = error else {
            panic!("expected REQUEST_ERROR");
        };
        assert_eq!(error.code, RequestErrorCode::TrackDoesNotExist);
        assert_eq!(error.reason, "gone");
        let Message::PublishDone(done) = done else {
            panic!("expected PUBLISH_DONE");
        };
        assert_eq!(done.code, PublishDoneCode::UpdateFailed);
    }

    fn redirect() -> Redirect {
        Redirect {
            connect_uri: "moqt://b".to_string(),
            track_namespace: TrackNamespace::from(["live", "room"]),
            track_name: TrackName::from("video"),
        }
    }

    #[test]
    fn a_redirect_is_written_after_the_reason_with_retry_interval_1() {
        // Act
        let sent = encode_redirect(Revision::Draft18, &redirect(), "moved").unwrap();

        // Assert: §10.6.2, REDIRECT (0x34), Retry Interval 1, then §10.6.1
        let mut expected = vec![0x05, 0x00, 0x22, 0x34, 0x01, 0x05];
        expected.extend_from_slice(b"moved");
        expected.push(0x08);
        expected.extend_from_slice(b"moqt://b");
        expected.extend_from_slice(&[0x02, 0x04]);
        expected.extend_from_slice(b"live");
        expected.push(0x04);
        expected.extend_from_slice(b"room");
        expected.push(0x05);
        expected.extend_from_slice(b"video");
        assert_eq!(&sent[..], &expected[..]);
    }

    #[test]
    fn a_received_redirect_carries_its_target() {
        // Act
        let decoded = decode(encode_redirect(Revision::Draft18, &redirect(), "moved").unwrap());

        // Assert
        assert_eq!(
            decoded,
            Message::RequestError(RequestErrorMessage {
                code: RequestErrorCode::Redirect,
                reason: "moved".to_string(),
                redirect: Some(redirect()),
            })
        );
    }

    #[test]
    fn a_request_error_without_a_redirect_structure_does_not_send_redirect() {
        // Act
        let decoded = decode(
            encode_request_error(Revision::Draft18, RequestErrorCode::Redirect, "moved").unwrap(),
        );

        // Assert
        let Message::RequestError(error) = decoded else {
            panic!("expected REQUEST_ERROR");
        };
        assert_eq!(error.code, RequestErrorCode::InternalError);
        assert_eq!(error.redirect, None);
    }

    #[test]
    fn a_redirect_the_receiver_would_refuse_is_not_encoded() {
        // Arrange
        let long_uri = Redirect {
            connect_uri: "u".repeat(8193),
            ..redirect()
        };
        let long_name = Redirect {
            track_name: TrackName::from("t".repeat(4096)),
            ..redirect()
        };

        // Act / Assert
        assert!(encode_redirect(Revision::Draft18, &long_uri, "").is_err());
        assert!(encode_redirect(Revision::Draft18, &long_name, "").is_err());
    }

    #[test]
    fn a_request_update_states_the_whole_range() {
        // Arrange
        let update = SubscribeUpdate {
            request_id: 12,
            subscription_request_id: 4,
            start_location: location(5, 0),
            end_group: 8,
            subscriber_priority: 1,
            forward: true,
            authorization_tokens: vec![],
            delivery_timeout: None,
            new_group_request: None,
            range_filters: Default::default(),
        };

        // Act
        let decoded = decode(encode_request_update(Revision::Draft18, 12, &update).unwrap());

        // Assert: end_group 8 (last + 1) is the inclusive end group 7
        let Message::RequestUpdate(decoded) = decoded else {
            panic!("expected REQUEST_UPDATE");
        };
        assert_eq!(decoded.request_id, 12);
        assert!(decoded.parameters.contains(&Parameter::SubscriptionFilter(
            FilterType::AbsoluteRange {
                location: location(5, 0),
                end_group: 7,
            }
        )));
    }

    #[test]
    fn a_new_group_request_update_carries_only_that_parameter() {
        // Act
        let decoded = decode(encode_new_group_request(Revision::Draft18, 12, 4).unwrap());

        // Assert: §10.9, the parameters it omits keep their values
        let Message::RequestUpdate(decoded) = decoded else {
            panic!("expected REQUEST_UPDATE");
        };
        assert_eq!(decoded.request_id, 12);
        assert_eq!(decoded.parameters, [Parameter::NewGroupRequest(4)]);
    }

    #[test]
    fn go_away_reads_its_request_id_only_when_present() {
        for request_id in [None, Some(3)] {
            // Arrange
            let go_away = GoAwayMessage {
                new_session_uri: String::new(),
                request_id,
            };

            // Act / Assert
            assert_eq!(
                decode(encode_go_away(Revision::Draft18, &go_away).unwrap()),
                Message::GoAway(go_away)
            );
        }
    }

    #[test]
    fn a_go_away_uri_may_be_8192_bytes_but_no_longer() {
        // Arrange
        let go_away = |len| GoAwayMessage {
            new_session_uri: "u".repeat(len),
            request_id: None,
        };

        let decoded = |len| {
            let mut framed = encode_go_away(Revision::Draft18, &go_away(len)).unwrap();
            let (message_type, payload) = take_message(Revision::Draft18, &mut framed).unwrap();
            decode_message(Revision::Draft18, message_type, payload)
        };

        // Act
        let longest = decoded(8192);
        let too_long = decoded(8193);

        // Assert
        assert_eq!(longest, Ok(Message::GoAway(go_away(8192))));
        assert!(
            matches!(too_long, Err(DecodeError::Violation { .. })),
            "{too_long:?}"
        );
    }

    #[test]
    fn the_legacy_publish_ok_type_reads_as_request_ok() {
        // Act
        let decoded =
            decode_message(Revision::Draft18, PUBLISH_OK, Bytes::from_static(&[0])).unwrap();

        // Assert
        assert_eq!(
            decoded,
            Message::RequestOk(RequestOkMessage {
                parameters: vec![],
                track_properties: TrackProperties::default(),
            })
        );
    }

    #[test]
    fn a_partial_frame_needs_more_data_and_leaves_the_buffer() {
        // Arrange
        let framed = frame(Revision::Draft18, REQUEST_UPDATE, &[1, 2, 3]).unwrap();
        let mut partial = BytesMut::from(&framed[..framed.len() - 1]);

        // Act
        let result = take_message(Revision::Draft18, &mut partial);

        // Assert
        assert_eq!(result, Err(DecodeError::NeedMoreData));
        assert_eq!(partial.len(), framed.len() - 1);
    }

    #[test]
    fn unknown_types_length_mismatches_and_misplaced_parameters_are_protocol_violations() {
        // Arrange: FETCH_OK with a parameter (FETCH_OK allows none)
        let mut fetch_ok_with_parameter = BytesMut::new();
        fetch_ok_with_parameter.extend_from_slice(&[0, 1, 0]);
        put_vi64(&mut fetch_ok_with_parameter, 1);
        put_vi64(&mut fetch_ok_with_parameter, 0x08);
        put_vi64(&mut fetch_ok_with_parameter, 1);
        let cases = [
            (0x40, Bytes::new()),
            (REQUEST_UPDATE, Bytes::from_static(&[1])),
            (FETCH_OK, fetch_ok_with_parameter.freeze()),
        ];
        for (message_type, payload) in cases {
            // Act
            let result = decode_message(Revision::Draft18, message_type, payload);

            // Assert
            assert!(
                matches!(
                    result,
                    Err(DecodeError::Violation {
                        code: TerminationErrorCode::ProtocolViolation,
                        ..
                    })
                ),
                "{message_type:#x}: {result:?}"
            );
        }
    }

    #[test]
    fn an_unknown_or_truncated_subscription_filter_is_a_protocol_violation() {
        // Arrange: the filter value of AbsoluteStart {0x2a, 0x2b} is its
        // length, type 0x3 and the location
        let absolute_start: &[u8] = &[3, 0x3, 0x2a, 0x2b];
        let mut subscribe = subscribe();
        subscribe.filter_type = FilterType::AbsoluteStart {
            location: location(0x2a, 0x2b),
        };
        let mut framed = encode_subscribe(Revision::Draft18, &subscribe).unwrap();
        let (message_type, payload) = take_message(Revision::Draft18, &mut framed).unwrap();
        assert!(decode_message(Revision::Draft18, message_type, payload.clone()).is_ok());
        let at = payload
            .windows(absolute_start.len())
            .position(|window| window == absolute_start)
            .unwrap();
        let unknown_two_byte_type: &[u8] = &[2, 0x80, 0xfa];
        let cut_inside_the_location: &[u8] = &[2, 0x3, 0x2a];
        for filter in [unknown_two_byte_type, cut_inside_the_location] {
            let mut patched = payload[..at].to_vec();
            patched.extend_from_slice(filter);
            patched.extend_from_slice(&payload[at + absolute_start.len()..]);

            // Act
            let result = decode_message(Revision::Draft18, message_type, Bytes::from(patched));

            // Assert
            assert!(
                matches!(
                    result,
                    Err(DecodeError::Violation {
                        code: TerminationErrorCode::ProtocolViolation,
                        ..
                    })
                ),
                "{filter:x?}: {result:?}"
            );
        }
    }

    #[test]
    fn a_mandatory_track_property_is_recognised() {
        // Arrange
        let properties = [KeyValuePair {
            key: 0x4000,
            value: VariantType::Even(1),
        }];

        // Act / Assert
        assert!(has_mandatory_track_property(
            Version::Draft18,
            &TrackProperties::from_pairs(properties.to_vec())
        ));
        assert!(!has_mandatory_track_property(
            Version::Draft18,
            &TrackProperties::default()
        ));
    }

    #[test]
    fn a_default_publisher_priority_of_255_is_read() {
        // Arrange
        let mut payload = BytesMut::new();
        put_vi64(&mut payload, 1);
        put_parameters(Revision::Draft18, &mut payload, &[]).unwrap();
        put_key_value_pairs(&mut payload, &[varint_property(0x0E, 255)]).unwrap();

        // Act
        let result = decode_message(Revision::Draft18, SUBSCRIBE_OK, payload.freeze());

        // Assert
        let Ok(Message::SubscribeOk(subscribe_ok)) = result else {
            panic!("expected SUBSCRIBE_OK: {result:?}");
        };
        assert_eq!(
            subscribe_ok.track_properties.default_publisher_priority(),
            Some(255)
        );
    }

    #[test]
    fn a_default_publisher_priority_above_255_is_a_protocol_violation() {
        // Arrange: DEFAULT PUBLISHER PRIORITY (0x0E) of 256, in the mutable
        // list, inside Immutable Properties, and after a valid one
        let cases = [
            vec![varint_property(0x0E, 256)],
            vec![varint_property(0x0E, 9), varint_property(0x0E, 256)],
            vec![
                immutable(&[varint_property(0x0E, 256)]),
                varint_property(0x0E, 9),
            ],
        ];
        for properties in cases {
            let mut payload = BytesMut::new();
            put_vi64(&mut payload, 1);
            put_parameters(Revision::Draft18, &mut payload, &[]).unwrap();
            put_key_value_pairs(&mut payload, &properties).unwrap();

            // Act
            let result = decode_message(Revision::Draft18, SUBSCRIBE_OK, payload.freeze());

            // Assert: §12.4
            assert!(
                matches!(
                    result,
                    Err(DecodeError::Violation {
                        code: TerminationErrorCode::ProtocolViolation,
                        ..
                    })
                ),
                "{properties:?}: {result:?}"
            );
        }
    }

    #[test]
    fn dynamic_groups_above_1_is_a_protocol_violation() {
        // Arrange: DYNAMIC_GROUPS (0x30) of 2, in the mutable list and
        // inside Immutable Properties
        let cases = [
            vec![varint_property(0x30, 2)],
            vec![immutable(&[varint_property(0x30, 2)])],
        ];
        for properties in cases {
            let mut payload = BytesMut::new();
            put_vi64(&mut payload, 1);
            put_parameters(Revision::Draft18, &mut payload, &[]).unwrap();
            put_key_value_pairs(&mut payload, &properties).unwrap();

            // Act
            let result = decode_message(Revision::Draft18, SUBSCRIBE_OK, payload.freeze());

            // Assert: §12.6
            assert!(
                matches!(
                    result,
                    Err(DecodeError::Violation {
                        code: TerminationErrorCode::ProtocolViolation,
                        ..
                    })
                ),
                "{properties:?}: {result:?}"
            );
        }
    }

    #[test]
    fn a_default_publisher_group_order_out_of_range_is_a_protocol_violation() {
        // Arrange: DEFAULT PUBLISHER GROUP ORDER (0x22) of 3 or 0, in the
        // mutable list, inside Immutable Properties, and before a valid one
        let cases = [
            vec![varint_property(0x22, 3)],
            vec![varint_property(0x22, 0)],
            vec![immutable(&[varint_property(0x22, 3)])],
            vec![
                immutable(&[varint_property(0x22, 3)]),
                varint_property(0x22, 1),
            ],
        ];
        for properties in cases {
            let mut payload = BytesMut::new();
            put_vi64(&mut payload, 1);
            put_parameters(Revision::Draft18, &mut payload, &[]).unwrap();
            put_key_value_pairs(&mut payload, &properties).unwrap();

            // Act
            let result = decode_message(Revision::Draft18, SUBSCRIBE_OK, payload.freeze());

            // Assert: §12.5
            assert!(
                matches!(
                    result,
                    Err(DecodeError::Violation {
                        code: TerminationErrorCode::ProtocolViolation,
                        ..
                    })
                ),
                "{properties:?}: {result:?}"
            );
        }
    }

    fn immutable(properties: &[KeyValuePair]) -> KeyValuePair {
        let mut contents = BytesMut::new();
        put_key_value_pairs(&mut contents, properties).unwrap();
        KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(contents.freeze()),
        }
    }

    fn raw_immutable(contents: &'static [u8]) -> KeyValuePair {
        KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(Bytes::from_static(contents)),
        }
    }

    fn messages_carrying(properties: &[KeyValuePair]) -> [BytesMut; 3] {
        let mut encoded = BytesMut::new();
        put_key_value_pairs(&mut encoded, properties).unwrap();
        messages_ending_with(&encoded)
    }

    fn messages_ending_with(properties: &[u8]) -> [BytesMut; 3] {
        let mut subscribe_ok = BytesMut::new();
        put_vi64(&mut subscribe_ok, 1);
        put_parameters(Revision::Draft18, &mut subscribe_ok, &[]).unwrap();
        subscribe_ok.put_slice(properties);
        let mut publish = BytesMut::new();
        put_vi64(&mut publish, 1);
        put_full_track_name(
            &mut publish,
            &TrackNamespace::from(["ns"]),
            &TrackName::from("track"),
        )
        .unwrap();
        put_vi64(&mut publish, 2);
        put_parameters(Revision::Draft18, &mut publish, &[Parameter::Forward(true)]).unwrap();
        publish.put_slice(properties);
        let mut fetch_ok = BytesMut::new();
        fetch_ok.put_u8(0);
        put_location(&mut fetch_ok, &location(1, 0));
        put_parameters(Revision::Draft18, &mut fetch_ok, &[]).unwrap();
        fetch_ok.put_slice(properties);
        [
            frame(Revision::Draft18, SUBSCRIBE_OK, &subscribe_ok).unwrap(),
            frame(Revision::Draft18, PUBLISH, &publish).unwrap(),
            frame(Revision::Draft18, FETCH_OK, &fetch_ok).unwrap(),
        ]
    }

    fn held_track_properties(framed: BytesMut) -> TrackProperties {
        match decode(framed) {
            Message::SubscribeOk(ok) => ok.into_subscribe_ok(1).track_properties,
            Message::Publish { publish, .. } => publish.track_properties,
            Message::FetchOk(ok) => ok.into_fetch_ok(1, GroupOrder::Ascending).track_properties,
            message => panic!("expected a message with Track Properties, got {message:?}"),
        }
    }

    fn sent_again(framed: BytesMut) -> BytesMut {
        match decode(framed) {
            Message::SubscribeOk(ok) => {
                encode_subscribe_ok(Revision::Draft18, &ok.into_subscribe_ok(1))
            }
            Message::Publish { publish, .. } => encode_publish(Revision::Draft18, &publish, None),
            Message::FetchOk(ok) => encode_fetch_ok(
                Revision::Draft18,
                &ok.into_fetch_ok(1, GroupOrder::Ascending),
                None,
                None,
            ),
            message => panic!("expected a message with Track Properties, got {message:?}"),
        }
        .unwrap()
    }

    #[test]
    fn track_properties_inside_immutable_properties_are_found() {
        // Arrange
        let messages = messages_carrying(&[immutable(&[varint_property(0x04, 50)])]);

        // Act
        let found = messages.map(held_track_properties);

        // Assert: §12.7
        for track_properties in found {
            assert_eq!(track_properties.max_cache_duration(), Some(50));
        }
        assert_eq!(
            default_publisher_priority(&TrackProperties::from_pairs(vec![immutable(&[
                varint_property(0x0E, 9)
            ])])),
            9
        );
        assert!(has_mandatory_track_property(
            Version::Draft18,
            &TrackProperties::from_pairs(vec![immutable(&[varint_property(0x4000, 1)])])
        ));
    }

    fn application_properties() -> [KeyValuePair; 2] {
        [
            varint_property(0x38, 1),
            KeyValuePair {
                key: 0x3801,
                value: VariantType::Odd(Bytes::from_static(b"app")),
            },
        ]
    }

    #[test]
    fn the_model_holds_every_received_track_property() {
        // Arrange
        let mut properties = vec![
            varint_property(0x02, 200),
            varint_property(0x04, 5_000),
            immutable_application_property(),
            varint_property(0x22, 2),
        ];
        properties.extend(application_properties());

        // Act
        let held = messages_carrying(&properties).map(held_track_properties);

        // Assert: §2.5, the accessors read the same list
        for track_properties in held {
            assert_eq!(
                track_properties,
                TrackProperties::from_pairs(properties.clone())
            );
            assert_eq!(track_properties.delivery_timeout(), Some(200));
            assert_eq!(track_properties.max_cache_duration(), Some(5_000));
            assert_eq!(track_properties.group_order(), Some(GroupOrder::Descending));
        }
    }

    #[test]
    fn track_properties_are_sent_again_byte_identical() {
        // Arrange: MAX_CACHE_DURATION in the mutable list, then inside
        // Immutable Properties with 50 in two bytes
        let mut in_mutable_list = vec![
            varint_property(0x02, 200),
            varint_property(0x04, 5_000),
            varint_property(0x06, 7),
            immutable_application_property(),
            varint_property(0x0E, 9),
            varint_property(0x22, 2),
        ];
        in_mutable_list.extend(application_properties());
        let mut inside_immutable = vec![
            raw_immutable(&[0x04, 0x80, 0x32, 0x34, 0x05]),
            varint_property(0x22, 1),
        ];
        inside_immutable.extend(application_properties());
        for properties in [in_mutable_list, inside_immutable] {
            for received in messages_carrying(&properties) {
                // Act
                let expected = received.clone();
                let sent = sent_again(received);

                // Assert
                assert_eq!(sent, expected, "{properties:?}");
            }
        }
    }

    const NON_MINIMAL_UNKNOWN_PROPERTIES: &[u8] = &[0x38, 0x80, 0x05, 0x80, 0x02, 0x01];

    #[test]
    fn unknown_properties_in_non_minimal_varints_are_sent_again_byte_identical() {
        for received in messages_ending_with(NON_MINIMAL_UNKNOWN_PROPERTIES) {
            // Act
            let expected = received.clone();
            let sent = sent_again(received);

            // Assert: draft-18 §2.5, a relay does not modify a property it
            // does not support
            assert_eq!(sent, expected);
        }
    }

    #[test]
    fn a_message_without_a_default_publisher_group_order_is_sent_again_without_one() {
        for received in messages_ending_with(&[0x38, 0x01]) {
            // Act
            let expected = received.clone();
            let sent = sent_again(received);

            // Assert: draft-18 §2.5 / §12.5, the omitted default is not added
            assert_eq!(sent, expected);
        }
    }

    fn subscribe_ok_changed(properties: &[u8], change: impl FnOnce(&mut SubscribeOk)) -> BytesMut {
        let [received, _, _] = messages_ending_with(properties);
        let Message::SubscribeOk(ok) = decode(received) else {
            unreachable!("messages_ending_with lays out a SUBSCRIBE_OK first");
        };
        let mut subscribe_ok = ok.into_subscribe_ok(1);
        change(&mut subscribe_ok);
        encode_subscribe_ok(Revision::Draft18, &subscribe_ok).unwrap()
    }

    #[test]
    fn setting_the_delivery_timeout_replaces_the_received_one() {
        // Arrange: OBJECT_DELIVERY_TIMEOUT 100
        let received = [0x02, 0x64];

        // Act
        let sent = subscribe_ok_changed(&received, |ok| {
            ok.track_properties.set_delivery_timeout(Some(200))
        });

        // Assert: the set value is the only one sent
        let [expected, _, _] = messages_ending_with(&[0x02, 0x80, 0xC8]);
        assert_eq!(sent, expected);
    }

    #[test]
    fn setting_one_property_keeps_the_received_bytes_of_the_others() {
        // Arrange: MAX_CACHE_DURATION 16, then the application property 0x38
        // whose value 5 takes two bytes
        let received = [0x04, 0x10, 0x34, 0x80, 0x05];

        // Act
        let sent = subscribe_ok_changed(&received, |ok| {
            ok.track_properties.set_max_cache_duration(Some(50))
        });

        // Assert: draft-18 §2.5, only the changed property is encoded afresh
        let [expected, _, _] = messages_ending_with(&[0x04, 0x32, 0x34, 0x80, 0x05]);
        assert_eq!(sent, expected);
    }

    mod properties {
        use crate::modules::moqt::control_plane::control_messages::messages::fetch::FetchParams;
        use crate::modules::moqt::control_plane::error_codes::PublishDoneCode;
        use crate::modules::moqt::version::draft18::Revision;
        use bytes::BytesMut;
        use proptest::prelude::*;

        use super::super::{
            DecodeError, MAX_URI_LENGTH, Message, RequestErrorMessage, decode_message,
            encode_fetch, encode_publish, encode_publish_done, encode_range_filter_update,
            encode_redirect, encode_subscribe, encode_subscribe_namespace, take_message,
        };
        use crate::modules::extensions::name_reader::MAX_REASON_PHRASE_LENGTH;
        use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
            filter_type::FilterType, group_order::GroupOrder,
        };
        use crate::modules::moqt::control_plane::{
            error_codes::RequestErrorCode, redirect::Redirect,
        };
        use crate::modules::test_support::control_message_strategies::{
            draft18_fetch, draft18_publish, draft18_subscribe, draft18_subscribe_namespace,
            object_range_filters, publish_done_code, range_filter_update, reason_phrase, redirect,
        };
        use crate::modules::test_support::object_strategies::vi64;

        fn revision() -> impl Strategy<Value = Revision> {
            prop_oneof![Just(Revision::Draft18), Just(Revision::Draft23)]
        }

        fn decode(revision: Revision, mut framed: BytesMut) -> Result<Message, DecodeError> {
            let (message_type, payload) = take_message(revision, &mut framed)?;
            if !framed.is_empty() {
                return Err(DecodeError::protocol_violation("bytes after the message"));
            }
            decode_message(revision, message_type, payload)
        }

        /// §2.4.1 and the 8,192 bytes `get_uri` reads: a Redirect beyond them
        /// would close the receiver's session, so it is not encoded.
        fn exceeds_limits(redirect: &Redirect) -> bool {
            let fields = redirect.track_namespace.fields();
            let namespace_bytes: usize = fields.iter().map(|field| field.len()).sum();
            redirect.connect_uri.len() as u64 > MAX_URI_LENGTH
                || fields.len() > 32
                || namespace_bytes + redirect.track_name.as_bytes().len() > 4096
        }

        fn ends_before_start(filter: &FilterType) -> bool {
            matches!(filter, FilterType::AbsoluteRange { location, end_group } if *end_group < location.group_id)
        }

        proptest! {
            #[test]
            fn a_subscribe_decodes_to_itself_unless_it_cannot_be_sent(revision in revision(), mut subscribe in draft18_subscribe(), filters in object_range_filters()) {
                // Arrange: only draft-23 has Range Filters
                if revision == Revision::Draft23 {
                    subscribe.range_filters = filters;
                }
                let unsendable = ends_before_start(&subscribe.filter_type);

                // Act
                let encoded = encode_subscribe(revision, &subscribe);

                // Assert
                prop_assert_eq!(encoded.is_err(), unsendable);
                if let Ok(framed) = encoded {
                    prop_assert_eq!(decode(revision, framed), Ok(Message::Subscribe(subscribe, None)));
                }
            }

            #[test]
            fn a_subscribe_namespace_decodes_to_itself(revision in revision(),
                message in draft18_subscribe_namespace(),
            ) {
                // Act
                let decoded = decode(revision, encode_subscribe_namespace(revision, &message).unwrap());

                // Assert
                prop_assert_eq!(decoded, Ok(Message::SubscribeNamespace(message)));
            }

            #[test]
            fn a_publish_decodes_to_itself(revision in revision(), publish in draft18_publish()) {
                // Act
                let decoded = decode(revision, encode_publish(revision, &publish, None).unwrap());

                // Assert
                prop_assert_eq!(
                    decoded,
                    Ok(Message::Publish {
                        publish,
                        settings: Default::default()
                    })
                );
            }

            #[test]
            fn a_fetch_decodes_to_itself_with_the_publishers_order_read_as_ascending(revision in revision(),
                mut fetch in draft18_fetch(),
                filters in object_range_filters(),
            ) {
                if revision == Revision::Draft23 {
                    fetch.range_filters = filters;
                }

                // Arrange: §10.2.8, an omitted GROUP_ORDER in FETCH is Ascending, and draft-18 has no value for the publisher's order
                let mut expected = fetch.clone();
                if expected.group_order == GroupOrder::Publisher {
                    expected.group_order = GroupOrder::Ascending;
                }

                // draft-23 has no Joining FETCH, and no range that ends in a
                // group before the one it starts in.
                let unsendable = revision == Revision::Draft23
                    && !matches!(
                        fetch.fetch_params,
                        FetchParams::Standalone { start_location, end_location, .. }
                            if end_location.group_id >= start_location.group_id
                    );

                // Act
                let encoded = encode_fetch(revision, &fetch);

                // Assert
                prop_assert_eq!(encoded.is_err(), unsendable);
                if let Ok(framed) = encoded {
                    prop_assert_eq!(decode(revision, framed), Ok(Message::Fetch(expected)));
                }
            }

            #[test]
            fn a_range_filter_update_decodes_to_itself(request_id in vi64(), update in range_filter_update()) {
                // Act
                let decoded = decode(
                    Revision::Draft23,
                    encode_range_filter_update(Revision::Draft23, request_id, &update).unwrap(),
                );

                // Assert
                let Ok(Message::RequestUpdate(decoded)) = decoded else {
                    return Err(TestCaseError::fail(format!("decoded {decoded:?}")));
                };
                prop_assert_eq!(decoded.request_id, request_id);
                prop_assert!(decoded.parameters.is_empty() && decoded.fill.is_none());
                prop_assert_eq!(decoded.range_filters, update);
            }

            #[test]
            fn a_redirect_decodes_to_itself_unless_it_exceeds_the_limits(revision in revision(),
                redirect in redirect(),
            ) {
                // Arrange
                let unsendable = exceeds_limits(&redirect);

                // Act
                let encoded = encode_redirect(revision, &redirect, "");

                // Assert
                prop_assert_eq!(encoded.is_err(), unsendable);
                if let Ok(framed) = encoded {
                    prop_assert_eq!(
                        decode(revision, framed),
                        Ok(Message::RequestError(RequestErrorMessage {
                            code: RequestErrorCode::Redirect,
                            reason: String::new(),
                            redirect: Some(redirect),
                        }))
                    );
                }
            }

            #[test]
            fn a_publish_done_decodes_to_itself_with_its_reason_cut_to_1024_bytes(revision in revision(),
                code in publish_done_code(),
                stream_count in vi64(),
                reason in reason_phrase(),
            ) {
                // Act
                let decoded = decode(revision, encode_publish_done(revision, code, stream_count, &reason).unwrap());

                // Assert: §1.4.4, the longest prefix within 1,024 bytes that ends on a character
                let Ok(Message::PublishDone(done)) = decoded else {
                    return Err(TestCaseError::fail(format!("decoded {decoded:?}")));
                };
                // draft-23 has no SUBSCRIPTION_ENDED.
                let expected_code = match code {
                    PublishDoneCode::SubscriptionEnded if revision == Revision::Draft23 => {
                        PublishDoneCode::TrackEnded
                    }
                    code => code,
                };
                prop_assert_eq!(done.code, expected_code);
                prop_assert_eq!(done.stream_count, stream_count);
                prop_assert!(reason.starts_with(&done.reason));
                let limit = MAX_REASON_PHRASE_LENGTH as usize;
                let next = reason[done.reason.len()..].chars().next();
                prop_assert!(next.is_none_or(|next| done.reason.len() + next.len_utf8() > limit));
            }
        }
    }
}
