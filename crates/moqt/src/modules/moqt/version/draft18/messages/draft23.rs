//! The control messages whose bytes or allowed parameters draft-23 changes.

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
            parameters::{filter_type::FilterType, group_order::GroupOrder, location::Location},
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

/// Turns the draft-23 parameters into the ones the runtime reads.
fn served_parameters(parameters: Vec<Parameter>) -> Result<Vec<Parameter>, Refusal> {
    let mut served = Vec::with_capacity(parameters.len());
    for parameter in parameters {
        match parameter {
            Parameter::LocationFilter(filter) => {
                served.push(Parameter::SubscriptionFilter(subscription_filter(filter)?))
            }
            // We advertise MAX_FILTER_RANGES 0 (§9.1.6).
            Parameter::RangeFilter { empty: false, .. } => {
                return Err((
                    RequestErrorCode::InvalidFilter,
                    "range filters are not supported",
                ));
            }
            Parameter::FillParameters(_) => {
                tracing::debug!("a fill was requested; fill fetch streams are not served");
            }
            Parameter::RangeFilter { .. }
            | Parameter::IncludeProperties(_)
            | Parameter::SubscribeTracksId(_) => {}
            parameter => served.push(parameter),
        }
    }
    Ok(served)
}

fn subscription_filter(filter: LocationFilter) -> Result<FilterType, Refusal> {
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
            match served_parameters(get_parameters(REVISION, buf, allowed)?) {
                Ok(parameters) if message_type == SUBSCRIBE => {
                    Message::Subscribe(subscribe_from(head, parameters))
                }
                Ok(parameters) => Message::TrackStatus(subscribe_from(head, parameters)),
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
            match served_parameters(parameters) {
                Ok(parameters) => Message::RequestUpdate(RequestUpdateMessage {
                    request_id,
                    parameters,
                }),
                Err((code, reason)) => Message::RefusedUpdate {
                    request_id,
                    code,
                    reason,
                },
            }
        }
        // The subscription parameters of a PUBLISH other than PAUSED are
        // informative.
        PUBLISH => Message::Publish {
            publish: decode_publish(REVISION, buf, PUBLISH_PARAMETERS)?,
        },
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
            match served_parameters(parameters) {
                Ok(parameters) => Message::SubscribeTracks {
                    forward: !parameters.contains(&Parameter::Forward(false)),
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
            Parameter::RangeFilter { empty: false, .. } => {
                return Ok(refused(
                    request_id,
                    (
                        RequestErrorCode::InvalidFilter,
                        "range filters are not supported",
                    ),
                ));
            }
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
fn fetch_range(filter: LocationFilter) -> Result<(Location, Location), Refusal> {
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
