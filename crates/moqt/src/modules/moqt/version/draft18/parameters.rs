use bytes::{Buf, BufMut, Bytes, BytesMut};

use super::{
    Revision,
    codec::{
        CloseCode, DecodeError, get_length_prefixed, get_location, get_track_namespace, get_u8,
        get_vi64, put_location, put_track_namespace, put_vi64,
    },
};
use crate::modules::moqt::control_plane::{
    constants::TerminationErrorCode,
    control_messages::messages::parameters::{
        authorization_token::AuthorizationToken, filter_type::FilterType, group_order::GroupOrder,
        location::Location, range_filter::RangeFilterChange, trace_context::TraceContext,
    },
};
use crate::modules::moqt::names::TrackNamespace;

pub(super) const OBJECT_DELIVERY_TIMEOUT: u64 = 0x02;
pub(super) const AUTHORIZATION_TOKEN: u64 = 0x03;
pub(super) const RENDEZVOUS_TIMEOUT: u64 = 0x04;
pub(super) const SUBGROUP_DELIVERY_TIMEOUT: u64 = 0x06;
pub(super) const EXPIRES: u64 = 0x08;
pub(super) const LARGEST_OBJECT: u64 = 0x09;
pub(super) const FILL_TIMEOUT: u64 = 0x0A;
pub(super) const FORWARD: u64 = 0x10;
/// draft-23 only, as are `FILL_PARAMETERS`, the range filters and the two
/// parameters after `TRACK_NAMESPACE_PREFIX`.
pub(super) const PAUSED: u64 = 0x11;
pub(super) const FILL_PARAMETERS: u64 = 0x23;
pub(super) const SUBGROUP_FILTER: u64 = 0x25;
pub(super) const OBJECTID_FILTER: u64 = 0x26;
pub(super) const PRIORITY_FILTER: u64 = 0x27;
pub(super) const OBJECT_PROPERTY_FILTER: u64 = 0x28;
pub(super) const TRACK_PROPERTY_FILTER: u64 = 0x29;
pub(super) const INCLUDE_PROPERTIES: u64 = 0x35;
pub(super) const SUBSCRIBE_TRACKS_ID: u64 = 0x36;
pub(super) const SUBSCRIBER_PRIORITY: u64 = 0x20;
/// Named LOCATION_FILTER by draft-23, which does not length-prefix it.
pub(super) const SUBSCRIPTION_FILTER: u64 = 0x21;
pub(super) const GROUP_ORDER: u64 = 0x22;
pub(super) const NEW_GROUP_REQUEST: u64 = 0x32;
pub(super) const TRACK_NAMESPACE_PREFIX: u64 = 0x34;
/// Not in draft-18: a parameter agreed through the TRACE_CONTEXT Setup
/// Option (§3.2), sent only to a peer whose SETUP declared it.
pub(super) const TRACE_CONTEXT: u64 = 0x1fff;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Parameter {
    ObjectDeliveryTimeout(u64),
    AuthorizationToken(AuthorizationToken),
    RendezvousTimeout(u64),
    SubgroupDeliveryTimeout(u64),
    Expires(u64),
    LargestObject(Location),
    FillTimeout(u64),
    Forward(bool),
    SubscriberPriority(u8),
    SubscriptionFilter(FilterType),
    GroupOrder(GroupOrder),
    NewGroupRequest(u64),
    TrackNamespacePrefix(TrackNamespace),
    TraceContext(Option<TraceContext>),
    LocationFilter(LocationFilter),
    FillParameters(Vec<Parameter>),
    /// A range filter of the given type, its value from Length on. It is
    /// read by the message that carries it, and left unread inside
    /// FILL_PARAMETERS.
    RangeFilter {
        kind: u64,
        value: Bytes,
    },
    IncludeProperties(bool),
    SubscribeTracksId(u64),
}

/// draft-23 §9.19.9 LOCATION_FILTER.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum LocationFilter {
    None,
    /// Groups before the Next Group; 0 starts at it.
    RelativeStart(u64),
    AbsoluteStart(Location),
    GroupEnd {
        start: Location,
        end_group: u64,
    },
    Range {
        start: Location,
        end_group: u64,
        end_object: u64,
    },
    NextObject,
}

impl Parameter {
    pub(crate) fn range_filter(change: &RangeFilterChange) -> Self {
        let mut value = BytesMut::new();
        change.encode_value(&mut value);
        Self::RangeFilter {
            kind: change.kind() as u64,
            value: value.freeze(),
        }
    }

    pub(crate) fn kind(&self) -> u64 {
        match self {
            Self::ObjectDeliveryTimeout(_) => OBJECT_DELIVERY_TIMEOUT,
            Self::AuthorizationToken(_) => AUTHORIZATION_TOKEN,
            Self::RendezvousTimeout(_) => RENDEZVOUS_TIMEOUT,
            Self::SubgroupDeliveryTimeout(_) => SUBGROUP_DELIVERY_TIMEOUT,
            Self::Expires(_) => EXPIRES,
            Self::LargestObject(_) => LARGEST_OBJECT,
            Self::FillTimeout(_) => FILL_TIMEOUT,
            Self::Forward(_) => FORWARD,
            Self::SubscriberPriority(_) => SUBSCRIBER_PRIORITY,
            Self::SubscriptionFilter(_) => SUBSCRIPTION_FILTER,
            Self::GroupOrder(_) => GROUP_ORDER,
            Self::NewGroupRequest(_) => NEW_GROUP_REQUEST,
            Self::TrackNamespacePrefix(_) => TRACK_NAMESPACE_PREFIX,
            Self::TraceContext(_) => TRACE_CONTEXT,
            Self::LocationFilter(_) => SUBSCRIPTION_FILTER,
            Self::FillParameters(_) => FILL_PARAMETERS,
            Self::RangeFilter { kind, .. } => *kind,
            Self::IncludeProperties(_) => INCLUDE_PROPERTIES,
            Self::SubscribeTracksId(_) => SUBSCRIBE_TRACKS_ID,
        }
    }

    /// The Parameter Type on the wire: draft-23 carries the forward state as
    /// PAUSED.
    pub(super) fn wire_kind(&self, revision: Revision) -> u64 {
        match (revision, self) {
            (Revision::Draft23, Self::Forward(_)) => PAUSED,
            _ => self.kind(),
        }
    }

    fn put_value(&self, buf: &mut BytesMut) -> anyhow::Result<()> {
        match self {
            Self::ObjectDeliveryTimeout(value)
            | Self::RendezvousTimeout(value)
            | Self::SubgroupDeliveryTimeout(value)
            | Self::Expires(value)
            | Self::FillTimeout(value)
            | Self::NewGroupRequest(value) => put_vi64(buf, *value),
            Self::AuthorizationToken(token) => {
                let token = encode_token(token);
                put_vi64(buf, token.len() as u64);
                buf.put_slice(&token);
            }
            Self::LargestObject(location) => put_location(buf, location),
            Self::Forward(forward) => buf.put_u8(u8::from(*forward)),
            Self::SubscriberPriority(priority) => buf.put_u8(*priority),
            Self::SubscriptionFilter(filter) => {
                let filter = encode_filter(filter)?;
                put_vi64(buf, filter.len() as u64);
                buf.put_slice(&filter);
            }
            Self::GroupOrder(order) => buf.put_u8(match order {
                GroupOrder::Ascending => 0x1,
                GroupOrder::Descending => 0x2,
                GroupOrder::Publisher => {
                    anyhow::bail!("draft-18 omits GROUP_ORDER for the publisher's order")
                }
            }),
            Self::TrackNamespacePrefix(prefix) => put_track_namespace(buf, prefix)?,
            Self::TraceContext(trace_context) => {
                let value = trace_context.as_ref().map_or("", TraceContext::as_str);
                put_vi64(buf, value.len() as u64);
                buf.put_slice(value.as_bytes());
            }
            Self::LocationFilter(filter) => put_location_filter(buf, filter),
            Self::SubscribeTracksId(value) => put_vi64(buf, *value),
            Self::IncludeProperties(include) => buf.put_u8(u8::from(*include)),
            Self::RangeFilter { value, .. } => buf.put_slice(value),
            Self::FillParameters(_) => anyhow::bail!("fill parameters are not sent"),
        }
        Ok(())
    }

    fn put_draft23_value(&self, buf: &mut BytesMut) -> anyhow::Result<()> {
        match self {
            Self::Forward(forward) => buf.put_u8(u8::from(!*forward)),
            Self::SubscriptionFilter(filter) => {
                put_location_filter(buf, &LocationFilter::try_from(*filter)?)
            }
            parameter => parameter.put_value(buf)?,
        }
        Ok(())
    }
}

fn get_parameter(
    revision: Revision,
    kind: u64,
    buf: &mut impl Buf,
) -> Result<Parameter, DecodeError> {
    match revision {
        Revision::Draft18 => get_draft18_parameter(kind, buf),
        Revision::Draft23 => get_draft23_parameter(kind, buf),
    }
}

fn get_flag(buf: &mut impl Buf, reason: &'static str) -> Result<bool, DecodeError> {
    match get_u8(buf)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(DecodeError::violation(CloseCode::InvalidParameter, reason)),
    }
}

fn get_draft23_parameter(kind: u64, buf: &mut impl Buf) -> Result<Parameter, DecodeError> {
    Ok(match kind {
        PAUSED => Parameter::Forward(!get_flag(buf, "PAUSED other than 0 or 1")?),
        SUBSCRIPTION_FILTER => Parameter::LocationFilter(get_location_filter(buf)?),
        FILL_PARAMETERS => Parameter::FillParameters(get_parameters(
            Revision::Draft23,
            buf,
            FILL_PARAMETER_TYPES,
        )?),
        SUBGROUP_FILTER..=TRACK_PROPERTY_FILTER => {
            let value = get_length_prefixed(buf)?;
            let mut prefixed = BytesMut::new();
            put_vi64(&mut prefixed, value.len() as u64);
            prefixed.put_slice(&value);
            Parameter::RangeFilter {
                kind,
                value: prefixed.freeze(),
            }
        }
        INCLUDE_PROPERTIES => {
            Parameter::IncludeProperties(get_flag(buf, "INCLUDE_PROPERTIES other than 0 or 1")?)
        }
        SUBSCRIBE_TRACKS_ID => Parameter::SubscribeTracksId(get_vi64(buf)?),
        _ => get_draft18_parameter(kind, buf)?,
    })
}

const FILL_PARAMETER_TYPES: &[u64] = &[
    FILL_TIMEOUT,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    GROUP_ORDER,
    SUBGROUP_FILTER,
    OBJECTID_FILTER,
    PRIORITY_FILTER,
    OBJECT_PROPERTY_FILTER,
];

const NO_FILTER: u64 = 0x0;
const RELATIVE_START: u64 = 0x1;
const FILTER_ABSOLUTE_START: u64 = 0x2;
const FILTER_GROUP_END: u64 = 0x3;
const FILTER_RANGE: u64 = 0x4;
const NEXT_OBJECT: u64 = 0x5;

fn get_location_filter(buf: &mut impl Buf) -> Result<LocationFilter, DecodeError> {
    let end_group = |start: &Location, delta: u64| {
        start
            .group_id
            .checked_add(delta)
            .ok_or(DecodeError::violation(
                CloseCode::DeltaEncodingOverflow,
                "filter end group overflows",
            ))
    };
    Ok(match get_vi64(buf)? {
        NO_FILTER => LocationFilter::None,
        RELATIVE_START => LocationFilter::RelativeStart(get_vi64(buf)?),
        FILTER_ABSOLUTE_START => LocationFilter::AbsoluteStart(get_location(buf)?),
        FILTER_GROUP_END => {
            let start = get_location(buf)?;
            let end_group = end_group(&start, get_vi64(buf)?)?;
            LocationFilter::GroupEnd { start, end_group }
        }
        FILTER_RANGE => {
            let start = get_location(buf)?;
            let end_group = end_group(&start, get_vi64(buf)?)?;
            LocationFilter::Range {
                start,
                end_group,
                end_object: get_vi64(buf)?,
            }
        }
        NEXT_OBJECT => LocationFilter::NextObject,
        _ => {
            return Err(DecodeError::violation(
                CloseCode::InvalidParameter,
                "unknown location filter type",
            ));
        }
    })
}

/// An `end_group` before its start is encoded as the start's own group, the
/// narrowest range the delta can express.
fn put_location_filter(buf: &mut BytesMut, filter: &LocationFilter) {
    match filter {
        LocationFilter::None => put_vi64(buf, NO_FILTER),
        LocationFilter::RelativeStart(groups) => {
            put_vi64(buf, RELATIVE_START);
            put_vi64(buf, *groups);
        }
        LocationFilter::AbsoluteStart(start) => {
            put_vi64(buf, FILTER_ABSOLUTE_START);
            put_location(buf, start);
        }
        LocationFilter::GroupEnd { start, end_group } => {
            put_vi64(buf, FILTER_GROUP_END);
            put_location(buf, start);
            put_vi64(buf, end_group.saturating_sub(start.group_id));
        }
        LocationFilter::Range {
            start,
            end_group,
            end_object,
        } => {
            put_vi64(buf, FILTER_RANGE);
            put_location(buf, start);
            put_vi64(buf, end_group.saturating_sub(start.group_id));
            put_vi64(buf, *end_object);
        }
        LocationFilter::NextObject => put_vi64(buf, NEXT_OBJECT),
    }
}

impl TryFrom<FilterType> for LocationFilter {
    type Error = anyhow::Error;

    fn try_from(filter: FilterType) -> anyhow::Result<Self> {
        Ok(match filter {
            FilterType::NextGroupStart => Self::RelativeStart(0),
            FilterType::LargestObject => Self::NextObject,
            FilterType::AbsoluteStart { location } => Self::AbsoluteStart(location),
            FilterType::AbsoluteRange {
                location,
                end_group,
            } => {
                anyhow::ensure!(
                    end_group >= location.group_id,
                    "filter end group precedes its start"
                );
                Self::GroupEnd {
                    start: location,
                    end_group,
                }
            }
        })
    }
}

fn get_draft18_parameter(kind: u64, buf: &mut impl Buf) -> Result<Parameter, DecodeError> {
    Ok(match kind {
        OBJECT_DELIVERY_TIMEOUT => Parameter::ObjectDeliveryTimeout(get_vi64(buf)?),
        AUTHORIZATION_TOKEN => {
            Parameter::AuthorizationToken(decode_token(get_length_prefixed(buf)?)?)
        }
        RENDEZVOUS_TIMEOUT => Parameter::RendezvousTimeout(get_vi64(buf)?),
        SUBGROUP_DELIVERY_TIMEOUT => Parameter::SubgroupDeliveryTimeout(get_vi64(buf)?),
        EXPIRES => Parameter::Expires(get_vi64(buf)?),
        LARGEST_OBJECT => Parameter::LargestObject(get_location(buf)?),
        FILL_TIMEOUT => Parameter::FillTimeout(get_vi64(buf)?),
        FORWARD => Parameter::Forward(match get_u8(buf)? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::protocol_violation("FORWARD other than 0 or 1")),
        }),
        SUBSCRIBER_PRIORITY => Parameter::SubscriberPriority(get_u8(buf)?),
        SUBSCRIPTION_FILTER => {
            Parameter::SubscriptionFilter(decode_filter(&mut get_length_prefixed(buf)?)?)
        }
        GROUP_ORDER => Parameter::GroupOrder(match get_u8(buf)? {
            0x1 => GroupOrder::Ascending,
            0x2 => GroupOrder::Descending,
            _ => {
                return Err(DecodeError::violation(
                    CloseCode::InvalidParameter,
                    "GROUP_ORDER other than 1 or 2",
                ));
            }
        }),
        NEW_GROUP_REQUEST => Parameter::NewGroupRequest(get_vi64(buf)?),
        TRACK_NAMESPACE_PREFIX => Parameter::TrackNamespacePrefix(get_track_namespace(buf)?),
        TRACE_CONTEXT => Parameter::TraceContext(TraceContext::parse(&get_length_prefixed(buf)?)),
        _ => return Err(DecodeError::protocol_violation("unknown message parameter")),
    })
}

pub(crate) fn get_parameters(
    revision: Revision,
    buf: &mut impl Buf,
    allowed: &[u64],
) -> Result<Vec<Parameter>, DecodeError> {
    let count = get_vi64(buf)?;
    let mut parameters = Vec::new();
    let mut kind = 0u64;
    for index in 0..count {
        let delta = get_vi64(buf)?;
        let repeatable = kind == AUTHORIZATION_TOKEN
            || (revision == Revision::Draft23
                && (SUBGROUP_FILTER..=TRACK_PROPERTY_FILTER).contains(&kind));
        if index > 0 && delta == 0 && !repeatable {
            return Err(DecodeError::violation(
                CloseCode::InvalidParameter,
                "repeated message parameter",
            ));
        }
        kind = kind.checked_add(delta).ok_or(DecodeError::violation(
            CloseCode::DeltaEncodingOverflow,
            "message parameter type overflows",
        ))?;
        if !allowed.contains(&kind) {
            return Err(DecodeError::violation(
                CloseCode::InvalidParameter,
                "message parameter not allowed in this message",
            ));
        }
        parameters.push(get_parameter(revision, kind, buf)?);
    }
    Ok(parameters)
}

pub(crate) fn put_parameters(
    revision: Revision,
    buf: &mut BytesMut,
    parameters: &[Parameter],
) -> anyhow::Result<()> {
    let mut sorted: Vec<&Parameter> = parameters.iter().collect();
    sorted.sort_by_key(|parameter| parameter.wire_kind(revision));
    put_vi64(buf, sorted.len() as u64);
    let mut prev = 0u64;
    for parameter in sorted {
        let kind = parameter.wire_kind(revision);
        put_vi64(buf, kind - prev);
        match revision {
            Revision::Draft18 => parameter.put_value(buf)?,
            Revision::Draft23 => parameter.put_draft23_value(buf)?,
        }
        prev = kind;
    }
    Ok(())
}

const DELETE: u64 = 0x0;
const REGISTER: u64 = 0x1;
const USE_ALIAS: u64 = 0x2;
const USE_VALUE: u64 = 0x3;

pub(crate) fn decode_token(mut value: Bytes) -> Result<AuthorizationToken, DecodeError> {
    let formatting = |error: DecodeError| match error {
        DecodeError::NeedMoreData => DecodeError::Violation {
            code: TerminationErrorCode::KeyValueFormattingError,
            reason: "truncated authorization token",
            close_code: Some(CloseCode::MalformedAuthToken),
        },
        violation => violation,
    };
    let alias_type = get_vi64(&mut value).map_err(formatting)?;
    Ok(match alias_type {
        DELETE => AuthorizationToken::Delete {
            token_alias: get_vi64(&mut value).map_err(formatting)?,
        },
        REGISTER => AuthorizationToken::Register {
            token_alias: get_vi64(&mut value).map_err(formatting)?,
            token_type: get_vi64(&mut value).map_err(formatting)?,
            token_value: value,
        },
        USE_ALIAS => AuthorizationToken::UseAlias {
            token_alias: get_vi64(&mut value).map_err(formatting)?,
        },
        USE_VALUE => AuthorizationToken::UseValue {
            token_type: get_vi64(&mut value).map_err(formatting)?,
            token_value: value,
        },
        _ => {
            return Err(DecodeError::Violation {
                code: TerminationErrorCode::KeyValueFormattingError,
                reason: "unknown authorization token alias type",
                close_code: Some(CloseCode::MalformedAuthToken),
            });
        }
    })
}

pub(crate) fn encode_token(token: &AuthorizationToken) -> BytesMut {
    let mut buf = BytesMut::new();
    match token {
        AuthorizationToken::Delete { token_alias } => {
            put_vi64(&mut buf, DELETE);
            put_vi64(&mut buf, *token_alias);
        }
        AuthorizationToken::Register {
            token_alias,
            token_type,
            token_value,
        } => {
            put_vi64(&mut buf, REGISTER);
            put_vi64(&mut buf, *token_alias);
            put_vi64(&mut buf, *token_type);
            buf.put_slice(token_value);
        }
        AuthorizationToken::UseAlias { token_alias } => {
            put_vi64(&mut buf, USE_ALIAS);
            put_vi64(&mut buf, *token_alias);
        }
        AuthorizationToken::UseValue {
            token_type,
            token_value,
        } => {
            put_vi64(&mut buf, USE_VALUE);
            put_vi64(&mut buf, *token_type);
            buf.put_slice(token_value);
        }
    }
    buf
}

const NEXT_GROUP_START: u64 = 0x1;
const LARGEST_OBJECT_FILTER: u64 = 0x2;
const ABSOLUTE_START: u64 = 0x3;
const ABSOLUTE_RANGE: u64 = 0x4;

fn decode_filter(buf: &mut impl Buf) -> Result<FilterType, DecodeError> {
    Ok(match get_vi64(buf)? {
        NEXT_GROUP_START => FilterType::NextGroupStart,
        LARGEST_OBJECT_FILTER => FilterType::LargestObject,
        ABSOLUTE_START => FilterType::AbsoluteStart {
            location: get_location(buf)?,
        },
        ABSOLUTE_RANGE => {
            let location = get_location(buf)?;
            let end_group = location.group_id.checked_add(get_vi64(buf)?).ok_or(
                DecodeError::protocol_violation("filter end group overflows"),
            )?;
            FilterType::AbsoluteRange {
                location,
                end_group,
            }
        }
        _ => {
            return Err(DecodeError::protocol_violation(
                "unknown subscription filter type",
            ));
        }
    })
}

fn encode_filter(filter: &FilterType) -> anyhow::Result<BytesMut> {
    let mut buf = BytesMut::new();
    match filter {
        FilterType::NextGroupStart => put_vi64(&mut buf, NEXT_GROUP_START),
        FilterType::LargestObject => put_vi64(&mut buf, LARGEST_OBJECT_FILTER),
        FilterType::AbsoluteStart { location } => {
            put_vi64(&mut buf, ABSOLUTE_START);
            put_location(&mut buf, location);
        }
        FilterType::AbsoluteRange {
            location,
            end_group,
        } => {
            let delta = end_group
                .checked_sub(location.group_id)
                .ok_or_else(|| anyhow::anyhow!("filter end group precedes its start"))?;
            put_vi64(&mut buf, ABSOLUTE_RANGE);
            put_location(&mut buf, location);
            put_vi64(&mut buf, delta);
        }
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use crate::modules::moqt::names::TrackNamespace;
    use crate::modules::moqt::version::draft18::Revision;
    use bytes::{Bytes, BytesMut};
    use proptest::prelude::*;

    use super::{
        AUTHORIZATION_TOKEN, FORWARD, GROUP_ORDER, LocationFilter, Parameter, SUBSCRIBER_PRIORITY,
        SUBSCRIPTION_FILTER, TRACE_CONTEXT, decode_token, encode_token, get_parameters,
        put_parameters,
    };
    use crate::modules::moqt::{
        control_plane::{
            constants::TerminationErrorCode,
            control_messages::messages::parameters::{
                authorization_token::AuthorizationToken,
                filter_type::FilterType,
                group_order::GroupOrder,
                location::Location,
                trace_context::{TEST_TRACEPARENT, TraceContext},
            },
        },
        version::draft18::codec::{put_vi64, tests::violation},
    };
    use crate::modules::test_support::control_message_strategies::draft18_authorization_token;

    fn round_trip(parameters: &[Parameter]) -> Vec<Parameter> {
        let mut buf = BytesMut::new();
        put_parameters(Revision::Draft18, &mut buf, parameters).unwrap();
        let allowed: Vec<u64> = parameters.iter().map(Parameter::kind).collect();
        get_parameters(Revision::Draft18, &mut buf.freeze(), &allowed).unwrap()
    }

    #[test]
    fn the_draft23_only_parameter_values_round_trip() {
        // Arrange
        let parameters = vec![
            Parameter::LocationFilter(LocationFilter::None),
            Parameter::IncludeProperties(true),
        ];
        let allowed: Vec<u64> = parameters.iter().map(Parameter::kind).collect();
        let mut buf = BytesMut::new();
        put_parameters(Revision::Draft23, &mut buf, &parameters).unwrap();

        // Act
        let mut decoded = get_parameters(Revision::Draft23, &mut buf.freeze(), &allowed).unwrap();

        // Assert
        decoded.sort_by_key(Parameter::kind);
        let mut expected = parameters;
        expected.sort_by_key(Parameter::kind);
        assert_eq!(decoded, expected);
    }

    #[test]
    fn a_repeated_parameter_is_refused_on_both_revisions() {
        // Arrange: SUBSCRIBER_PRIORITY (0x20) twice
        let repeated = [0x02, 0x20, 0x07, 0x00, 0x07];

        for revision in [Revision::Draft18, Revision::Draft23] {
            // Act
            let decoded = get_parameters(
                revision,
                &mut Bytes::copy_from_slice(&repeated),
                &[SUBSCRIBER_PRIORITY],
            );

            // Assert: draft-23 §9.19 repeats only tokens and Range Filters
            assert_eq!(
                violation(decoded),
                TerminationErrorCode::ProtocolViolation,
                "{revision:?}"
            );
        }
    }

    #[test]
    fn every_parameter_round_trips_in_ascending_type_order() {
        // Arrange
        let parameters = vec![
            Parameter::GroupOrder(GroupOrder::Descending),
            Parameter::Forward(false),
            Parameter::SubscriberPriority(7),
            Parameter::SubscriptionFilter(FilterType::AbsoluteRange {
                location: Location {
                    group_id: 10,
                    object_id: 2,
                },
                end_group: 15,
            }),
            Parameter::LargestObject(Location {
                group_id: 3,
                object_id: 4,
            }),
            Parameter::AuthorizationToken(AuthorizationToken::use_value_utf8("jwt")),
            Parameter::AuthorizationToken(AuthorizationToken::use_value_utf8("jwt2")),
            Parameter::ObjectDeliveryTimeout(1000),
            Parameter::SubgroupDeliveryTimeout(2000),
            Parameter::Expires(30_000),
            Parameter::RendezvousTimeout(0),
            Parameter::FillTimeout(5),
            Parameter::NewGroupRequest(0),
            Parameter::TrackNamespacePrefix(TrackNamespace::from(["live"])),
            Parameter::TraceContext(TraceContext::parse(TEST_TRACEPARENT.as_bytes())),
        ];
        let mut expected = parameters.clone();
        expected.sort_by_key(Parameter::kind);

        // Act
        let decoded = round_trip(&parameters);

        // Assert
        assert_eq!(decoded, expected);
    }

    #[test]
    fn an_unknown_parameter_type_is_a_protocol_violation() {
        // Arrange
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, 1);
        put_vi64(&mut buf, 0x05);
        put_vi64(&mut buf, 0);

        // Act / Assert
        assert_eq!(
            violation(get_parameters(
                Revision::Draft18,
                &mut buf.freeze(),
                &[0x05]
            )),
            TerminationErrorCode::ProtocolViolation
        );
    }

    #[test]
    fn a_repeated_parameter_other_than_a_token_is_a_protocol_violation() {
        // Arrange: FORWARD twice
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, 2);
        put_vi64(&mut buf, FORWARD);
        buf.extend_from_slice(&[1]);
        put_vi64(&mut buf, 0);
        buf.extend_from_slice(&[1]);

        // Act / Assert
        assert_eq!(
            violation(get_parameters(
                Revision::Draft18,
                &mut buf.freeze(),
                &[FORWARD]
            )),
            TerminationErrorCode::ProtocolViolation
        );
    }

    #[test]
    fn out_of_range_forward_and_group_order_values_are_protocol_violations() {
        for (kind, value) in [(FORWARD, 2u8), (GROUP_ORDER, 0u8)] {
            // Arrange
            let mut buf = BytesMut::new();
            put_vi64(&mut buf, 1);
            put_vi64(&mut buf, kind);
            buf.extend_from_slice(&[value]);

            // Act / Assert
            assert_eq!(
                violation(get_parameters(
                    Revision::Draft18,
                    &mut buf.freeze(),
                    &[kind]
                )),
                TerminationErrorCode::ProtocolViolation,
                "{kind:#x}"
            );
        }
    }

    #[test]
    fn a_truncated_token_is_a_key_value_formatting_error() {
        // Arrange: a USE_VALUE token with no Token Type
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, 1);
        put_vi64(&mut buf, AUTHORIZATION_TOKEN);
        put_vi64(&mut buf, 1);
        put_vi64(&mut buf, 0x3);

        // Act / Assert
        assert_eq!(
            violation(get_parameters(
                Revision::Draft18,
                &mut buf.freeze(),
                &[AUTHORIZATION_TOKEN]
            )),
            TerminationErrorCode::KeyValueFormattingError
        );
    }

    #[test]
    fn a_delete_token_is_sent_with_its_alias() {
        // Arrange
        let delete = Parameter::AuthorizationToken(AuthorizationToken::Delete { token_alias: 128 });
        let mut buf = BytesMut::new();

        // Act
        put_parameters(Revision::Draft18, &mut buf, std::slice::from_ref(&delete)).unwrap();
        let wire = buf.freeze();
        let decoded =
            get_parameters(Revision::Draft18, &mut wire.clone(), &[AUTHORIZATION_TOKEN]).unwrap();

        // Assert: count, type, length, §10.2.2 Alias Type DELETE (0x0), Token Alias 128 as a 2-byte vi64
        assert_eq!(
            wire,
            Bytes::from_static(&[1, AUTHORIZATION_TOKEN as u8, 3, 0x0, 0x80, 0x80])
        );
        assert_eq!(decoded, [delete]);
    }

    proptest! {
        #[test]
        fn every_token_decodes_to_itself(token in draft18_authorization_token()) {
            // Act
            let decoded = decode_token(encode_token(&token).freeze());

            // Assert
            prop_assert_eq!(decoded, Ok(token));
        }
    }

    #[test]
    fn an_absolute_range_is_sent_as_a_delta_from_its_start_group() {
        // Arrange
        let filter = Parameter::SubscriptionFilter(FilterType::AbsoluteRange {
            location: Location {
                group_id: 10,
                object_id: 0,
            },
            end_group: 12,
        });
        let mut buf = BytesMut::new();

        // Act
        put_parameters(Revision::Draft18, &mut buf, &[filter]).unwrap();

        // Assert: count, type, length, filter type, start {10, 0}, delta 2
        assert_eq!(
            buf.freeze(),
            Bytes::from_static(&[1, SUBSCRIPTION_FILTER as u8, 4, 0x4, 10, 0, 2])
        );
    }

    #[test]
    fn a_parameter_the_message_does_not_allow_is_a_protocol_violation() {
        // Arrange
        let mut buf = BytesMut::new();
        put_parameters(Revision::Draft18, &mut buf, &[Parameter::Expires(1)]).unwrap();

        // Act / Assert
        assert_eq!(
            violation(get_parameters(
                Revision::Draft18,
                &mut buf.freeze(),
                &[FORWARD]
            )),
            TerminationErrorCode::ProtocolViolation
        );
    }

    #[test]
    fn a_trace_context_that_is_not_a_traceparent_counts_as_absent() {
        // Arrange: one TRACE_CONTEXT parameter whose value is "abc"
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, 1);
        put_vi64(&mut buf, TRACE_CONTEXT);
        put_vi64(&mut buf, 3);
        buf.extend_from_slice(b"abc");

        // Act
        let parameters =
            get_parameters(Revision::Draft18, &mut buf.freeze(), &[TRACE_CONTEXT]).unwrap();

        // Assert
        assert_eq!(parameters, [Parameter::TraceContext(None)]);
    }
}
