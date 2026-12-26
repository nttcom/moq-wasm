//! The control messages whose bytes or allowed parameters draft-23 changes.

use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
use bytes::{Buf, BufMut, Bytes, BytesMut};

use super::{
    DEFAULT_SUBSCRIBER_PRIORITY, GOAWAY, GoAwayMessage, MAX_URI_LENGTH, Message, NAMESPACE,
    NAMESPACE_DONE, NAMESPACE_PARAMETERS, PUBLISH, PUBLISH_BLOCKED, PUBLISH_DONE,
    PUBLISH_NAMESPACE, PublishBlockedMessage, PublishDoneMessage, REQUEST_ERROR, REQUEST_OK,
    REQUEST_UPDATE, RequestErrorMessage, RequestOkMessage, RequestUpdateMessage, SETUP, SUBSCRIBE,
    SUBSCRIBE_NAMESPACE, SUBSCRIBE_OK, SUBSCRIBE_TRACKS, SubscribeOkMessage, TRACK_STATUS,
    UNFILTERED, decode_namespace_request, decode_publish, decode_setup, decode_subscribe_head,
    get_track_properties, get_uri, publish_namespace, put_string, subscribe_from,
    subscribe_namespace, tokens, trace_context,
};
use crate::modules::moqt::control_plane::{
    control_messages::{
        key_value_pair::VariantType,
        messages::{
            fetch::{Fetch, FetchParams},
            parameters::{
                filter_type::FilterType,
                group_order::GroupOrder,
                location::Location,
                range_filter::{
                    FilterKind, RangeFilterChange, RangeFilterDecodeError, RangeFilterUpdate,
                    RangeFilters,
                },
            },
            subscribe::Subscribe,
            subscribe_namespace::SubscribeNamespace,
        },
    },
    error_codes::RequestErrorCode,
    redirect::Redirect,
};
use crate::modules::moqt::version::draft18::{
    Revision,
    codec::{
        CloseCode, DecodeError, get_full_track_name, get_key_value_pairs, get_reason_phrase,
        get_track_namespace, get_vi64, put_full_track_name, put_vi64, take,
    },
    error_codes::{publish_done_code_from_wire, request_error_code_from_wire},
    parameters::{
        AUTHORIZATION_TOKEN, EXPIRES, FILL_PARAMETERS, FILL_TIMEOUT, GROUP_ORDER,
        INCLUDE_PROPERTIES, LARGEST_OBJECT, LocationFilter, NEW_GROUP_REQUEST,
        OBJECT_DELIVERY_TIMEOUT, OBJECT_PROPERTY_FILTER, OBJECTID_FILTER, PAUSED, PRIORITY_FILTER,
        Parameter, RENDEZVOUS_TIMEOUT, SUBGROUP_DELIVERY_TIMEOUT, SUBGROUP_FILTER,
        SUBSCRIBE_TRACKS_ID, SUBSCRIBER_PRIORITY, SUBSCRIPTION_FILTER, TRACE_CONTEXT,
        TRACK_NAMESPACE_PREFIX, TRACK_PROPERTY_FILTER, get_parameters, put_parameters,
    },
    served_fill::FillRequest,
};

const PUBLISH_STATE_NOTIFY: u64 = 0x22;

const SUBSCRIBE_PARAMETERS: &[u64] = &[
    OBJECT_DELIVERY_TIMEOUT,
    AUTHORIZATION_TOKEN,
    RENDEZVOUS_TIMEOUT,
    SUBGROUP_DELIVERY_TIMEOUT,
    PAUSED,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    GROUP_ORDER,
    FILL_PARAMETERS,
    SUBGROUP_FILTER,
    OBJECTID_FILTER,
    PRIORITY_FILTER,
    OBJECT_PROPERTY_FILTER,
    NEW_GROUP_REQUEST,
    INCLUDE_PROPERTIES,
    TRACE_CONTEXT,
];
const TRACK_STATUS_PARAMETERS: &[u64] = &[AUTHORIZATION_TOKEN, INCLUDE_PROPERTIES];
const PUBLISH_PARAMETERS: &[u64] = &[
    OBJECT_DELIVERY_TIMEOUT,
    AUTHORIZATION_TOKEN,
    SUBGROUP_DELIVERY_TIMEOUT,
    EXPIRES,
    LARGEST_OBJECT,
    PAUSED,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    GROUP_ORDER,
    FILL_PARAMETERS,
    SUBSCRIBE_TRACKS_ID,
    TRACE_CONTEXT,
];
const FETCH_PARAMETERS: &[u64] = &[
    AUTHORIZATION_TOKEN,
    FILL_TIMEOUT,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    GROUP_ORDER,
    SUBGROUP_FILTER,
    OBJECTID_FILTER,
    PRIORITY_FILTER,
    OBJECT_PROPERTY_FILTER,
    INCLUDE_PROPERTIES,
    TRACE_CONTEXT,
];
const SUBSCRIBE_TRACKS_PARAMETERS: &[u64] = &[
    OBJECT_DELIVERY_TIMEOUT,
    AUTHORIZATION_TOKEN,
    SUBGROUP_DELIVERY_TIMEOUT,
    PAUSED,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    GROUP_ORDER,
    FILL_PARAMETERS,
    SUBGROUP_FILTER,
    OBJECTID_FILTER,
    PRIORITY_FILTER,
    OBJECT_PROPERTY_FILTER,
    TRACK_PROPERTY_FILTER,
    INCLUDE_PROPERTIES,
    TRACE_CONTEXT,
];
const REQUEST_UPDATE_PARAMETERS: &[u64] = &[
    OBJECT_DELIVERY_TIMEOUT,
    AUTHORIZATION_TOKEN,
    SUBGROUP_DELIVERY_TIMEOUT,
    PAUSED,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    FILL_PARAMETERS,
    SUBGROUP_FILTER,
    OBJECTID_FILTER,
    PRIORITY_FILTER,
    OBJECT_PROPERTY_FILTER,
    TRACK_PROPERTY_FILTER,
    NEW_GROUP_REQUEST,
    TRACK_NAMESPACE_PREFIX,
];
const OK_PARAMETERS: &[u64] = &[EXPIRES, LARGEST_OBJECT];
/// §9.15 names no parameter for NAMESPACE; these are read and ignored.
const ADVERTISEMENT_PARAMETERS: &[u64] = &[AUTHORIZATION_TOKEN, EXPIRES, TRACE_CONTEXT];
const STATE_NOTIFY_PARAMETERS: &[u64] = &[LARGEST_OBJECT, PAUSED, SUBSCRIPTION_FILTER];

const REDIRECT_DETAIL: u64 = 0x01;
const UNSUPPORTED_PROPERTY_DETAIL: u64 = 0x02;

/// Why a well-formed request is answered with REQUEST_ERROR instead of being
/// served.
type Refusal = (RequestErrorCode, &'static str);

/// The Range Filter parameters of one message. A malformed one is an error,
/// which closes the session; an invalid one or a repeated filter refuses the
/// request (§3.3.2).
fn range_filters(
    parameters: &[Parameter],
) -> Result<Result<RangeFilterUpdate, Refusal>, DecodeError> {
    let mut changes = Vec::new();
    let mut invalid = None;
    for parameter in parameters {
        let Parameter::RangeFilter { kind, value } = parameter else {
            continue;
        };
        let Ok(kind) = FilterKind::try_from(*kind) else {
            unreachable!("only the five filter types are read as range filters")
        };
        match RangeFilterChange::decode_value(kind, &mut value.clone()) {
            Ok(change) => changes.push(change),
            Err(RangeFilterDecodeError::Malformed(error)) => return Err(error),
            Err(RangeFilterDecodeError::Invalid(error)) => invalid = Some(error),
        }
    }
    let update = match invalid {
        Some(error) => Err(error),
        None => RangeFilterUpdate::new(changes),
    };
    Ok(update.map_err(|error| {
        tracing::debug!(%error, "a request carries an invalid range filter");
        (RequestErrorCode::InvalidFilter, "invalid range filter")
    }))
}

/// The filters a request starts with: a Length of 0 sets none.
fn in_force(update: RangeFilterUpdate) -> RangeFilters {
    let mut filters = RangeFilters::default();
    filters.apply(update);
    filters
}

fn tracks_option(parameters: &[Parameter], range_filters: RangeFilters) -> SubscribeTracksOption {
    let mut option = SubscribeTracksOption {
        range_filters,
        ..SubscribeTracksOption::default()
    };
    for parameter in parameters {
        match parameter {
            Parameter::Forward(forward) => option.forward = *forward,
            Parameter::SubscriberPriority(priority) => option.subscriber_priority = Some(*priority),
            Parameter::GroupOrder(order) => option.group_order = *order,
            Parameter::SubscriptionFilter(filter) => option.filter_type = Some(*filter),
            Parameter::ObjectDeliveryTimeout(timeout) => option.delivery_timeout = Some(*timeout),
            _ => {}
        }
    }
    option
}

/// The parameters of one message as the runtime reads them.
struct Served {
    parameters: Vec<Parameter>,
    range_filters: RangeFilterUpdate,
    fill: Option<Box<FillRequest>>,
}

fn served_parameters(parameters: Vec<Parameter>) -> Result<Result<Served, Refusal>, DecodeError> {
    let range_filters = match range_filters(&parameters)? {
        Ok(range_filters) => range_filters,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let mut fill = None;
    let mut served = Vec::with_capacity(parameters.len());
    for parameter in parameters {
        match parameter {
            Parameter::LocationFilter(filter) => match subscription_filter(filter) {
                Ok(filter) => served.push(Parameter::SubscriptionFilter(filter)),
                Err(refusal) => return Ok(Err(refusal)),
            },
            Parameter::FillParameters(inner) => match self::range_filters(&inner)? {
                Ok(range_filters) => fill = Some(Box::new(FillRequest::new(inner, range_filters))),
                Err(refusal) => return Ok(Err(refusal)),
            },
            Parameter::RangeFilter { .. }
            | Parameter::IncludeProperties(_)
            | Parameter::SubscribeTracksId(_) => {}
            parameter => served.push(parameter),
        }
    }
    Ok(Ok(Served {
        parameters: served,
        range_filters,
        fill,
    }))
}

pub(super) fn subscription_filter(filter: LocationFilter) -> Result<FilterType, Refusal> {
    Ok(match filter {
        LocationFilter::None => UNFILTERED,
        LocationFilter::RelativeStart(0) => FilterType::NextGroupStart,
        LocationFilter::NextObject => FilterType::LargestObject,
        LocationFilter::AbsoluteStart(location) => FilterType::AbsoluteStart { location },
        LocationFilter::GroupEnd { start, end_group } => FilterType::AbsoluteRange {
            location: start,
            end_group,
        },
        LocationFilter::RelativeStart(_) => {
            return Err((
                RequestErrorCode::NotSupported,
                "a relative start group before the next one is not supported",
            ));
        }
        LocationFilter::Range { .. } => {
            return Err((
                RequestErrorCode::NotSupported,
                "a subscription filter ending inside a group is not supported",
            ));
        }
    })
}

fn refused(request_id: u64, (code, reason): Refusal) -> Message {
    Message::Refused {
        request_id,
        code,
        reason,
    }
}

pub(super) fn decode_payload(message_type: u64, buf: &mut Bytes) -> Result<Message, DecodeError> {
    const REVISION: Revision = Revision::Draft23;
    Ok(match message_type {
        SETUP => Message::Setup(decode_setup(REVISION, buf)?),
        GOAWAY => Message::GoAway(decode_go_away(buf)?),
        SUBSCRIBE | TRACK_STATUS => {
            let head = decode_subscribe_head(buf)?;
            let allowed = match message_type {
                SUBSCRIBE => SUBSCRIBE_PARAMETERS,
                _ => TRACK_STATUS_PARAMETERS,
            };
            let request_id = head.0;
            match served_parameters(get_parameters(REVISION, buf, allowed)?)? {
                Ok(Served {
                    parameters,
                    range_filters,
                    fill,
                }) => {
                    let subscribe = Subscribe {
                        range_filters: in_force(range_filters),
                        ..subscribe_from(head, parameters)
                    };
                    if message_type == SUBSCRIBE {
                        Message::Subscribe(subscribe, fill)
                    } else {
                        Message::TrackStatus(subscribe)
                    }
                }
                Err(refusal) => refused(request_id, refusal),
            }
        }
        SUBSCRIBE_OK => Message::SubscribeOk(SubscribeOkMessage {
            track_alias: get_vi64(buf)?,
            parameters: get_parameters(REVISION, buf, OK_PARAMETERS)?,
            track_properties: get_track_properties(buf)?,
        }),
        REQUEST_UPDATE => {
            let request_id = get_vi64(buf)?;
            let parameters = get_parameters(REVISION, buf, REQUEST_UPDATE_PARAMETERS)?;
            let parameter_types = parameters
                .iter()
                .map(|parameter| parameter.wire_kind(REVISION))
                .collect();
            match served_parameters(parameters)? {
                Ok(Served {
                    parameters,
                    range_filters,
                    fill,
                }) => Message::RequestUpdate(RequestUpdateMessage {
                    request_id,
                    parameters,
                    range_filters,
                    fill,
                    parameter_types,
                }),
                Err((code, reason)) => Message::RefusedUpdate {
                    request_id,
                    code,
                    reason,
                    parameter_types,
                },
            }
        }
        // The subscription parameters of a PUBLISH other than PAUSED are
        // informative.
        PUBLISH => decode_publish(REVISION, buf, PUBLISH_PARAMETERS)?,
        PUBLISH_DONE => Message::PublishDone(PublishDoneMessage {
            code: publish_done_code_from_wire(REVISION, get_vi64(buf)?),
            stream_count: get_vi64(buf)?,
            reason: get_reason_phrase(buf)?,
        }),
        super::FETCH => decode_fetch(buf)?,
        PUBLISH_NAMESPACE => Message::PublishNamespace(publish_namespace(
            decode_namespace_request(REVISION, buf, NAMESPACE_PARAMETERS)?,
        )),
        SUBSCRIBE_NAMESPACE => Message::SubscribeNamespace(subscribe_namespace(
            decode_namespace_request(REVISION, buf, NAMESPACE_PARAMETERS)?,
        )),
        SUBSCRIBE_TRACKS => {
            let (request_id, track_namespace_prefix, parameters) =
                decode_namespace_request(REVISION, buf, SUBSCRIBE_TRACKS_PARAMETERS)?;
            match served_parameters(parameters)? {
                Ok(Served {
                    parameters,
                    range_filters,
                    ..
                }) => Message::SubscribeTracks {
                    option: Box::new(tracks_option(&parameters, in_force(range_filters))),
                    request: SubscribeNamespace {
                        request_id,
                        track_namespace_prefix,
                        trace_context: trace_context(&parameters),
                        authorization_token: tokens(parameters),
                    },
                },
                Err(refusal) => refused(request_id, refusal),
            }
        }
        NAMESPACE => {
            let suffix = get_track_namespace(buf)?;
            get_parameters(REVISION, buf, ADVERTISEMENT_PARAMETERS)?;
            Message::Namespace(suffix)
        }
        NAMESPACE_DONE => Message::NamespaceDone(get_track_namespace(buf)?),
        // PUBLISH_SKIPPED, the same bytes as draft-18's PUBLISH_BLOCKED.
        PUBLISH_BLOCKED => {
            let (track_namespace_suffix, track_name) = get_full_track_name(buf)?;
            Message::PublishBlocked(PublishBlockedMessage {
                track_namespace_suffix,
                track_name,
            })
        }
        PUBLISH_STATE_NOTIFY => {
            get_parameters(REVISION, buf, STATE_NOTIFY_PARAMETERS)?;
            Message::PublishStateNotify
        }
        REQUEST_OK => Message::RequestOk(RequestOkMessage {
            parameters: get_parameters(REVISION, buf, OK_PARAMETERS)?,
            track_properties: get_track_properties(buf)?,
        }),
        REQUEST_ERROR => Message::RequestError(decode_request_error(buf)?),
        _ => {
            return Err(DecodeError::violation(
                CloseCode::UnexpectedMessage,
                "unknown control message type",
            ));
        }
    })
}

fn decode_go_away(buf: &mut Bytes) -> Result<GoAwayMessage, DecodeError> {
    let new_session_uri = get_uri(buf)?;
    // The sender's timeout is a hint.
    get_vi64(buf)?;
    Ok(GoAwayMessage {
        new_session_uri,
        request_id: None,
    })
}

pub(super) fn go_away_payload(go_away: &GoAwayMessage) -> BytesMut {
    let mut payload = BytesMut::new();
    put_string(&mut payload, &go_away.new_session_uri);
    put_vi64(&mut payload, 0);
    payload
}

/// A range with an end Object ID of 0 covers its whole end Group.
fn decode_fetch(buf: &mut Bytes) -> Result<Message, DecodeError> {
    let (request_id, track_namespace, track_name) = decode_subscribe_head(buf)?;
    let parameters = get_parameters(Revision::Draft23, buf, FETCH_PARAMETERS)?;
    let range_filters = match range_filters(&parameters)? {
        Ok(update) => in_force(update),
        Err(refusal) => return Ok(refused(request_id, refusal)),
    };
    let mut range = (
        Location {
            group_id: 0,
            object_id: 0,
        },
        Location {
            group_id: u64::MAX,
            object_id: 0,
        },
    );
    let mut fetch = Fetch {
        request_id,
        subscriber_priority: DEFAULT_SUBSCRIBER_PRIORITY,
        group_order: GroupOrder::Ascending,
        fetch_params: FetchParams::Standalone {
            track_namespace,
            track_name,
            start_location: range.0,
            end_location: range.1,
        },
        authorization_tokens: vec![],
        fill_timeout: None,
        trace_context: None,
        range_filters,
    };
    for parameter in parameters {
        match parameter {
            Parameter::SubscriberPriority(priority) => fetch.subscriber_priority = priority,
            Parameter::GroupOrder(order) => fetch.group_order = order,
            Parameter::AuthorizationToken(token) => fetch.authorization_tokens.push(token),
            Parameter::FillTimeout(milliseconds) => fetch.fill_timeout = Some(milliseconds),
            Parameter::TraceContext(trace_context) => fetch.trace_context = trace_context,
            Parameter::LocationFilter(filter) => match fetch_range(filter) {
                Ok(filtered) => range = filtered,
                Err(refusal) => return Ok(refused(request_id, refusal)),
            },
            _ => {}
        }
    }
    if let FetchParams::Standalone {
        start_location,
        end_location,
        ..
    } = &mut fetch.fetch_params
    {
        (*start_location, *end_location) = range;
    }
    Ok(Message::Fetch(fetch))
}

/// The Start Location and the End Location as `FetchParams` writes them.
pub(in crate::modules::moqt::version::draft18) fn fetch_range(
    filter: LocationFilter,
) -> Result<(Location, Location), Refusal> {
    let location = |group_id, object_id| Location {
        group_id,
        object_id,
    };
    let (first, last) = (location(0, 0), location(u64::MAX, 0));
    Ok(match filter {
        LocationFilter::None => (first, last),
        LocationFilter::AbsoluteStart(start) => (start, last),
        LocationFilter::GroupEnd { start, end_group } => (start, location(end_group, 0)),
        LocationFilter::Range {
            start,
            end_group,
            end_object,
        } => (start, location(end_group, end_object.wrapping_add(1))),
        LocationFilter::RelativeStart(_) | LocationFilter::NextObject => {
            return Err((
                RequestErrorCode::InvalidRange,
                "a FETCH range relative to the Largest Object is not supported",
            ));
        }
    })
}

fn fetch_filter(start: Location, end: Location) -> anyhow::Result<LocationFilter> {
    if end.group_id == u64::MAX && end.object_id == 0 {
        return Ok(LocationFilter::AbsoluteStart(start));
    }
    anyhow::ensure!(
        end.group_id >= start.group_id,
        "FETCH end group precedes its start"
    );
    Ok(match end.object_id.checked_sub(1) {
        None => LocationFilter::GroupEnd {
            start,
            end_group: end.group_id,
        },
        Some(end_object) => LocationFilter::Range {
            start,
            end_group: end.group_id,
            end_object,
        },
    })
}

pub(super) fn fetch_payload(fetch: &Fetch) -> anyhow::Result<BytesMut> {
    let FetchParams::Standalone {
        track_namespace,
        track_name,
        start_location,
        end_location,
    } = &fetch.fetch_params
    else {
        anyhow::bail!("draft-23 has no Joining FETCH");
    };
    let mut payload = BytesMut::new();
    put_vi64(&mut payload, fetch.request_id);
    put_full_track_name(&mut payload, track_namespace, track_name)?;
    let mut parameters = vec![
        Parameter::SubscriberPriority(fetch.subscriber_priority),
        Parameter::LocationFilter(fetch_filter(*start_location, *end_location)?),
    ];
    if fetch.group_order != GroupOrder::Publisher {
        parameters.push(Parameter::GroupOrder(fetch.group_order));
    }
    parameters.extend(fetch.fill_timeout.map(Parameter::FillTimeout));
    parameters.extend(super::token_parameters(&fetch.authorization_tokens));
    parameters.extend(super::trace_context_parameter(&fetch.trace_context));
    parameters.extend(super::range_filter_parameters(
        fetch.range_filters.changes(),
    ));
    put_parameters(Revision::Draft23, &mut payload, &parameters)?;
    Ok(payload)
}

fn decode_request_error(buf: &mut Bytes) -> Result<RequestErrorMessage, DecodeError> {
    let code = request_error_code_from_wire(Revision::Draft23, get_vi64(buf)?);
    get_vi64(buf)?;
    let reason = get_reason_phrase(buf)?;
    let details = get_key_value_pairs(buf)?;
    let redirect = match code {
        RequestErrorCode::Redirect => Some(
            details
                .into_iter()
                .find_map(|detail| match (detail.key, detail.value) {
                    (REDIRECT_DETAIL, VariantType::Odd(value)) => Some(value),
                    _ => None,
                })
                .ok_or(DecodeError::violation(
                    CloseCode::MalformedMessage,
                    "REDIRECT without its Redirect detail",
                ))
                .and_then(decode_redirect)?,
        ),
        _ => None,
    };
    Ok(RequestErrorMessage {
        code,
        reason,
        redirect,
    })
}

fn decode_redirect(mut detail: Bytes) -> Result<Redirect, DecodeError> {
    let malformed = || {
        DecodeError::violation(
            CloseCode::MalformedMessage,
            "Redirect detail length does not match",
        )
    };
    let mut read = || -> Result<Redirect, DecodeError> {
        let uri_length = get_vi64(&mut detail)?;
        if uri_length > MAX_URI_LENGTH {
            return Err(DecodeError::violation(
                CloseCode::FieldLengthExceeded,
                "URI longer than 8192 bytes",
            ));
        }
        let connect_uri = String::from_utf8(take(&mut detail, uri_length as usize)?.to_vec())
            .map_err(|_| DecodeError::violation(CloseCode::InvalidField, "string is not UTF-8"))?;
        let (track_namespace, track_name) = get_full_track_name(&mut detail)?;
        Ok(Redirect {
            connect_uri,
            track_namespace,
            track_name,
        })
    };
    let redirect = read().map_err(|error| match error {
        DecodeError::NeedMoreData => malformed(),
        violation => violation,
    })?;
    if detail.has_remaining() {
        return Err(malformed());
    }
    Ok(redirect)
}

pub(super) fn put_redirect_detail(
    payload: &mut BytesMut,
    redirect: &Redirect,
) -> anyhow::Result<()> {
    let mut detail = BytesMut::new();
    super::put_redirect(&mut detail, redirect)?;
    put_vi64(payload, REDIRECT_DETAIL);
    put_vi64(payload, detail.len() as u64);
    payload.put_slice(&detail);
    Ok(())
}

pub(super) fn put_unsupported_property_detail(payload: &mut BytesMut, property: u64) {
    put_vi64(payload, UNSUPPORTED_PROPERTY_DETAIL);
    put_vi64(payload, property);
}

/// Byte strings written from draft-ietf-moq-transport-23, not from the encoder.
#[cfg(test)]
mod tests {
    #![allow(
        clippy::single_range_in_vec_init,
        reason = "a filter may hold one range"
    )]

    use bytes::BytesMut;

    use super::super::{
        GoAwayMessage, Message, RequestUpdateMessage, SetupMessage, decode_message,
        encode_empty_request_ok, encode_fetch, encode_fetch_ok, encode_go_away,
        encode_publish_done, encode_publish_ok_update, encode_range_filter_update, encode_redirect,
        encode_setup, encode_subscribe, encode_unsupported_property, publish_ok_changes,
        take_message,
    };
    use super::{OBJECT_PROPERTY_FILTER, PRIORITY_FILTER};
    use crate::modules::moqt::control_plane::{
        control_messages::messages::{
            fetch::{Fetch, FetchParams},
            fetch_ok::FetchOk,
            parameters::{
                filter_type::FilterType,
                group_order::GroupOrder,
                range_filter::{
                    FilterKind, FilterTarget, RangeFilter, RangeFilterChange, RangeFilterUpdate,
                    RangeFilters,
                },
                track_properties::TrackProperties,
            },
            publish_ok::PublishOk,
            subscribe::Subscribe,
        },
        error_codes::{PublishDoneCode, RequestErrorCode},
        redirect::Redirect,
    };
    use crate::modules::moqt::names::{TrackName, TrackNamespace};
    use crate::modules::moqt::version::draft18::Revision;
    use crate::modules::moqt::version::draft18::parameters::Parameter;
    use crate::modules::test_support::location;

    fn decode(bytes: &[u8]) -> Message {
        let mut buf = BytesMut::from(bytes);
        let (message_type, payload) = take_message(Revision::Draft23, &mut buf).unwrap();
        assert!(buf.is_empty());
        decode_message(Revision::Draft23, message_type, payload).unwrap()
    }

    #[test]
    fn goaway_has_a_uri_and_a_timeout_and_no_request_id() {
        // Arrange: Type 0x10, Length 3, URI "u", Timeout 0
        let bytes = [0x10, 0x03, 0x01, b'u', 0x00];
        let go_away = GoAwayMessage {
            new_session_uri: "u".to_string(),
            request_id: None,
        };

        // Act
        let encoded = encode_go_away(Revision::Draft23, &go_away).unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
        assert!(matches!(
            decode(&bytes),
            Message::GoAway(decoded) if decoded.new_session_uri == "u" && decoded.request_id.is_none()
        ));
    }

    #[test]
    fn subscribe_parameters_are_paused_priority_and_an_unprefixed_location_filter() {
        // Arrange: Request ID 2, ("ns"), "t", PAUSED=1, SUBSCRIBER_PRIORITY=200,
        // LOCATION_FILTER Next Object
        let bytes = [
            0x03, 0x0E, 0x02, 0x01, 0x02, b'n', b's', 0x01, b't', 0x03, 0x11, 0x01, 0x0F, 0xC8,
            0x01, 0x05,
        ];

        // Act
        let Message::Subscribe(subscribe, _) = decode(&bytes) else {
            panic!("expected SUBSCRIBE");
        };

        // Assert
        assert_eq!(subscribe.request_id, 2);
        assert_eq!(subscribe.track_namespace, TrackNamespace::from(["ns"]));
        assert_eq!(subscribe.track_name, TrackName::from("t"));
        assert!(!subscribe.forward);
        assert_eq!(subscribe.subscriber_priority, 200);
        assert_eq!(subscribe.filter_type, FilterType::LargestObject);
    }

    /// OBJECT_ID_FILTER (0x26): SetID 0, Object 0 alone. OBJECT_PROPERTY_FILTER
    /// (0x28): SetID 1, property 0x06 from 0 to 40.
    fn keyframe_or_quiet_filters() -> RangeFilters {
        RangeFilters::new(vec![
            RangeFilter::new(0, FilterTarget::ObjectId, vec![0..=0]).unwrap(),
            RangeFilter::new(1, FilterTarget::ObjectProperty(0x06), vec![0..=40]).unwrap(),
        ])
        .unwrap()
    }

    #[test]
    fn subscribe_carries_range_filters() {
        // Arrange: Request ID 2, ("ns"), "t", PAUSED=0, SUBSCRIBER_PRIORITY=128,
        // LOCATION_FILTER Next Object, then 0x26 and 0x28
        let bytes = [
            0x03, 0x19, 0x02, 0x01, 0x02, b'n', b's', 0x01, b't', 0x05, 0x11, 0x00, 0x0F, 0x80,
            0x01, 0x05, 0x05, 0x03, 0x00, 0x00, 0x00, 0x02, 0x04, 0x01, 0x06, 0x00, 0x28,
        ];
        let subscribe = Subscribe {
            request_id: 2,
            track_namespace: TrackNamespace::from(["ns"]),
            track_name: TrackName::from("t"),
            subscriber_priority: 128,
            group_order: GroupOrder::Publisher,
            forward: true,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
            range_filters: keyframe_or_quiet_filters(),
        };

        // Act
        let encoded = encode_subscribe(Revision::Draft23, &subscribe).unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
        assert_eq!(decode(&bytes), Message::Subscribe(subscribe, None));
    }

    #[test]
    fn request_update_replaces_one_filter_kind_and_removes_another() {
        // Arrange: REQUEST_UPDATE 2, PRIORITY_FILTER (0x27) SetID 0 from 0 to
        // 100, then OBJECT_PROPERTY_FILTER (0x28) of Length 0
        let bytes = [
            0x02, 0x09, 0x02, 0x02, 0x27, 0x03, 0x00, 0x00, 0x64, 0x01, 0x00,
        ];
        let update = RangeFilterUpdate::new(vec![
            RangeFilterChange::Set(
                RangeFilter::new(0, FilterTarget::PublisherPriority, vec![0..=100]).unwrap(),
            ),
            RangeFilterChange::Remove(FilterKind::ObjectProperty),
        ])
        .unwrap();

        // Act
        let encoded = encode_range_filter_update(Revision::Draft23, 2, &update).unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
        assert_eq!(
            decode(&bytes),
            Message::RequestUpdate(RequestUpdateMessage {
                request_id: 2,
                parameters: vec![],
                range_filters: update,
                fill: None,
                parameter_types: vec![PRIORITY_FILTER, OBJECT_PROPERTY_FILTER],
            })
        );
    }

    #[test]
    fn subscribe_tracks_carries_a_track_property_filter() {
        // Arrange: Request ID 2, ("ns"), TRACK_PROPERTY_FILTER (0x29): SetID 0,
        // property 0x06 from 1 on
        let bytes = [
            0x51, 0x0B, 0x02, 0x01, 0x02, b'n', b's', 0x01, 0x29, 0x03, 0x00, 0x06, 0x01,
        ];

        // Act
        let decoded = decode(&bytes);

        // Assert
        let Message::SubscribeTracks { option, .. } = decoded else {
            panic!("decoded {decoded:?}");
        };
        let expected =
            RangeFilter::new(0, FilterTarget::TrackProperty(0x06), vec![1..=u64::MAX]).unwrap();
        assert_eq!(
            option.range_filters,
            RangeFilters::new(vec![expected]).unwrap()
        );
    }

    #[test]
    fn setup_advertises_max_filter_ranges_unless_it_is_zero() {
        // Arrange: MAX_FILTER_RANGES (0x06) = 8
        let advertised = [0xAF, 0x00, 0x02, 0x06, 0x08];
        let setup = SetupMessage {
            max_filter_ranges: 8,
            ..Default::default()
        };
        // MOQT_IMPLEMENTATION (0x07) follows it in the ascending option types.
        let among_others = SetupMessage {
            path: Some("/moq".to_string()),
            implementation: Some("moqt".to_string()),
            ..setup.clone()
        };

        // Act
        let encoded = encode_setup(Revision::Draft23, &setup).unwrap();
        let unset = encode_setup(Revision::Draft23, &SetupMessage::default()).unwrap();
        let draft18 = encode_setup(Revision::Draft18, &setup).unwrap();

        // Assert
        assert_eq!(&encoded[..], advertised);
        assert_eq!(decode(&advertised), Message::Setup(setup));
        let others = encode_setup(Revision::Draft23, &among_others).unwrap();
        assert_eq!(decode(&others), Message::Setup(among_others));
        assert_eq!(&unset[..], [0xAF, 0x00, 0x00]);
        assert_eq!(
            draft18,
            encode_setup(Revision::Draft18, &SetupMessage::default()).unwrap()
        );
    }

    #[test]
    fn only_a_draft23_setup_reads_the_draft23_setup_options() {
        // Arrange: MAX_FILTER_RANGES (0x06) = 8 and MAX_REQUEST_UPDATES (0x08)
        // = 2 in a SETUP, whose length is a vi64 on draft-23 and two bytes on
        // draft-18
        let options = [0x06, 0x08, 0x02, 0x02];

        for (revision, length, limits) in [
            (Revision::Draft23, &[0x04][..], (8, 2)),
            (Revision::Draft18, &[0x00, 0x04][..], (0, 0)),
        ] {
            let mut buf = BytesMut::from(&[&[0xAF, 0x00][..], length, &options].concat()[..]);
            let (message_type, payload) = take_message(revision, &mut buf).unwrap();

            // Act
            let decoded = decode_message(revision, message_type, payload).unwrap();

            // Assert: draft-18 §10.3 ignores an option it does not define
            let Message::Setup(setup) = decoded else {
                panic!("expected SETUP, got {decoded:?}");
            };
            assert_eq!(
                (setup.max_filter_ranges, setup.max_request_updates),
                limits,
                "{revision:?}"
            );
        }
    }

    #[test]
    fn max_control_message_size_is_checked_only_on_draft23() {
        // Arrange: MAX_CONTROL_MESSAGE_SIZE (0x09) holding 65534 and 65535
        for (size, revision, accepted) in [
            ([0xC0, 0xFF, 0xFF], Revision::Draft23, true),
            ([0xC0, 0xFF, 0xFE], Revision::Draft23, false),
            ([0xC0, 0xFF, 0xFE], Revision::Draft18, true),
        ] {
            let payload = [&[0x09, 0x03][..], &size].concat();
            // Its length is a vi64 on draft-23 and two bytes on draft-18.
            let length: &[u8] = match revision {
                Revision::Draft23 => &[0x05],
                _ => &[0x00, 0x05],
            };
            let framed = [&[0xAF, 0x00][..], length, &payload].concat();
            let mut buf = BytesMut::from(&framed[..]);
            let (message_type, payload) = take_message(revision, &mut buf).unwrap();

            // Act
            let decoded = decode_message(revision, message_type, payload);

            // Assert: draft-23 §9.1.5
            assert_eq!(
                decoded.is_ok(),
                accepted,
                "{revision:?} {size:?}: {decoded:?}"
            );
        }
    }

    #[test]
    fn an_invalid_or_repeated_range_filter_refuses_the_request() {
        // Arrange: SUBSCRIBE 2 with SUBGROUP_FILTER holding a SetID and no
        // range, a property filter of the odd type 0x07, and the same
        // (0x26, SetID 0) twice
        let head = [0x02, 0x01, 0x02, b'n', b's', 0x01, b't'];
        let parameters: [&[u8]; 3] = [
            &[0x01, 0x25, 0x01, 0x00],
            &[0x01, 0x28, 0x03, 0x00, 0x07, 0x00],
            &[0x02, 0x26, 0x02, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02],
        ];

        for parameters in parameters {
            let payload = [&head[..], parameters].concat();
            let bytes = [&[0x03, payload.len() as u8][..], &payload].concat();

            // Act
            let decoded = decode(&bytes);

            // Assert
            assert!(
                matches!(
                    decoded,
                    Message::Refused {
                        request_id: 2,
                        code: RequestErrorCode::InvalidFilter,
                        ..
                    }
                ),
                "{parameters:?} decoded as {decoded:?}"
            );
        }
    }

    #[test]
    fn a_malformed_range_filter_is_a_decode_error() {
        // Arrange: SUBGROUP_FILTER whose Length 2 goes past the message
        let mut buf = BytesMut::from(
            &[
                0x03, 0x0A, 0x02, 0x01, 0x02, b'n', b's', 0x01, b't', 0x01, 0x25, 0x02,
            ][..],
        );
        let (message_type, payload) = take_message(Revision::Draft23, &mut buf).unwrap();

        // Act
        let decoded = decode_message(Revision::Draft23, message_type, payload);

        // Assert
        assert!(decoded.is_err());
    }

    #[test]
    fn fetch_names_its_range_in_a_location_filter() {
        // Arrange: {2, 0} up to and including Object 4 of Group 3, ascending
        let bytes = [
            0x16, 0x12, 0x04, 0x01, 0x02, b'n', b's', 0x01, b't', 0x03, 0x20, 0x80, 0x01, 0x04,
            0x02, 0x00, 0x01, 0x04, 0x01, 0x01,
        ];
        let fetch = Fetch {
            request_id: 4,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            fetch_params: FetchParams::Standalone {
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("t"),
                start_location: location(2, 0),
                end_location: location(3, 5),
            },
            authorization_tokens: vec![],
            fill_timeout: None,
            trace_context: None,
            range_filters: Default::default(),
        };

        // Act
        let encoded = encode_fetch(Revision::Draft23, &fetch).unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
        assert_eq!(decode(&bytes), Message::Fetch(fetch));
    }

    #[test]
    fn fetch_carries_range_filters() {
        // Arrange: from {2, 0} on, with 0x26 and 0x28
        let bytes = [
            0x16, 0x1B, 0x04, 0x01, 0x02, b'n', b's', 0x01, b't', 0x05, 0x20, 0x80, 0x01, 0x02,
            0x02, 0x00, 0x01, 0x01, 0x04, 0x03, 0x00, 0x00, 0x00, 0x02, 0x04, 0x01, 0x06, 0x00,
            0x28,
        ];
        let fetch = Fetch {
            request_id: 4,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            fetch_params: FetchParams::Standalone {
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("t"),
                start_location: location(2, 0),
                end_location: location(u64::MAX, 0),
            },
            authorization_tokens: vec![],
            fill_timeout: None,
            trace_context: None,
            range_filters: keyframe_or_quiet_filters(),
        };

        // Act
        let encoded = encode_fetch(Revision::Draft23, &fetch).unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
        assert_eq!(decode(&bytes), Message::Fetch(fetch));
    }

    #[test]
    fn a_fetch_is_answered_by_request_ok_naming_the_largest_object_of_a_cut_response() {
        // Arrange: REQUEST_OK; the response ends at {3, 4} of a request up to
        // Group 8
        let cut = [0x07, 0x04, 0x01, 0x09, 0x03, 0x04];
        let whole = [0x07, 0x01, 0x00];
        let fetch_ok = |end_location| FetchOk {
            request_id: 4,
            group_order: GroupOrder::Ascending,
            end_of_track: false,
            end_location,
            track_properties: TrackProperties::default(),
        };
        let requested = location(8, 0);

        // Act
        let encoded_cut = encode_fetch_ok(
            Revision::Draft23,
            &fetch_ok(location(3, 5)),
            Some(requested),
            None,
        )
        .unwrap();
        let encoded_whole = encode_fetch_ok(
            Revision::Draft23,
            &fetch_ok(requested),
            Some(requested),
            None,
        )
        .unwrap();
        let Message::RequestOk(received) = decode(&cut) else {
            panic!("expected REQUEST_OK");
        };

        // Assert
        assert_eq!(&encoded_cut[..], cut);
        assert_eq!(&encoded_whole[..], whole);
        assert_eq!(
            received
                .into_fetch_ok(4, GroupOrder::Ascending, requested)
                .end_location,
            location(3, 5)
        );
    }

    #[test]
    fn a_fetch_answer_names_a_largest_object_at_the_end_of_the_requested_range() {
        // Arrange: a request up to {8, 4}, so its last Object is {8, 4}
        let requested = location(8, 5);
        let fetch_ok = FetchOk {
            request_id: 4,
            group_order: GroupOrder::Ascending,
            end_of_track: false,
            end_location: requested,
            track_properties: TrackProperties::default(),
        };
        let named = [0x07, 0x04, 0x01, 0x09, 0x08, 0x04];
        let omitted = [0x07, 0x01, 0x00];

        // Act
        let encode = |largest| {
            encode_fetch_ok(Revision::Draft23, &fetch_ok, Some(requested), Some(largest)).unwrap()
        };

        // Assert: §3.2
        assert_eq!(&encode(location(8, 4))[..], named);
        assert_eq!(&encode(location(8, 5))[..], omitted);
    }

    #[test]
    fn a_publish_keeps_its_settings_and_publish_ok_repeats_none_of_them() {
        // Arrange: a PUBLISH of ("ns"), "t", alias 4 with
        // OBJECT_DELIVERY_TIMEOUT 100 and GROUP_ORDER Descending
        let bytes = [
            0x1D, 0x0D, 0x00, 0x01, 0x02, b'n', b's', 0x01, b't', 0x04, 0x02, 0x02, 0x64, 0x20,
            0x02,
        ];

        // Act
        let Message::Publish { settings, .. } = decode(&bytes) else {
            panic!("expected PUBLISH");
        };
        let publish_ok = PublishOk {
            request_id: 0,
            forward: true,
            subscriber_priority: 128,
            group_order: GroupOrder::Descending,
            filter_type: FilterType::LargestObject,
            delivery_timeout: Some(100),
            new_group_request: None,
        };
        let changes = publish_ok_changes(&publish_ok, true, *settings);

        // Assert: draft-23 §9.8, only the filter differs from the PUBLISH
        assert_eq!(settings.delivery_timeout, Some(100));
        assert_eq!(settings.group_order, Some(GroupOrder::Descending));
        assert_eq!(
            changes,
            vec![Parameter::SubscriptionFilter(FilterType::LargestObject)]
        );
    }

    #[test]
    fn publish_ok_is_empty_and_its_settings_follow_in_request_update() {
        // Arrange: REQUEST_UPDATE 6 with PAUSED=1, SUBSCRIBER_PRIORITY=200 and
        // LOCATION_FILTER Next Object
        let update = [0x02, 0x08, 0x06, 0x03, 0x11, 0x01, 0x0F, 0xC8, 0x01, 0x05];
        let publish_ok = PublishOk {
            request_id: 4,
            forward: false,
            subscriber_priority: 200,
            group_order: GroupOrder::Ascending,
            filter_type: FilterType::LargestObject,
            delivery_timeout: None,
            new_group_request: None,
        };

        // Act
        let ok = encode_empty_request_ok(Revision::Draft23).unwrap();
        let changes = publish_ok_changes(&publish_ok, true, Default::default());
        let encoded = encode_publish_ok_update(6, &changes).unwrap();

        // Assert
        assert_eq!(&ok[..], [0x07, 0x01, 0x00]);
        assert_eq!(&encoded[..], update);
        assert!(
            matches!(decode(&update), Message::RequestUpdate(update) if update.request_id == 6)
        );
    }

    #[test]
    fn request_error_carries_the_redirect_in_an_error_detail() {
        // Arrange: REDIRECT (0x34), Retry Interval 1, no reason; detail 0x01 of
        // 7 bytes: URI "", ("ns"), "t"
        let bytes = [
            0x05, 0x0C, 0x34, 0x01, 0x00, 0x01, 0x07, 0x00, 0x01, 0x02, b'n', b's', 0x01, b't',
        ];
        let redirect = Redirect {
            connect_uri: String::new(),
            track_namespace: TrackNamespace::from(["ns"]),
            track_name: TrackName::from("t"),
        };

        // Act
        let encoded = encode_redirect(Revision::Draft23, &redirect, "").unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
        assert!(matches!(
            decode(&bytes),
            Message::RequestError(error) if error.redirect == Some(redirect)
        ));
    }

    #[test]
    fn an_unsupported_property_is_named_in_an_error_detail() {
        // Arrange: UNSUPPORTED_EXTENSION (0x33); detail 0x02 is the property
        // type 0x4000, a three-byte integer
        let bytes = [0x05, 0x07, 0x33, 0x00, 0x00, 0x02, 0xC0, 0x40, 0x00];

        // Act
        let encoded = encode_unsupported_property(Revision::Draft23, "", 0x4000).unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
    }

    #[test]
    fn publish_done_uses_the_draft23_status_codes() {
        // Arrange: PUBLISH_DONE, Status Code, Stream Count 1, no reason
        for (code, wire) in [
            (PublishDoneCode::TrackEnded, 0x02),
            (PublishDoneCode::SubscriptionEnded, 0x02),
            (PublishDoneCode::ExpiredAuthToken, 0x07),
        ] {
            // Act
            let encoded = encode_publish_done(Revision::Draft23, code, 1, "").unwrap();

            // Assert
            assert_eq!(&encoded[..], [0x0B, 0x03, wire, 0x01, 0x00], "{code:?}");
        }
    }

    #[test]
    fn namespace_counts_its_parameters() {
        // Arrange: NAMESPACE ("ns"), no parameters
        let bytes = [0x08, 0x05, 0x01, 0x02, b'n', b's', 0x00];

        // Act
        let encoded = super::super::encode_namespace(
            Revision::Draft23,
            super::NAMESPACE,
            &TrackNamespace::from(["ns"]),
        )
        .unwrap();

        // Assert
        assert_eq!(&encoded[..], bytes);
        assert_eq!(
            decode(&bytes),
            Message::Namespace(TrackNamespace::from(["ns"]))
        );
    }

    #[test]
    fn a_setup_option_type_past_u64_max_is_a_delta_encoding_overflow() {
        // Arrange: SETUP option 0x04 = 0, then a Delta Type of 2^64-1
        let mut payload = bytes::Bytes::from_static(&[
            0x04, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
        ]);

        // Act
        let decoded = super::decode_payload(super::SETUP, &mut payload);

        // Assert
        assert_eq!(
            decoded.err().and_then(|error| error.close_code()),
            Some(crate::modules::moqt::version::draft18::codec::CloseCode::DeltaEncodingOverflow)
        );
    }

    #[test]
    fn oversized_and_unreadable_strings_have_their_own_close_codes() {
        use crate::modules::moqt::version::draft18::codec::CloseCode;

        // Arrange: PUBLISH_DONE with a 1025 byte Reason Phrase (§8.5), and a
        // GOAWAY whose URI is not UTF-8 (§9.2)
        let mut long_reason = bytes::BytesMut::from(&[0, 0, 0x84, 0x01][..]);
        long_reason.extend_from_slice(&[b'r'; 1025]);
        let not_utf8 = bytes::BytesMut::from(&[1, 0xFF, 0][..]);
        for (message_type, payload, code) in [
            (
                super::super::PUBLISH_DONE,
                long_reason,
                CloseCode::FieldLengthExceeded,
            ),
            (super::GOAWAY, not_utf8, CloseCode::InvalidField),
        ] {
            // Act
            let decoded = super::decode_payload(message_type, &mut payload.freeze());

            // Assert
            assert_eq!(
                decoded.err().and_then(|error| error.close_code()),
                Some(code),
                "{message_type:#x}"
            );
        }
    }

    #[test]
    fn publish_state_notify_is_accepted() {
        // Arrange: PAUSED=1
        let bytes = [0x22, 0x03, 0x01, 0x11, 0x01];

        // Act / Assert
        assert_eq!(decode(&bytes), Message::PublishStateNotify);
    }
}
