use std::{sync::Weak, time::Duration};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio_util::codec::Decoder;

use super::{
    Revision,
    codec::{
        CloseCode, DecodeError, get_declared_length, get_key_value_pairs, get_length_prefixed,
        get_u8, get_vi64, put_key_value_pairs, put_vi64,
    },
    messages::DEFAULT_PUBLISHER_PRIORITY,
};
use crate::modules::moqt::{
    control_plane::{
        constants::TerminationErrorCode,
        control_messages::messages::parameters::{group_order::GroupOrder, location::Location},
    },
    data_plane::{
        codec::payload_splitter::{PayloadSplit, PayloadSplitter},
        object::{
            canonical_object::{ForwardingPreference, Object, SubgroupStart},
            extension_headers::ExtensionHeaders,
            object_status::ObjectStatus,
        },
        stream::{
            fetch_data_receiver::{Fetch, FetchDataReceiver},
            fetch_data_sender::RangeStatus,
            stream_data_receiver::{StreamDataReceiver, SubgroupPart},
            stream_receiver::{StreamReceiveError, StreamReceiver},
        },
    },
    domains::connection::Connection,
    domains::fetch_range::can_mark_unknown_range,
    runtime::dispatch::incoming_object::IncomingDatagram,
    version::{self, IncomingStream},
};
use crate::modules::transport::transport_connection::BoxedReceiveStream;

const FETCH_HEADER: u64 = 0x05;
const PADDING_STREAM: u64 = 0x132B_3E28;
const PADDING_DATAGRAM: u64 = 0x132B_3E29;

fn get_properties(buf: &mut impl Buf) -> Result<ExtensionHeaders, DecodeError> {
    let mut bytes = get_length_prefixed(buf)?;
    let pairs = get_key_value_pairs(&mut bytes).map_err(|error| match error {
        DecodeError::NeedMoreData => DecodeError::violation(
            CloseCode::MalformedObject,
            "object properties overrun their length",
        ),
        violation => violation,
    })?;
    Ok(ExtensionHeaders::new(pairs))
}

fn put_properties(buf: &mut BytesMut, properties: &ExtensionHeaders) -> anyhow::Result<()> {
    let mut pairs = properties.key_value_pairs.clone();
    pairs.sort_by_key(|pair| pair.key);
    let mut encoded = BytesMut::new();
    put_key_value_pairs(&mut encoded, &pairs)?;
    put_vi64(buf, encoded.len() as u64);
    buf.put_slice(&encoded);
    Ok(())
}

fn status_from_code(code: u64) -> Result<ObjectStatus, DecodeError> {
    match code {
        0x0 => Ok(ObjectStatus::Normal),
        0x3 => Ok(ObjectStatus::EndOfGroup),
        0x4 => Ok(ObjectStatus::EndOfTrack),
        _ => Err(DecodeError::UnknownObjectStatus(code)),
    }
}

/// Any status but Normal, known or not, allows no properties (§11.2.1.2).
fn status_with_properties(
    code: u64,
    properties: &ExtensionHeaders,
) -> Result<ObjectStatus, DecodeError> {
    if code != 0x0 && !properties.key_value_pairs.is_empty() {
        return Err(DecodeError::violation(
            CloseCode::InvalidObjectStatus,
            "properties on an object that is not Normal",
        ));
    }
    status_from_code(code)
}

pub(crate) fn object_id_from_delta(object_id_delta: u64, prev: Option<u64>) -> Option<u64> {
    match prev {
        None => Some(object_id_delta),
        Some(prev) => prev.checked_add(object_id_delta)?.checked_add(1),
    }
}

fn status_code(status: ObjectStatus) -> u64 {
    match status {
        ObjectStatus::Normal => 0x0,
        ObjectStatus::EndOfGroup => 0x3,
        ObjectStatus::EndOfTrack => 0x4,
    }
}

const PROPERTIES_BIT: u64 = 0x01;
const SUBGROUP_ID_MODE_MASK: u64 = 0x06;
const SUBGROUP_END_OF_GROUP: u64 = 0x08;
const SUBGROUP_DEFAULT_PRIORITY: u64 = 0x20;

fn is_subgroup_type(stream_type: u64) -> bool {
    stream_type & !0x7F == 0 && stream_type & 0x10 != 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubgroupHeader {
    pub(crate) track_alias: u64,
    pub(crate) group_id: u64,
    pub(crate) subgroup_id: Option<u64>,
    pub(crate) publisher_priority: Option<u8>,
    pub(crate) properties: bool,
    pub(crate) end_of_group: bool,
}

fn get_subgroup_header(
    stream_type: u64,
    buf: &mut impl Buf,
) -> Result<SubgroupHeader, DecodeError> {
    let track_alias = get_vi64(buf)?;
    let group_id = get_vi64(buf)?;
    let subgroup_id = match (stream_type & SUBGROUP_ID_MODE_MASK) >> 1 {
        0b00 => Some(0),
        0b01 => None,
        0b10 => Some(get_vi64(buf)?),
        _ => {
            return Err(DecodeError::violation(
                CloseCode::InvalidStreamHeader,
                "reserved subgroup id mode",
            ));
        }
    };
    let publisher_priority = if stream_type & SUBGROUP_DEFAULT_PRIORITY == 0 {
        Some(get_u8(buf)?)
    } else {
        None
    };
    Ok(SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id,
        publisher_priority,
        properties: stream_type & PROPERTIES_BIT != 0,
        end_of_group: stream_type & SUBGROUP_END_OF_GROUP != 0,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubgroupObjectField {
    pub(crate) object_id_delta: u64,
    pub(crate) properties: ExtensionHeaders,
    pub(crate) payload: Bytes,
    pub(crate) status: Option<u64>,
}

fn get_subgroup_object_head(
    properties: bool,
    buf: &mut impl Buf,
) -> Result<(SubgroupObjectField, usize), DecodeError> {
    let object_id_delta = get_vi64(buf)?;
    let properties = if properties {
        get_properties(buf)?
    } else {
        ExtensionHeaders::default()
    };
    let len = get_declared_length(buf)?;
    let status = (len == 0).then(|| get_vi64(buf)).transpose()?;
    let head = SubgroupObjectField {
        object_id_delta,
        properties,
        payload: Bytes::new(),
        status,
    };
    Ok((head, len))
}

const FETCH_SUBGROUP_MASK: u64 = 0x03;
const FETCH_OBJECT_ID_DELTA: u64 = 0x04;
const FETCH_GROUP_ID_DELTA: u64 = 0x08;
const FETCH_PRIORITY: u64 = 0x10;
const FETCH_PROPERTIES: u64 = 0x20;
const FETCH_DATAGRAM: u64 = 0x40;
const END_OF_NON_EXISTENT_RANGE: u64 = 0x8C;
const END_OF_UNKNOWN_RANGE: u64 = 0x10C;
// draft-23 §11.4.1 only.
const END_OF_TIMED_OUT_RANGE: u64 = 0x20C;
const END_OF_GONE_RANGE: u64 = 0x40C;
const END_OF_GROUP_INDICATOR: u64 = 0x80;
const END_OF_TRACK_INDICATOR: u64 = 0x81;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchField {
    Object {
        flags: u64,
        group_id_delta: Option<u64>,
        subgroup_id: Option<u64>,
        object_id_delta: Option<u64>,
        publisher_priority: Option<u8>,
        properties: ExtensionHeaders,
        payload: Bytes,
    },
    EndOfRange {
        /// `None` for a range of objects that do not exist.
        status: Option<RangeStatus>,
        group_id_delta: u64,
        object_id_delta: u64,
    },
    /// draft-23 End of Group and End of Track: the prior Object is the last
    /// one of its Group.
    EndOfGroup,
}

fn get_fetch_field(revision: Revision, buf: &mut impl Buf) -> Result<FetchField, DecodeError> {
    let flags = get_vi64(buf)?;
    match flags {
        END_OF_TIMED_OUT_RANGE | END_OF_GONE_RANGE if revision == Revision::Draft23 => {
            return Ok(FetchField::EndOfRange {
                status: Some(if flags == END_OF_GONE_RANGE {
                    RangeStatus::Gone
                } else {
                    RangeStatus::TimedOut
                }),
                group_id_delta: get_vi64(buf)?,
                object_id_delta: get_vi64(buf)?,
            });
        }
        END_OF_GROUP_INDICATOR | END_OF_TRACK_INDICATOR if revision == Revision::Draft23 => {
            return Ok(FetchField::EndOfGroup);
        }
        END_OF_NON_EXISTENT_RANGE | END_OF_UNKNOWN_RANGE => {
            return Ok(FetchField::EndOfRange {
                status: (flags == END_OF_UNKNOWN_RANGE).then_some(RangeStatus::Unknown),
                group_id_delta: get_vi64(buf)?,
                object_id_delta: get_vi64(buf)?,
            });
        }
        flags if flags >= 0x80 => {
            return Err(DecodeError::violation(
                CloseCode::MalformedObject,
                "unknown serialization flags",
            ));
        }
        _ => {}
    }
    let group_id_delta = (flags & FETCH_GROUP_ID_DELTA != 0)
        .then(|| get_vi64(buf))
        .transpose()?;
    let subgroup_id = (flags & FETCH_DATAGRAM == 0 && flags & FETCH_SUBGROUP_MASK == 0x03)
        .then(|| get_vi64(buf))
        .transpose()?;
    let object_id_delta = (flags & FETCH_OBJECT_ID_DELTA != 0)
        .then(|| get_vi64(buf))
        .transpose()?;
    let publisher_priority = (flags & FETCH_PRIORITY != 0)
        .then(|| get_u8(buf))
        .transpose()?;
    let properties = if flags & FETCH_PROPERTIES != 0 {
        get_properties(buf)?
    } else {
        ExtensionHeaders::default()
    };
    let payload = get_length_prefixed(buf)?;
    Ok(FetchField::Object {
        flags,
        group_id_delta,
        subgroup_id,
        object_id_delta,
        publisher_priority,
        properties,
        payload,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamFrame {
    SubgroupHeader(SubgroupHeader),
    SubgroupObject {
        field: SubgroupObjectField,
        receive_time: Duration,
    },
    SubgroupObjectHead {
        field: SubgroupObjectField,
        payload_len: usize,
    },
    Payload {
        data: Bytes,
        completed_in: Option<Duration>,
    },
    FetchHeader {
        request_id: u64,
    },
    FetchField(FetchField),
    Padding,
}

#[derive(Debug, Default)]
enum DecoderState {
    #[default]
    Start,
    Subgroup(SubgroupDecoder),
    Fetch,
}

#[derive(Debug)]
struct SubgroupDecoder {
    properties: bool,
    splitter: PayloadSplitter,
}

impl SubgroupDecoder {
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<StreamFrame>, DecodeError> {
        let properties = self.properties;
        let split = self.splitter.decode(src, |src| {
            let mut buf = &src[..];
            let head = match get_subgroup_object_head(properties, &mut buf) {
                Ok(head) => head,
                Err(DecodeError::NeedMoreData) => return Ok(None),
                Err(violation) => return Err(violation),
            };
            let consumed = src.len() - buf.len();
            src.advance(consumed);
            Ok(Some(head))
        })?;
        Ok(split.map(|split| match split {
            PayloadSplit::Object {
                head: mut field,
                payload,
                receive_time,
            } => {
                field.payload = payload;
                StreamFrame::SubgroupObject {
                    field,
                    receive_time,
                }
            }
            PayloadSplit::Head {
                head: field,
                payload_len,
            } => StreamFrame::SubgroupObjectHead { field, payload_len },
            PayloadSplit::Payload { data, completed_in } => {
                StreamFrame::Payload { data, completed_in }
            }
        }))
    }
}

/// Whether a unidirectional stream of `stream_type` carries Objects (draft-18
/// §3.4), as opposed to control messages.
pub(super) fn is_data_stream_type(stream_type: u64) -> bool {
    is_subgroup_type(stream_type) || matches!(stream_type, FETCH_HEADER | PADDING_STREAM)
}

#[derive(Debug)]
pub(crate) struct StreamDecoder {
    revision: Revision,
    state: DecoderState,
}

impl StreamDecoder {
    pub(crate) fn new(revision: Revision) -> Self {
        Self {
            revision,
            state: DecoderState::Start,
        }
    }

    fn parse(&mut self, buf: &mut &[u8]) -> Result<StreamFrame, DecodeError> {
        match self.state {
            DecoderState::Start => {
                let stream_type = get_vi64(buf)?;
                if stream_type == PADDING_STREAM {
                    return Ok(StreamFrame::Padding);
                }
                if stream_type == FETCH_HEADER {
                    let request_id = get_vi64(buf)?;
                    self.state = DecoderState::Fetch;
                    return Ok(StreamFrame::FetchHeader { request_id });
                }
                if !is_subgroup_type(stream_type) {
                    return Err(DecodeError::violation(
                        CloseCode::InvalidStreamHeader,
                        "unknown unidirectional stream type",
                    ));
                }
                let header = get_subgroup_header(stream_type, buf)?;
                self.state = DecoderState::Subgroup(SubgroupDecoder {
                    properties: header.properties,
                    splitter: PayloadSplitter::after_header(buf),
                });
                Ok(StreamFrame::SubgroupHeader(header))
            }
            DecoderState::Subgroup(_) => unreachable!("decode reads subgroup objects itself"),
            DecoderState::Fetch => Ok(StreamFrame::FetchField(get_fetch_field(
                self.revision,
                buf,
            )?)),
        }
    }
}

impl Decoder for StreamDecoder {
    type Item = StreamFrame;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if let DecoderState::Subgroup(subgroup) = &mut self.state {
            return Ok(subgroup.decode(src)?);
        }
        let mut buf = &src[..];
        match self.parse(&mut buf) {
            Ok(frame) => {
                let consumed = src.len() - buf.len();
                src.advance(consumed);
                Ok(Some(frame))
            }
            Err(DecodeError::NeedMoreData) => Ok(None),
            Err(violation) => Err(violation.into()),
        }
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match self.decode(src)? {
            Some(frame) => Ok(Some(frame)),
            None if src.is_empty()
                && !matches!(&self.state, DecoderState::Subgroup(subgroup) if subgroup.splitter.inside_payload()) =>
            {
                Ok(None)
            }
            None => Err(DecodeError::violation(
                CloseCode::TruncatedObject,
                "bytes remaining on stream",
            )
            .into()),
        }
    }
}

#[derive(Debug)]
pub(crate) struct SubgroupState {
    header: SubgroupHeader,
    prev_object_id: Option<u64>,
    default_priority: u8,
}

impl SubgroupState {
    pub(crate) fn new(header: SubgroupHeader) -> Self {
        Self {
            header,
            prev_object_id: None,
            default_priority: DEFAULT_PUBLISHER_PRIORITY,
        }
    }

    pub(crate) fn start(&self) -> Option<SubgroupStart> {
        Some(SubgroupStart {
            group_id: self.header.group_id,
            subgroup_id: self.header.subgroup_id?,
            publisher_priority: self.priority(),
            ends_group: self.header.end_of_group,
        })
    }

    fn priority(&self) -> u8 {
        self.header
            .publisher_priority
            .unwrap_or(self.default_priority)
    }

    pub(crate) fn object(&mut self, field: SubgroupObjectField) -> Result<Object, DecodeError> {
        let object_id = object_id_from_delta(field.object_id_delta, self.prev_object_id).ok_or(
            DecodeError::violation(CloseCode::DeltaEncodingOverflow, "object id overflows"),
        )?;
        self.prev_object_id = Some(object_id);
        let subgroup_id = *self.header.subgroup_id.get_or_insert(object_id);
        let status = match field.status {
            Some(code) => status_with_properties(code, &field.properties)?,
            None => ObjectStatus::Normal,
        };

        Ok(Object {
            location: Location {
                group_id: self.header.group_id,
                object_id,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id },
            publisher_priority: self.priority(),
            status,
            extension_headers: field.properties,
            payload: field.payload,
            ends_group: false,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct PriorObject {
    subgroup_id: Option<u64>,
    publisher_priority: u8,
}

#[derive(Debug)]
pub(crate) struct FetchState {
    revision: Revision,
    group_order: GroupOrder,
    location: Option<Location>,
    object: Option<PriorObject>,
}

impl FetchState {
    pub(crate) fn new(revision: Revision) -> Self {
        Self {
            revision,
            group_order: GroupOrder::Ascending,
            location: None,
            object: None,
        }
    }

    fn resolve_location(
        &self,
        group_id_delta: Option<u64>,
        object_id_delta: Option<u64>,
    ) -> Result<Location, DecodeError> {
        let Some(prior) = self.location else {
            return match (group_id_delta, object_id_delta) {
                (Some(group_id), Some(object_id)) => Ok(Location {
                    group_id,
                    object_id,
                }),
                _ => Err(DecodeError::violation(
                    CloseCode::MalformedObject,
                    "first fetch object refers to a prior object",
                )),
            };
        };
        let overflow =
            || DecodeError::violation(CloseCode::DeltaEncodingOverflow, "fetch location overflows");
        let group_id = match group_id_delta {
            Some(delta) => {
                let step = delta.checked_add(1).ok_or_else(overflow)?;
                match self.group_order {
                    GroupOrder::Descending => prior.group_id.checked_sub(step),
                    _ => prior.group_id.checked_add(step),
                }
                .ok_or_else(overflow)?
            }
            None => prior.group_id,
        };
        let object_id = match (group_id_delta, object_id_delta) {
            (Some(_), Some(object_id)) => Some(object_id),
            (None, Some(delta)) => match self.revision {
                Revision::Draft18 => prior.object_id.checked_add(delta),
                Revision::Draft23 => delta
                    .checked_add(2)
                    .and_then(|step| prior.object_id.checked_add(step)),
            },
            (_, None) => prior.object_id.checked_add(1),
        }
        .ok_or_else(overflow)?;
        Ok(Location {
            group_id,
            object_id,
        })
    }

    /// The Location an End of Range indicator names. draft-23 delta encodes
    /// it apart from the Objects: a Group ID Delta of 0 stays in the Group.
    fn resolve_range_end(
        &self,
        group_id_delta: u64,
        object_id_delta: u64,
    ) -> Result<Location, DecodeError> {
        let (Revision::Draft23, Some(prior)) = (self.revision, self.location) else {
            return self.resolve_location(Some(group_id_delta), Some(object_id_delta));
        };
        let overflow =
            || DecodeError::violation(CloseCode::DeltaEncodingOverflow, "fetch location overflows");
        let group_id = match self.group_order {
            GroupOrder::Descending => prior.group_id.checked_sub(group_id_delta),
            _ => prior.group_id.checked_add(group_id_delta),
        }
        .ok_or_else(overflow)?;
        let object_id = match group_id_delta {
            0 => object_id_delta
                .checked_add(1)
                .and_then(|step| prior.object_id.checked_add(step))
                .ok_or_else(overflow)?,
            _ => object_id_delta,
        };
        Ok(Location {
            group_id,
            object_id,
        })
    }

    pub(crate) fn object(&mut self, field: FetchField) -> Result<Option<Fetch>, DecodeError> {
        match field {
            FetchField::EndOfGroup => {
                let Some(location) = &mut self.location else {
                    return Err(DecodeError::violation(
                        CloseCode::MalformedObject,
                        "End of Group before any fetch object",
                    ));
                };
                location.object_id = u64::MAX;
                Ok(None)
            }
            FetchField::EndOfRange {
                status,
                group_id_delta,
                object_id_delta,
            } => {
                let last = self.resolve_range_end(group_id_delta, object_id_delta)?;
                self.location = Some(last);
                Ok(status.map(|status| Fetch::UnknownRange { last, status }))
            }
            FetchField::Object {
                flags,
                group_id_delta,
                subgroup_id,
                object_id_delta,
                publisher_priority,
                properties,
                payload,
            } => {
                let location = self.resolve_location(group_id_delta, object_id_delta)?;
                let prior = self.object;
                let needs_prior = || {
                    DecodeError::violation(
                        CloseCode::MalformedObject,
                        "fetch object refers to a missing prior object",
                    )
                };
                let forwarding = if flags & FETCH_DATAGRAM != 0 {
                    ForwardingPreference::Datagram
                } else {
                    let prior_subgroup = || {
                        prior
                            .and_then(|prior| prior.subgroup_id)
                            .ok_or_else(needs_prior)
                    };
                    let subgroup_id = match flags & FETCH_SUBGROUP_MASK {
                        0x00 => 0,
                        0x01 => prior_subgroup()?,
                        0x02 => prior_subgroup()?
                            .checked_add(1)
                            .ok_or(DecodeError::violation(
                                CloseCode::DeltaEncodingOverflow,
                                "subgroup id overflows",
                            ))?,
                        _ => subgroup_id.expect("the decoder reads the field for mode 0x03"),
                    };
                    ForwardingPreference::Subgroup { subgroup_id }
                };
                let publisher_priority = match publisher_priority {
                    Some(priority) => priority,
                    None => prior.ok_or_else(needs_prior)?.publisher_priority,
                };
                self.location = Some(location);
                self.object = Some(PriorObject {
                    subgroup_id: match forwarding {
                        ForwardingPreference::Subgroup { subgroup_id } => Some(subgroup_id),
                        ForwardingPreference::Datagram => prior.and_then(|prior| prior.subgroup_id),
                    },
                    publisher_priority,
                });
                Ok(Some(Fetch::Object(Object {
                    location,
                    forwarding,
                    publisher_priority,
                    status: ObjectStatus::Normal,
                    extension_headers: properties,
                    payload,
                    ends_group: false,
                })))
            }
        }
    }
}

type UniStreamReceiver = StreamReceiver<{ 64 * 1024 }, StreamDecoder>;

/// A data stream and the session it came on, which a broken MUST closes.
#[derive(Debug)]
struct DataStream {
    frames: UniStreamReceiver,
    connection: Weak<Connection>,
    revision: Revision,
    /// The one of the two its header names, for the log.
    track_alias: Option<u64>,
    request_id: Option<u64>,
}

impl DataStream {
    async fn receive(&mut self) -> Result<Option<StreamFrame>, StreamReceiveError> {
        let frame = self.frames.receive().await;
        if let Err(StreamReceiveError::Decode(reason)) = &frame {
            let close_code = self.frames.close_code();
            match (self.revision, self.frames.violation_code()) {
                (Revision::Draft18, Some(code)) => self.close_session(code, close_code, reason),
                (Revision::Draft18, None) => {}
                // §11.3 only says SHOULD for a FIN inside an Object
                (Revision::Draft23, _)
                    if self.frames.over_local_limit()
                        || close_code == Some(CloseCode::TruncatedObject) => {}
                (Revision::Draft23, code) => self.close_session(
                    code.unwrap_or(TerminationErrorCode::ProtocolViolation),
                    close_code,
                    reason,
                ),
            }
        }
        frame
    }

    /// A rule broken by an Object that decoded. An unknown Object Status is
    /// only a SHOULD on draft-18 (§11.2.1.1).
    fn violation(&self, error: DecodeError) -> StreamReceiveError {
        let reason = error.to_string();
        match (&error, self.revision) {
            (DecodeError::Violation { code, .. }, _) => {
                self.close_session(*code, error.close_code(), &reason)
            }
            (_, Revision::Draft23) => self.close_session(
                TerminationErrorCode::ProtocolViolation,
                error.close_code(),
                &reason,
            ),
            _ => {}
        }
        StreamReceiveError::ProtocolViolation(reason)
    }

    /// The rules are those of draft-18 §1.4.3, §11.2.1.2, §11.4.2 and §11.4.4,
    /// and draft-23 §8.3 and §11. A FIN inside an Object and a length over the
    /// local limit close nothing.
    fn close_session(
        &self,
        code: TerminationErrorCode,
        close_code: Option<CloseCode>,
        reason: &str,
    ) {
        if let Some(connection) = self.connection.upgrade() {
            tracing::error!(
                track_alias = self.track_alias,
                request_id = self.request_id,
                error_reason = reason,
                "Protocol violation on a data stream; closing session"
            );
            connection.close_for_violation(close_code, code, reason);
        }
    }
}

pub(crate) async fn accept_uni_stream(
    revision: Revision,
    stream: BoxedReceiveStream,
    connection: Weak<Connection>,
) -> Result<Option<IncomingStream>, StreamReceiveError> {
    let mut frames = UniStreamReceiver::new(stream, StreamDecoder::new(revision));
    let header = frames.receive().await?;
    let stream = DataStream {
        frames,
        connection,
        revision,
        track_alias: None,
        request_id: None,
    };
    match header {
        None | Some(StreamFrame::Padding) => Ok(None),
        Some(StreamFrame::SubgroupHeader(header)) => {
            Ok(Some(IncomingStream::Subgroup(StreamDataReceiver::new(
                header.track_alias,
                version::SubgroupReader::Draft18(SubgroupReader {
                    revision,
                    stream: DataStream {
                        track_alias: Some(header.track_alias),
                        ..stream
                    },
                    state: SubgroupState::new(header),
                    streaming_payload_len: 0,
                }),
            ))))
        }
        Some(StreamFrame::FetchHeader { request_id }) => {
            Ok(Some(IncomingStream::Fetch(FetchDataReceiver::new(
                request_id,
                version::FetchReader::Draft18(FetchReader {
                    stream: DataStream {
                        request_id: Some(request_id),
                        ..stream
                    },
                    state: FetchState::new(revision),
                }),
            ))))
        }
        Some(
            StreamFrame::SubgroupObject { .. }
            | StreamFrame::SubgroupObjectHead { .. }
            | StreamFrame::Payload { .. }
            | StreamFrame::FetchField(_),
        ) => {
            unreachable!("the decoder yields a header first")
        }
    }
}

#[derive(Debug)]
pub(crate) struct SubgroupReader {
    revision: Revision,
    stream: DataStream,
    state: SubgroupState,
    streaming_payload_len: usize,
}

impl SubgroupReader {
    pub(crate) fn revision(&self) -> Revision {
        self.revision
    }

    pub(crate) fn group_id(&self) -> u64 {
        self.state.header.group_id
    }

    pub(crate) fn start(&self) -> Option<SubgroupStart> {
        self.state.start()
    }

    pub(crate) fn inherit_priority(&mut self, default_publisher_priority: u8) {
        self.state.default_priority = default_publisher_priority;
    }

    pub(crate) async fn next_part(&mut self) -> Result<Option<SubgroupPart>, StreamReceiveError> {
        let part = match self.stream.receive().await? {
            Some(StreamFrame::SubgroupObject {
                field,
                receive_time,
            }) => {
                let object = self
                    .state
                    .object(field)
                    .map_err(|error| self.stream.violation(error))?;
                self.log_received(
                    object.location.object_id,
                    object.payload.len(),
                    receive_time,
                );
                SubgroupPart::Object(object)
            }
            Some(StreamFrame::SubgroupObjectHead { field, payload_len }) => {
                let object = self
                    .state
                    .object(field)
                    .map_err(|error| self.stream.violation(error))?;
                self.streaming_payload_len = payload_len;
                SubgroupPart::ObjectStart {
                    object,
                    payload_len,
                }
            }
            Some(StreamFrame::Payload { data, completed_in }) => {
                if let (Some(receive_time), Some(object_id)) =
                    (completed_in, self.state.prev_object_id)
                {
                    self.log_received(object_id, self.streaming_payload_len, receive_time);
                }
                SubgroupPart::Payload {
                    data,
                    last: completed_in.is_some(),
                }
            }
            Some(_) => unreachable!("a subgroup stream has one header"),
            None => return Ok(None),
        };
        Ok(Some(part))
    }

    fn log_received(&self, object_id: u64, payload_bytes: usize, receive_time: Duration) {
        tracing::debug!(
            track_alias = self.state.header.track_alias,
            group_id = self.state.header.group_id,
            object_id,
            payload_bytes,
            receive_us = receive_time.as_micros() as u64,
            "subgroup object received"
        );
    }
}

#[derive(Debug)]
pub(crate) struct FetchReader {
    stream: DataStream,
    state: FetchState,
}

impl FetchReader {
    pub(crate) fn revision(&self) -> Revision {
        self.state.revision
    }

    pub(crate) fn stop(&mut self, error_code: u64) {
        self.stream.frames.stop(error_code);
    }

    pub(crate) fn set_group_order(&mut self, group_order: GroupOrder) {
        self.state.group_order = group_order;
    }

    pub(crate) async fn next(&mut self) -> Result<Fetch, StreamReceiveError> {
        loop {
            match self.stream.receive().await? {
                Some(StreamFrame::FetchField(field)) => {
                    if let Some(fetched) = self
                        .state
                        .object(field)
                        .map_err(|error| self.stream.violation(error))?
                    {
                        return Ok(fetched);
                    }
                }
                Some(_) => unreachable!("a FETCH stream has one header"),
                None => return Ok(Fetch::End),
            }
        }
    }
}

pub(crate) struct SubgroupEncoder {
    revision: Revision,
    track_alias: u64,
    prev_object_id: Option<u64>,
}

impl SubgroupEncoder {
    pub(crate) fn new(revision: Revision, track_alias: u64) -> Self {
        Self {
            revision,
            track_alias,
            prev_object_id: None,
        }
    }

    pub(crate) fn revision(&self) -> Revision {
        self.revision
    }

    pub(crate) fn header(&mut self, start: SubgroupStart) -> BytesMut {
        let mut stream_type = 0x10 | PROPERTIES_BIT;
        if start.subgroup_id != 0 {
            stream_type |= 0b10 << 1;
        }
        if start.ends_group {
            stream_type |= SUBGROUP_END_OF_GROUP;
        }
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, stream_type);
        put_vi64(&mut buf, self.track_alias);
        put_vi64(&mut buf, start.group_id);
        if start.subgroup_id != 0 {
            put_vi64(&mut buf, start.subgroup_id);
        }
        buf.put_u8(start.publisher_priority);
        buf
    }

    pub(crate) fn object_head(
        &mut self,
        object: &Object,
        payload_len: usize,
    ) -> anyhow::Result<BytesMut> {
        let object_id = object.location.object_id;
        let delta = version::object_id_delta(self.prev_object_id, object_id)?;
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, delta);
        if payload_len == 0 && object.status != ObjectStatus::Normal {
            put_properties(&mut buf, &ExtensionHeaders::default())?;
        } else {
            put_properties(&mut buf, &object.extension_headers)?;
        }
        put_vi64(&mut buf, payload_len as u64);
        if payload_len == 0 {
            put_vi64(&mut buf, status_code(object.status));
        }
        self.prev_object_id = Some(object_id);
        Ok(buf)
    }
}

/// How a test's subgroup header carries the Subgroup ID (draft-18 §11.4.2).
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum SubgroupId {
    /// The mode that means Subgroup ID zero.
    None,
    /// The first Object ID is the Subgroup ID.
    FirstObjectIdDelta,
    Value(u64),
}

/// What a test writes after an Object ID Delta.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) enum SubgroupObject {
    Payload(Bytes),
    Status(u64),
}

#[cfg(test)]
impl SubgroupEncoder {
    /// A header in the Subgroup ID mode `subgroup_id` names, for the forms
    /// `header` does not write.
    pub(crate) fn raw_header(
        &self,
        group_id: u64,
        subgroup_id: SubgroupId,
        publisher_priority: u8,
    ) -> BytesMut {
        let mode = match subgroup_id {
            SubgroupId::None => 0b00,
            SubgroupId::FirstObjectIdDelta => 0b01,
            SubgroupId::Value(_) => 0b10,
        };
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, 0x10 | PROPERTIES_BIT | (mode << 1));
        put_vi64(&mut buf, self.track_alias);
        put_vi64(&mut buf, group_id);
        if let SubgroupId::Value(subgroup_id) = subgroup_id {
            put_vi64(&mut buf, subgroup_id);
        }
        buf.put_u8(publisher_priority);
        buf
    }

    /// An object up to its payload.
    pub(crate) fn raw_object_head(
        object_id_delta: u64,
        properties: &ExtensionHeaders,
        payload_len: usize,
    ) -> BytesMut {
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, object_id_delta);
        put_properties(&mut buf, properties).expect("encodable test properties");
        put_vi64(&mut buf, payload_len as u64);
        buf
    }

    pub(crate) fn raw_object(
        object_id_delta: u64,
        properties: &ExtensionHeaders,
        object: &SubgroupObject,
    ) -> BytesMut {
        match object {
            SubgroupObject::Payload(payload) => {
                let mut buf = Self::raw_object_head(object_id_delta, properties, payload.len());
                buf.extend_from_slice(payload);
                buf
            }
            SubgroupObject::Status(status) => {
                let mut buf = Self::raw_object_head(object_id_delta, properties, 0);
                put_vi64(&mut buf, *status);
                buf
            }
        }
    }
}

const DATAGRAM_PROPERTIES: u64 = 0x01;
const DATAGRAM_END_OF_GROUP: u64 = 0x02;
const DATAGRAM_ZERO_OBJECT_ID: u64 = 0x04;
const DATAGRAM_DEFAULT_PRIORITY: u64 = 0x08;
const DATAGRAM_STATUS: u64 = 0x20;

pub(crate) fn encode_datagram(track_alias: u64, object: &Object) -> anyhow::Result<BytesMut> {
    let status = object.payload.is_empty();
    let properties = !object.extension_headers.key_value_pairs.is_empty()
        && object.status == ObjectStatus::Normal;
    let mut datagram_type = 0;
    if properties {
        datagram_type |= DATAGRAM_PROPERTIES;
    }
    if !status && object.ends_group {
        datagram_type |= DATAGRAM_END_OF_GROUP;
    }
    if object.location.object_id == 0 {
        datagram_type |= DATAGRAM_ZERO_OBJECT_ID;
    }
    if status {
        datagram_type |= DATAGRAM_STATUS;
    }
    let mut buf = BytesMut::new();
    put_vi64(&mut buf, datagram_type);
    put_vi64(&mut buf, track_alias);
    put_vi64(&mut buf, object.location.group_id);
    if object.location.object_id != 0 {
        put_vi64(&mut buf, object.location.object_id);
    }
    buf.put_u8(object.publisher_priority);
    if properties {
        put_properties(&mut buf, &object.extension_headers)?;
    }
    if status {
        put_vi64(&mut buf, status_code(object.status));
    } else {
        buf.put_slice(&object.payload);
    }
    Ok(buf)
}

pub(crate) fn decode_datagram(
    revision: Revision,
    data: &mut impl Buf,
) -> Result<Option<(u64, IncomingDatagram)>, DecodeError> {
    get_datagram(revision, data).map_err(|error| match error {
        // A datagram arrives whole.
        DecodeError::NeedMoreData => {
            DecodeError::violation(CloseCode::MalformedObject, "datagram is cut short")
        }
        violation => violation,
    })
}

fn get_datagram(
    revision: Revision,
    data: &mut impl Buf,
) -> Result<Option<(u64, IncomingDatagram)>, DecodeError> {
    let datagram_type = get_vi64(data)?;
    if datagram_type == PADDING_DATAGRAM {
        return Ok(None);
    }
    if datagram_type & !0x2F != 0 {
        return Err(DecodeError::violation(
            CloseCode::InvalidStreamHeader,
            "unknown datagram type",
        ));
    }
    if datagram_type & DATAGRAM_STATUS != 0 && datagram_type & DATAGRAM_END_OF_GROUP != 0 {
        return Err(DecodeError::violation(
            CloseCode::InvalidStreamHeader,
            "a status datagram cannot end its group",
        ));
    }
    let track_alias = get_vi64(data)?;
    let group_id = get_vi64(data)?;
    let object_id = if datagram_type & DATAGRAM_ZERO_OBJECT_ID != 0 {
        0
    } else {
        get_vi64(data)?
    };
    let inherits_priority = datagram_type & DATAGRAM_DEFAULT_PRIORITY != 0;
    let publisher_priority = if inherits_priority {
        DEFAULT_PUBLISHER_PRIORITY
    } else {
        get_u8(data)?
    };
    let properties = if datagram_type & DATAGRAM_PROPERTIES != 0 {
        let properties = get_properties(data)?;
        if properties.key_value_pairs.is_empty() {
            return Err(DecodeError::violation(
                CloseCode::MalformedObject,
                "datagram properties bit with no properties",
            ));
        }
        properties
    } else {
        ExtensionHeaders::default()
    };
    let (status, payload) = if datagram_type & DATAGRAM_STATUS != 0 {
        let status = status_with_properties(get_vi64(data)?, &properties)?;
        (status, Bytes::new())
    } else {
        (ObjectStatus::Normal, data.copy_to_bytes(data.remaining()))
    };
    Ok(Some((
        track_alias,
        IncomingDatagram {
            object: Object {
                location: Location {
                    group_id,
                    object_id,
                },
                forwarding: ForwardingPreference::Datagram,
                publisher_priority,
                status,
                extension_headers: properties,
                payload,
                ends_group: datagram_type & DATAGRAM_END_OF_GROUP != 0,
            },
            inherits_priority,
            version: revision.version(),
        },
    )))
}

pub(crate) fn encode_fetch_header(request_id: u64) -> BytesMut {
    let mut buf = BytesMut::new();
    put_vi64(&mut buf, FETCH_HEADER);
    put_vi64(&mut buf, request_id);
    buf
}

pub(crate) struct FetchEncoder {
    revision: Revision,
    location: Option<Location>,
    object: Option<PriorObject>,
    /// The prior entry is an Object and nothing was left out after it, so an
    /// End of Group or End of Track indicator may follow (§11.4.2.2).
    may_end_group: bool,
}

impl FetchEncoder {
    pub(crate) fn new(revision: Revision) -> Self {
        Self {
            revision,
            location: None,
            object: None,
            may_end_group: false,
        }
    }

    /// The End of Range entries of one gap. draft-18 has no status but
    /// Unknown, so it writes the gap as one entry.
    pub(crate) fn gap(&mut self, ranges: &[(Location, RangeStatus)]) -> Option<BytesMut> {
        let ranges = match self.revision {
            Revision::Draft18 => &ranges[ranges.len().checked_sub(1)?..],
            Revision::Draft23 => ranges,
        };
        let mut buf = BytesMut::new();
        for &(last, status) in ranges {
            buf.extend_from_slice(&self.end_of_range(last, status)?);
        }
        Some(buf)
    }

    fn end_of_range(&mut self, last: Location, status: RangeStatus) -> Option<BytesMut> {
        if !can_mark_unknown_range(self.revision.version(), self.location, last) {
            return None;
        }
        let (group_id_delta, object_id_delta) = match (self.revision, self.location) {
            (_, None) => (last.group_id, last.object_id),
            (Revision::Draft18, Some(prior)) => {
                (last.group_id.abs_diff(prior.group_id) - 1, last.object_id)
            }
            (Revision::Draft23, Some(prior)) if prior.group_id == last.group_id => {
                (0, last.object_id - prior.object_id - 1)
            }
            (Revision::Draft23, Some(prior)) => {
                (last.group_id.abs_diff(prior.group_id), last.object_id)
            }
        };
        let flags = match (self.revision, status) {
            (Revision::Draft23, RangeStatus::TimedOut) => END_OF_TIMED_OUT_RANGE,
            (Revision::Draft23, RangeStatus::Gone) => END_OF_GONE_RANGE,
            _ => END_OF_UNKNOWN_RANGE,
        };
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, flags);
        put_vi64(&mut buf, group_id_delta);
        put_vi64(&mut buf, object_id_delta);
        self.location = Some(last);
        self.may_end_group = false;
        Some(buf)
    }

    pub(crate) fn omit_object(&mut self) {
        self.may_end_group = false;
    }

    /// The draft-23 indicator an End of Group or End of Track status writes,
    /// when the prior entry is an Object of that Group and none was left out
    /// or unknown since.
    fn end_of_group(&mut self, object: &Object) -> Option<BytesMut> {
        let indicator = match object.status {
            ObjectStatus::EndOfGroup => END_OF_GROUP_INDICATOR,
            ObjectStatus::EndOfTrack => END_OF_TRACK_INDICATOR,
            ObjectStatus::Normal => return None,
        };
        let prior = self.location.as_mut()?;
        if self.revision != Revision::Draft23
            || !self.may_end_group
            || prior.group_id != object.location.group_id
            || prior.object_id >= object.location.object_id
        {
            return None;
        }
        prior.object_id = u64::MAX;
        self.may_end_group = false;
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, indicator);
        Some(buf)
    }

    pub(crate) fn object(&mut self, object: &Object) -> anyhow::Result<Option<BytesMut>> {
        if object.status != ObjectStatus::Normal {
            return Ok(self.end_of_group(object));
        }
        let Location {
            group_id,
            object_id,
        } = object.location;
        let mut flags = 0u64;
        let mut fields = BytesMut::new();
        let (group_id_delta, object_id_delta) = match self.location {
            None => (Some(group_id), Some(object_id)),
            Some(prior) if prior.group_id == group_id => {
                let delta = object_id.checked_sub(prior.object_id).ok_or_else(|| {
                    anyhow::anyhow!(
                        "object {object_id} precedes {} in its group",
                        prior.object_id
                    )
                })?;
                let field = match (self.revision, delta) {
                    (_, 1) => None,
                    (Revision::Draft18, delta) => Some(delta),
                    (Revision::Draft23, delta) => Some(delta.checked_sub(2).ok_or_else(|| {
                        anyhow::anyhow!("object {object_id} repeats in its group")
                    })?),
                };
                (None, field)
            }
            Some(prior) => {
                let distance = group_id.abs_diff(prior.group_id);
                (Some(distance - 1), Some(object_id))
            }
        };
        if let Some(delta) = group_id_delta {
            flags |= FETCH_GROUP_ID_DELTA;
            put_vi64(&mut fields, delta);
        }
        let subgroup_id = match object.forwarding {
            ForwardingPreference::Datagram => {
                flags |= FETCH_DATAGRAM;
                None
            }
            ForwardingPreference::Subgroup { subgroup_id } => {
                let prior_subgroup = self.object.and_then(|prior| prior.subgroup_id);
                let next_subgroup = prior_subgroup.and_then(|prior| prior.checked_add(1));
                match subgroup_id {
                    0 => {}
                    _ if prior_subgroup == Some(subgroup_id) => flags |= 0x01,
                    _ if next_subgroup == Some(subgroup_id) => flags |= 0x02,
                    _ => {
                        flags |= 0x03;
                        put_vi64(&mut fields, subgroup_id);
                    }
                }
                Some(subgroup_id)
            }
        };
        if let Some(delta) = object_id_delta {
            flags |= FETCH_OBJECT_ID_DELTA;
            put_vi64(&mut fields, delta);
        }
        if self.object.map(|prior| prior.publisher_priority) != Some(object.publisher_priority) {
            flags |= FETCH_PRIORITY;
            fields.put_u8(object.publisher_priority);
        }
        if !object.extension_headers.key_value_pairs.is_empty() {
            flags |= FETCH_PROPERTIES;
            put_properties(&mut fields, &object.extension_headers)?;
        }
        put_vi64(&mut fields, object.payload.len() as u64);
        fields.put_slice(&object.payload);
        self.location = Some(object.location);
        self.may_end_group = true;
        self.object = Some(PriorObject {
            subgroup_id: subgroup_id.or(self.object.and_then(|prior| prior.subgroup_id)),
            publisher_priority: object.publisher_priority,
        });
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, flags);
        buf.put_slice(&fields);
        Ok(Some(buf))
    }
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use tokio_util::codec::Decoder;

    use super::{
        Fetch, FetchEncoder, FetchState, PADDING_STREAM, Revision, StreamDecoder, StreamFrame,
        SubgroupState, decode_datagram, encode_datagram, encode_fetch_header, get_fetch_field,
    };
    use crate::modules::moqt::data_plane::stream::fetch_data_sender::RangeStatus;
    use crate::modules::moqt::{
        control_plane::{
            constants::TerminationErrorCode,
            control_messages::{
                key_value_pair::{KeyValuePair, VariantType},
                messages::parameters::{group_order::GroupOrder, location::Location},
            },
        },
        data_plane::object::{
            MAX_WIRE_DECLARED_LENGTH,
            canonical_object::{ForwardingPreference, Object, SubgroupStart},
            extension_headers::ExtensionHeaders,
            object_status::ObjectStatus,
        },
        runtime::dispatch::incoming_object::IncomingDatagram,
        version::{
            SubgroupEncoder, Version,
            draft18::codec::{DecodeError, put_vi64},
        },
    };
    use crate::modules::test_support::{decode_stream, wire_noise};

    #[test]
    fn draft23_fetch_objects_and_ranges_decode_from_their_bytes() {
        // Arrange: written from draft-23 §11.4. FETCH_HEADER of request 6, then
        // {1, 0}; {1, 2} as delta 0 (+2); {1, 3} with no delta; {3, 1} as
        // Group ID Delta 1 (+1); Objects through {3, 4} do not exist; {3, 5};
        // End of Group; {4, 0}
        let stream = [
            0x05, 0x06, //
            0x1C, 0x01, 0x00, 0x09, 0x01, b'a', //
            0x04, 0x00, 0x01, b'b', //
            0x00, 0x01, b'c', //
            0x0C, 0x01, 0x01, 0x01, b'd', //
            0x80, 0x8C, 0x00, 0x02, //
            0x00, 0x01, b'e', //
            0x80, 0x80, //
            0x0C, 0x00, 0x00, 0x01, b'f',
        ];
        let object = |group_id, object_id, payload: &'static [u8]| {
            Fetch::Object(Object {
                location: Location {
                    group_id,
                    object_id,
                },
                forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
                publisher_priority: 9,
                status: ObjectStatus::Normal,
                extension_headers: ExtensionHeaders::default(),
                payload: Bytes::from_static(payload),
                ends_group: false,
            })
        };
        let mut decoder = StreamDecoder::new(Revision::Draft23);
        let mut bytes = BytesMut::from(&stream[..]);
        let mut state = FetchState::new(Revision::Draft23);

        // Act
        let header = decoder.decode(&mut bytes).unwrap();
        let mut decoded = Vec::new();
        while let Some(frame) = decoder.decode(&mut bytes).unwrap() {
            let StreamFrame::FetchField(field) = frame else {
                panic!("expected a fetch field, got {frame:?}");
            };
            decoded.extend(state.object(field).unwrap());
        }

        // Assert
        assert_eq!(header, Some(StreamFrame::FetchHeader { request_id: 6 }));
        assert_eq!(
            decoded,
            [
                object(1, 0, b"a"),
                object(1, 2, b"b"),
                object(1, 3, b"c"),
                object(3, 1, b"d"),
                object(3, 5, b"e"),
                object(4, 0, b"f"),
            ]
        );
        assert!(bytes.is_empty());
    }

    #[test]
    fn draft23_ends_a_group_only_right_after_its_last_object() {
        let status = |status, object_id| {
            let mut object = object(1, object_id, subgroup(0), b"");
            object.status = status;
            object
        };
        for (before_status, end_status, indicator) in [
            ("nothing", ObjectStatus::EndOfGroup, Some(0x80)),
            ("nothing", ObjectStatus::EndOfTrack, Some(0x81)),
            ("an Object left out", ObjectStatus::EndOfGroup, None),
            ("an Object left out", ObjectStatus::EndOfTrack, None),
            ("an unknown range", ObjectStatus::EndOfGroup, None),
            ("an unknown range", ObjectStatus::EndOfTrack, None),
        ] {
            // Arrange
            let mut encoder = FetchEncoder::new(Revision::Draft23);
            encoder.object(&object(1, 0, subgroup(0), b"a")).unwrap();
            match before_status {
                "an Object left out" => encoder.omit_object(),
                "an unknown range" => {
                    let last = Location {
                        group_id: 1,
                        object_id: 2,
                    };
                    encoder.gap(&[(last, RangeStatus::Unknown)]).unwrap();
                }
                _ => {}
            }

            // Act
            let written = encoder.object(&status(end_status, 3)).unwrap();

            // Assert: §11.4.2.2, the indicator as a 2-byte §8.1 integer
            assert_eq!(
                written.as_deref(),
                indicator
                    .map(|code| [0x80, code])
                    .as_ref()
                    .map(|code| &code[..]),
                "{before_status}, {end_status:?}"
            );
        }
    }

    #[test]
    fn a_stream_of_any_bytes_yields_no_more_frames_than_bytes() {
        for stream_type in 0..=u8::MAX {
            for mut bytes in wire_noise() {
                // Arrange
                bytes.insert(0, stream_type);

                // Act / Assert: `decode_stream` panics when the frames
                // outnumber the bytes
                decode_stream(StreamDecoder::new(Revision::Draft18), &bytes);
            }
        }
    }

    fn object(
        group_id: u64,
        object_id: u64,
        forwarding: ForwardingPreference,
        payload: &'static [u8],
    ) -> Object {
        Object {
            location: Location {
                group_id,
                object_id,
            },
            forwarding,
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::from_static(payload),
            ends_group: false,
        }
    }

    fn subgroup(subgroup_id: u64) -> ForwardingPreference {
        ForwardingPreference::Subgroup { subgroup_id }
    }

    fn frames(buf: BytesMut) -> Vec<StreamFrame> {
        frames_of(Revision::Draft18, buf)
    }

    fn frames_of(revision: Revision, mut buf: BytesMut) -> Vec<StreamFrame> {
        let mut decoder = StreamDecoder::new(revision);
        let mut frames = Vec::new();
        while let Some(frame) = decoder.decode(&mut buf).unwrap() {
            frames.push(frame);
        }
        assert!(buf.is_empty(), "undecoded bytes left: {buf:?}");
        frames
    }

    #[test]
    fn subgroup_objects_round_trip_with_their_properties_and_status() {
        // Arrange
        let mut with_property = object(3, 0, subgroup(2), b"a");
        with_property.extension_headers = ExtensionHeaders::new(vec![
            KeyValuePair {
                key: 7,
                value: VariantType::Odd(Bytes::from_static(b"x")),
            },
            KeyValuePair {
                key: 2,
                value: VariantType::Even(5),
            },
        ]);
        let mut empty_with_property = object(3, 2, subgroup(2), b"");
        empty_with_property.extension_headers = ExtensionHeaders::new(vec![KeyValuePair {
            key: 4,
            value: VariantType::Even(1),
        }]);
        let mut end_of_group = object(3, 4, subgroup(2), b"");
        end_of_group.status = ObjectStatus::EndOfGroup;
        let mut encoder = SubgroupEncoder::new(Version::Draft18, 9);
        let mut stream = encoder
            .header(SubgroupStart {
                group_id: 3,
                subgroup_id: 2,
                publisher_priority: 128,
                ends_group: true,
            })
            .unwrap();
        stream.extend_from_slice(&encoder.object(&with_property).unwrap());
        stream.extend_from_slice(&encoder.object(&object(3, 1, subgroup(2), b"b")).unwrap());
        stream.extend_from_slice(&encoder.object(&empty_with_property).unwrap());
        stream.extend_from_slice(&encoder.object(&end_of_group).unwrap());

        // Act
        let mut frames = frames(stream).into_iter();
        let StreamFrame::SubgroupHeader(header) = frames.next().unwrap() else {
            panic!("expected the subgroup header");
        };
        let mut state = SubgroupState::new(header);
        let start = state.start();
        let objects: Vec<Object> = frames
            .map(|frame| match frame {
                StreamFrame::SubgroupObject { field, .. } => state.object(field).unwrap(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();

        // Assert: properties come back in ascending type order
        assert_eq!(state.header.track_alias, 9);
        assert_eq!(
            start,
            Some(SubgroupStart {
                group_id: 3,
                subgroup_id: 2,
                publisher_priority: 128,
                ends_group: true,
            })
        );
        let mut sorted = with_property.clone();
        sorted.extension_headers.key_value_pairs.reverse();
        assert_eq!(
            objects,
            vec![
                sorted,
                object(3, 1, subgroup(2), b"b"),
                empty_with_property,
                end_of_group
            ]
        );
    }

    #[test]
    fn a_field_cut_inside_its_payload_length_needs_more_data_and_leaves_the_buffer() {
        // Arrange: a 300-byte payload takes a two-byte length, 0x81 0x2c
        let payload: &'static [u8] = &[7; 300];
        let sent = object(3, 0, subgroup(2), payload);
        let mut subgroup_encoder = SubgroupEncoder::new(Version::Draft18, 9);
        let subgroup_header = subgroup_encoder
            .header(SubgroupStart {
                group_id: 3,
                subgroup_id: 2,
                publisher_priority: 128,
                ends_group: false,
            })
            .unwrap();
        let subgroup_object = subgroup_encoder.object(&sent).unwrap();
        let fetch_object = FetchEncoder::new(Revision::Draft18)
            .object(&sent)
            .unwrap()
            .unwrap();
        for (header, field) in [
            (subgroup_header, subgroup_object),
            (encode_fetch_header(6), fetch_object),
        ] {
            let cut = field.len() - payload.len() - 1;
            assert_eq!(field[cut - 1..cut + 1], [0x81, 0x2c]);
            let mut decoder = StreamDecoder::new(Revision::Draft18);
            let mut buf = header;
            decoder.decode(&mut buf).unwrap().expect("the header");
            buf.extend_from_slice(&field[..cut]);

            // Act
            let partial = decoder.decode(&mut buf);
            let left = buf.len();
            buf.extend_from_slice(&field[cut..]);
            let whole = decoder.decode(&mut buf);

            // Assert
            assert_eq!(partial.unwrap(), None);
            assert_eq!(left, cut);
            assert!(whole.unwrap().is_some());
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn an_object_split_across_reads_is_its_head_then_its_payload_as_it_arrives() {
        // Arrange: the header, the object's head and two payload bytes first
        let mut encoder = SubgroupEncoder::new(Version::Draft18, 9);
        let mut stream = encoder
            .header(SubgroupStart {
                group_id: 3,
                subgroup_id: 0,
                publisher_priority: 128,
                ends_group: false,
            })
            .unwrap();
        let object = encoder
            .object(&object(3, 0, subgroup(0), b"keyframe"))
            .unwrap();
        let head_len = object.len() - b"keyframe".len();
        stream.extend_from_slice(&object[..head_len + 2]);
        let mut decoder = StreamDecoder::new(Revision::Draft18);

        // Act
        let mut first = Vec::new();
        while let Some(frame) = decoder.decode(&mut stream).unwrap() {
            first.push(frame);
        }
        stream.extend_from_slice(&object[head_len + 2..]);
        let rest = decoder.decode(&mut stream).unwrap();

        // Assert: draft-18 §11.4.2 puts the payload after its length
        let [
            StreamFrame::SubgroupHeader(_),
            StreamFrame::SubgroupObjectHead { payload_len: 8, .. },
            StreamFrame::Payload {
                data,
                completed_in: None,
            },
        ] = &first[..]
        else {
            panic!("expected the header, a head and a first piece, got {first:?}");
        };
        assert_eq!(&data[..], b"ke");
        let Some(StreamFrame::Payload {
            data,
            completed_in: Some(_),
        }) = rest
        else {
            panic!("expected the last piece, got {rest:?}");
        };
        assert_eq!(&data[..], b"yframe");
    }

    #[test]
    fn a_stream_ending_inside_a_payload_is_an_error() {
        // Arrange: the object's head announces 8 payload bytes, then FIN
        let mut encoder = SubgroupEncoder::new(Version::Draft18, 9);
        let mut stream = encoder
            .header(SubgroupStart {
                group_id: 3,
                subgroup_id: 0,
                publisher_priority: 128,
                ends_group: false,
            })
            .unwrap();
        stream.extend_from_slice(
            &encoder
                .object_head(&object(3, 0, subgroup(0), b""), 8)
                .unwrap(),
        );
        let mut decoder = StreamDecoder::new(Revision::Draft18);
        decoder.decode(&mut stream).unwrap();
        decoder.decode(&mut stream).unwrap();

        // Act
        let result = decoder.decode_eof(&mut stream);

        // Assert
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn a_reserved_subgroup_id_mode_and_unknown_stream_types_are_rejected() {
        for stream_type in [0x16u64, 0x80, 0x0F] {
            // Arrange
            let mut buf = BytesMut::new();
            put_vi64(&mut buf, stream_type);
            buf.extend_from_slice(&[0, 0, 0, 0]);

            // Act / Assert
            assert!(
                StreamDecoder::new(Revision::Draft18)
                    .decode(&mut buf)
                    .is_err(),
                "{stream_type:#x}"
            );
        }
    }

    #[test]
    fn subgroup_id_mode_01_gives_every_object_the_first_objects_id() {
        // Arrange: Subgroup ID mode 0b01; objects 5 and 6
        let mut stream = BytesMut::new();
        put_vi64(&mut stream, 0x10 | (0b01 << 1));
        put_vi64(&mut stream, 9);
        put_vi64(&mut stream, 3);
        stream.extend_from_slice(&[7]);
        put_vi64(&mut stream, 5);
        put_vi64(&mut stream, 1);
        stream.extend_from_slice(b"a");
        put_vi64(&mut stream, 0);
        put_vi64(&mut stream, 1);
        stream.extend_from_slice(b"b");

        // Act
        let mut frames = frames(stream).into_iter();
        let StreamFrame::SubgroupHeader(header) = frames.next().unwrap() else {
            panic!("expected the subgroup header");
        };
        let mut state = SubgroupState::new(header);
        let objects: Vec<Object> = frames
            .map(|frame| match frame {
                StreamFrame::SubgroupObject { field, .. } => state.object(field).unwrap(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();

        // Assert
        let with_priority_7 = |mut object: Object| {
            object.publisher_priority = 7;
            object
        };
        assert_eq!(
            objects,
            [
                with_priority_7(object(3, 5, subgroup(5), b"a")),
                with_priority_7(object(3, 6, subgroup(5), b"b")),
            ]
        );
    }

    #[test]
    fn a_status_at_or_before_the_prior_object_writes_no_draft23_indicator() {
        for object_id in [2, 3] {
            // Arrange
            let mut encoder = FetchEncoder::new(Revision::Draft23);
            encoder.object(&object(1, 3, subgroup(0), b"a")).unwrap();
            let mut ending = object(1, object_id, subgroup(0), b"");
            ending.status = ObjectStatus::EndOfGroup;

            // Act
            let written = encoder.object(&ending).unwrap();

            // Assert
            assert_eq!(written, None, "Object {object_id}");
        }
    }

    #[test]
    fn unknown_fetch_serialization_flags_are_rejected() {
        // draft-23 gives 0x80, 0x20C and 0x40C a meaning, draft-18 none
        for flags in [0x80, 0x20C, 0x40C] {
            // Arrange
            let mut field = BytesMut::new();
            put_vi64(&mut field, flags);
            put_vi64(&mut field, 1);
            put_vi64(&mut field, 1);

            // Act
            let result = get_fetch_field(Revision::Draft18, &mut field.freeze());

            // Assert
            assert!(
                matches!(
                    result,
                    Err(DecodeError::Violation {
                        code: TerminationErrorCode::ProtocolViolation,
                        ..
                    })
                ),
                "{flags:#x}: {result:?}"
            );
        }
    }

    #[test]
    fn a_declared_length_above_the_limit_ends_the_stream() {
        let cases: [(&str, &[u8]); 3] = [
            ("FETCH payload", &[0x05, 0, 0]),
            ("subgroup properties", &[0x11, 1, 2, 128, 0]),
            ("subgroup payload", &[0x10, 1, 2, 128, 0]),
        ];
        for (name, before_length) in cases {
            // Arrange: nothing follows the length, so only the limit can end the decode with an error
            let mut buf = BytesMut::from(before_length);
            put_vi64(&mut buf, MAX_WIRE_DECLARED_LENGTH + 1);
            let mut decoder = StreamDecoder::new(Revision::Draft18);
            decoder.decode(&mut buf).unwrap();

            // Act
            let result = decoder.decode(&mut buf);

            // Assert
            assert!(result.is_err(), "{name}: {result:?}");
        }
    }

    #[test]
    fn a_padding_stream_yields_a_padding_frame() {
        // Arrange
        let mut buf = BytesMut::new();
        put_vi64(&mut buf, PADDING_STREAM);
        buf.extend_from_slice(&[0; 64]);

        // Act
        let frame = StreamDecoder::new(Revision::Draft18)
            .decode(&mut buf)
            .unwrap();

        // Assert
        assert_eq!(frame, Some(StreamFrame::Padding));
    }

    #[test]
    fn datagrams_round_trip_and_padding_datagrams_are_dropped() {
        // Arrange
        let mut ending = object(4, 0, ForwardingPreference::Datagram, b"last");
        ending.ends_group = true;
        let mut status = object(4, 5, ForwardingPreference::Datagram, b"");
        status.status = ObjectStatus::EndOfTrack;
        let mut with_property = object(4, 2, ForwardingPreference::Datagram, b"p");
        with_property.extension_headers = ExtensionHeaders::new(vec![KeyValuePair {
            key: 4,
            value: VariantType::Even(1),
        }]);
        let mut empty_with_property = object(4, 3, ForwardingPreference::Datagram, b"");
        empty_with_property.extension_headers = with_property.extension_headers.clone();
        let mut padding = BytesMut::new();
        put_vi64(&mut padding, 0x132B_3E29);

        for sent in [ending, status, with_property, empty_with_property] {
            // Act
            let mut encoded = encode_datagram(11, &sent).unwrap().freeze();
            let decoded = decode_datagram(Revision::Draft18, &mut encoded).unwrap();

            // Assert: an encoded datagram always states its priority
            assert_eq!(
                decoded,
                Some((11, IncomingDatagram::new(sent, Version::Draft18)))
            );
        }
        assert_eq!(
            decode_datagram(Revision::Draft18, &mut padding.freeze()),
            Ok(None)
        );
    }

    #[test]
    fn invalid_datagram_types_are_protocol_violations() {
        for datagram_type in [0x22u64, 0x10, 0x40] {
            // Arrange
            let mut buf = BytesMut::new();
            put_vi64(&mut buf, datagram_type);
            buf.extend_from_slice(&[0, 0, 0, 0]);

            // Act / Assert
            assert!(
                matches!(
                    decode_datagram(Revision::Draft18, &mut buf.freeze()),
                    Err(DecodeError::Violation { .. })
                ),
                "{datagram_type:#x}"
            );
        }
    }

    fn fetch_round_trip(objects: &[Object], group_order: GroupOrder) -> Vec<Object> {
        let mut encoder = FetchEncoder::new(Revision::Draft18);
        let mut stream = encode_fetch_header(6);
        for object in objects {
            stream.extend_from_slice(&encoder.object(object).unwrap().unwrap());
        }
        let mut frames = frames(stream).into_iter();
        assert_eq!(
            frames.next(),
            Some(StreamFrame::FetchHeader { request_id: 6 })
        );
        let mut state = FetchState::new(Revision::Draft18);
        state.group_order = group_order;
        frames
            .map(|frame| match frame {
                StreamFrame::FetchField(field) => match state.object(field).unwrap() {
                    Some(Fetch::Object(object)) => object,
                    other => panic!("unexpected {other:?}"),
                },
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    fn unknown(last: Location) -> Fetch {
        Fetch::UnknownRange {
            last,
            status: RangeStatus::Unknown,
        }
    }

    #[test]
    fn a_gap_keeps_its_statuses_on_draft23_and_is_one_unknown_range_on_draft18() {
        // Arrange: one gap after an Object, in three statuses
        let location = |group_id, object_id| Location {
            group_id,
            object_id,
        };
        let prior = object(1, 0, subgroup(0), b"a");
        let gap = [
            (location(1, 4), RangeStatus::Gone),
            (location(2, 3), RangeStatus::TimedOut),
            (location(2, 9), RangeStatus::Unknown),
        ];

        for (revision, expected) in [
            (
                Revision::Draft23,
                gap.map(|(last, status)| Fetch::UnknownRange { last, status })
                    .to_vec(),
            ),
            (Revision::Draft18, vec![unknown(location(2, 9))]),
        ] {
            let mut encoder = FetchEncoder::new(revision);
            let mut stream = encode_fetch_header(6);
            stream.extend_from_slice(&encoder.object(&prior).unwrap().unwrap());

            // Act
            stream.extend_from_slice(&encoder.gap(&gap).unwrap());

            // Assert: draft-23 §11.4.2, draft-18 §11.4.4.2
            let mut state = FetchState::new(revision);
            let decoded: Vec<Fetch> = frames_of(revision, stream)
                .into_iter()
                .skip(1)
                .filter_map(|frame| match frame {
                    StreamFrame::FetchField(field) => state.object(field).unwrap(),
                    other => panic!("unexpected {other:?}"),
                })
                .skip(1)
                .collect();
            assert_eq!(decoded, expected, "{revision:?}");
        }
    }

    #[test]
    fn an_end_of_unknown_range_round_trips_first_and_between_objects_in_either_order() {
        let location = |group_id, object_id| Location {
            group_id,
            object_id,
        };
        for (revision, (group_order, items)) in [
            (
                GroupOrder::Ascending,
                vec![
                    unknown(location(0, 3)),
                    Fetch::Object(object(1, 0, subgroup(2), b"a")),
                    unknown(location(3, u64::MAX)),
                    Fetch::Object(object(4, 0, subgroup(2), b"b")),
                    Fetch::Object(object(4, 1, subgroup(2), b"c")),
                ],
            ),
            (
                GroupOrder::Descending,
                vec![
                    Fetch::Object(object(9, 0, subgroup(0), b"x")),
                    unknown(location(7, 4)),
                    Fetch::Object(object(7, 5, subgroup(0), b"y")),
                ],
            ),
        ]
        .into_iter()
        .flat_map(|case| [(Revision::Draft18, case.clone()), (Revision::Draft23, case)])
        {
            // Arrange
            let mut encoder = FetchEncoder::new(revision);
            let mut stream = encode_fetch_header(6);
            for item in &items {
                let bytes = match item {
                    Fetch::Object(object) => encoder.object(object).unwrap(),
                    Fetch::UnknownRange { last, status } => encoder.gap(&[(*last, *status)]),
                    Fetch::End => unreachable!("not encoded"),
                };
                stream.extend_from_slice(&bytes.unwrap());
            }
            let mut state = FetchState::new(revision);
            state.group_order = group_order;

            // Act
            let decoded: Vec<Fetch> = frames_of(revision, stream)
                .into_iter()
                .skip(1)
                .filter_map(|frame| match frame {
                    StreamFrame::FetchField(field) => state.object(field).unwrap(),
                    other => panic!("unexpected {other:?}"),
                })
                .collect();

            // Assert: §11.4.4.2, draft-23 §11.4.2
            assert_eq!(decoded, items, "{revision:?} {group_order:?}");
        }
    }

    #[test]
    fn an_end_of_unknown_range_moves_from_the_prior_group_by_the_delta_plus_one() {
        for (prior, last) in [
            (
                object(1, 0, subgroup(0), b"a"),
                Location {
                    group_id: 3,
                    object_id: 4,
                },
            ),
            (
                object(9, 0, subgroup(0), b"a"),
                Location {
                    group_id: 7,
                    object_id: 4,
                },
            ),
        ] {
            // Arrange
            let mut encoder = FetchEncoder::new(Revision::Draft18);
            encoder.object(&prior).unwrap();

            // Act
            let marker = encoder.gap(&[(last, RangeStatus::Unknown)]).unwrap();

            // Assert: §11.4.4.2 type 0x10C (a 2-byte §1.4.1 integer), then
            // the §11.4.4.1 Group ID Delta 1 and the Object ID
            assert_eq!(&marker[..], &[0x81, 0x0C, 0x01, 0x04], "{last:?}");
        }
    }

    #[test]
    fn an_end_of_unknown_range_in_the_group_of_the_prior_object_cannot_be_encoded() {
        // Arrange
        let mut encoder = FetchEncoder::new(Revision::Draft18);
        encoder.object(&object(1, 0, subgroup(0), b"a")).unwrap();

        // Act
        let marker = encoder.gap(&[(
            Location {
                group_id: 1,
                object_id: 4,
            },
            RangeStatus::Unknown,
        )]);

        // Assert: §11.4.4.1, a Group ID Delta moves to another group
        assert!(marker.is_none());
    }

    #[test]
    fn fetch_objects_round_trip_across_groups_in_either_order() {
        // Arrange
        let mut repriorised = object(1, 2, subgroup(1), b"c");
        repriorised.publisher_priority = 3;
        let ascending = vec![
            object(1, 0, subgroup(0), b"a"),
            object(1, 1, subgroup(1), b"b"),
            repriorised,
            object(1, 5, subgroup(9), b"d"),
            object(4, 0, ForwardingPreference::Datagram, b"e"),
            object(4, 1, subgroup(9), b""),
        ];
        let descending = vec![
            object(9, 0, subgroup(0), b"x"),
            object(7, 3, subgroup(0), b"y"),
            object(2, 0, subgroup(0), b"z"),
        ];

        // Act / Assert
        assert_eq!(
            fetch_round_trip(&ascending, GroupOrder::Ascending),
            ascending
        );
        assert_eq!(
            fetch_round_trip(&descending, GroupOrder::Descending),
            descending
        );
    }

    #[test]
    fn fetch_objects_name_their_subgroup_in_the_shortest_form() {
        // Arrange
        let objects: Vec<Object> = [0, 1, 1, 5]
            .into_iter()
            .enumerate()
            .map(|(object_id, subgroup_id)| {
                object(2, object_id as u64, subgroup(subgroup_id), b"x")
            })
            .collect();
        let mut encoder = FetchEncoder::new(Revision::Draft18);

        // Act
        let modes: Vec<u8> = objects
            .iter()
            .map(|sent| encoder.object(sent).unwrap().unwrap()[0] & 0x03)
            .collect();

        // Assert: subgroup 0, the prior subgroup plus 1, the prior subgroup, and an explicit id
        assert_eq!(modes, [0x00, 0x02, 0x01, 0x03]);
    }

    #[test]
    fn fetch_skips_objects_without_a_draft18_representation() {
        // Arrange
        let mut end_of_group = object(1, 3, subgroup(0), b"");
        end_of_group.status = ObjectStatus::EndOfGroup;

        // Act / Assert
        assert_eq!(
            FetchEncoder::new(Revision::Draft18)
                .object(&end_of_group)
                .unwrap(),
            None
        );
    }

    #[test]
    fn end_of_range_markers_move_the_prior_location_and_only_an_unknown_one_is_reported() {
        // Arrange: object {1,0}, End of Non-Existent Range up to {2,1}, End of
        // Unknown Range up to {3,4}, then the next object as "prior + 1"
        let mut stream = encode_fetch_header(6);
        stream.extend_from_slice(
            &FetchEncoder::new(Revision::Draft18)
                .object(&object(1, 0, subgroup(0), b"a"))
                .unwrap()
                .unwrap(),
        );
        for (flags, group_id_delta, object_id) in [(0x8C, 0, 1), (0x10C, 0, 4)] {
            put_vi64(&mut stream, flags);
            put_vi64(&mut stream, group_id_delta);
            put_vi64(&mut stream, object_id);
        }
        put_vi64(&mut stream, 0x00);
        put_vi64(&mut stream, 1);
        stream.extend_from_slice(b"b");
        let mut state = FetchState::new(Revision::Draft18);

        // Act
        let fetched: Vec<Fetch> = frames(stream)
            .into_iter()
            .skip(1)
            .filter_map(|frame| match frame {
                StreamFrame::FetchField(field) => state.object(field).unwrap(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();

        // Assert: §11.4.4.2
        assert_eq!(
            fetched,
            vec![
                Fetch::Object(object(1, 0, subgroup(0), b"a")),
                unknown(Location {
                    group_id: 3,
                    object_id: 4,
                }),
                Fetch::Object(object(3, 5, subgroup(0), b"b")),
            ]
        );
    }

    #[test]
    fn a_first_fetch_object_that_refers_to_a_prior_one_is_a_protocol_violation() {
        // Arrange: no Group ID Delta on the first object
        let mut stream = encode_fetch_header(6);
        put_vi64(&mut stream, 0x04 | 0x10);
        put_vi64(&mut stream, 0);
        stream.extend_from_slice(&[128]);
        put_vi64(&mut stream, 0);
        let mut frames = frames(stream).into_iter().skip(1);
        let StreamFrame::FetchField(field) = frames.next().unwrap() else {
            panic!("expected a fetch field");
        };

        // Act / Assert
        assert!(matches!(
            FetchState::new(Revision::Draft18).object(field),
            Err(DecodeError::Violation { .. })
        ));
    }

    mod properties {
        use crate::modules::moqt::version::draft18::Revision;
        use bytes::BytesMut;
        use proptest::prelude::*;

        use super::super::{
            Fetch, FetchEncoder, FetchState, StreamDecoder, StreamFrame, SubgroupObjectField,
            SubgroupState, encode_fetch_header,
        };
        use crate::modules::moqt::{
            data_plane::object::canonical_object::{Object, SubgroupStart},
            version::SubgroupEncoder,
        };
        use crate::modules::test_support::{cuts, decode_in_chunks, object_strategies};

        fn subgroup_objects(frames: Vec<StreamFrame>) -> (Option<SubgroupStart>, Vec<Object>) {
            let mut frames = frames.into_iter();
            let Some(StreamFrame::SubgroupHeader(header)) = frames.next() else {
                panic!("expected the subgroup header");
            };
            let mut state = SubgroupState::new(header);
            let mut split: Option<(SubgroupObjectField, BytesMut)> = None;
            let mut objects = Vec::new();
            for frame in frames {
                match frame {
                    StreamFrame::SubgroupObject { field, .. } => {
                        objects.push(state.object(field).unwrap());
                    }
                    StreamFrame::SubgroupObjectHead { field, .. } => {
                        split = Some((field, BytesMut::new()));
                    }
                    StreamFrame::Payload { data, completed_in } => {
                        let (_, payload) = split.as_mut().expect("a payload follows its head");
                        payload.extend_from_slice(&data);
                        if completed_in.is_some() {
                            let (mut field, payload) = split.take().unwrap();
                            field.payload = payload.freeze();
                            objects.push(state.object(field).unwrap());
                        }
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            (state.start(), objects)
        }

        proptest! {
            #[test]
            fn subgroup_objects_read_back_however_the_stream_is_chunked(
                revision in prop_oneof![Just(Revision::Draft18), Just(Revision::Draft23)],
                (start, objects) in object_strategies::draft18_subgroup(),
                cuts in cuts(),
            ) {
                // Arrange
                let mut encoder = SubgroupEncoder::new(revision.version(), 9);
                let mut stream = encoder.header(start).unwrap();
                for object in &objects {
                    stream.extend_from_slice(&encoder.object(object).unwrap());
                }

                // Act
                let frames = decode_in_chunks(StreamDecoder::new(revision), &stream, &cuts);

                // Assert
                prop_assert_eq!(subgroup_objects(frames), (Some(start), objects));
            }

            #[test]
            fn fetch_objects_read_back_however_the_stream_is_chunked(
                revision in prop_oneof![Just(Revision::Draft18), Just(Revision::Draft23)],
                (group_order, objects) in object_strategies::draft18_fetch(),
                cuts in cuts(),
            ) {
                // Arrange
                let mut encoder = FetchEncoder::new(revision);
                let mut stream = encode_fetch_header(6);
                for object in &objects {
                    stream.extend_from_slice(&encoder.object(object).unwrap().unwrap());
                }

                // Act
                let mut frames = decode_in_chunks(StreamDecoder::new(revision), &stream, &cuts).into_iter();

                // Assert
                prop_assert_eq!(frames.next(), Some(StreamFrame::FetchHeader { request_id: 6 }));
                let mut state = FetchState::new(revision);
                state.group_order = group_order;
                let decoded: Vec<Object> = frames
                    .map(|frame| match frame {
                        StreamFrame::FetchField(field) => match state.object(field).unwrap() {
                            Some(Fetch::Object(object)) => object,
                            other => panic!("unexpected {other:?}"),
                        },
                        other => panic!("unexpected {other:?}"),
                    })
                    .collect();
                prop_assert_eq!(decoded, objects, "{:?}", revision);
            }
        }
    }
}
