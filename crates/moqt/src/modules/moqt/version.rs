macro_rules! wire_codes {
    ($code:ident: $to_wire:ident, $from_wire:ident {
        $($first:ident $(| $alias:ident)* = $value:literal),+ $(,)?
    }) => {
        pub(crate) fn $to_wire(code: $code) -> u64 {
            match code {
                $($code::$first $(| $code::$alias)* => $value),+
            }
        }

        pub(crate) fn $from_wire(value: u64) -> $code {
            match value {
                $($value => $code::$first,)+
                _ => $code::InternalError,
            }
        }
    };
}

#[cfg(test)]
mod cross_draft_codec;
pub(crate) mod draft14;
pub(crate) mod draft18;
pub(crate) mod setup_uri;
pub(crate) mod track_subscriptions;
mod update_answer;

use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::{
    FilterKind, RangeFilterUpdate, RangeFilters,
};
use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
pub(crate) use update_answer::UpdateAnswer;

/// What one REQUEST_UPDATE holds before it takes its Request ID; `None` on
/// draft-14, which limits no updates.
pub(crate) struct UpdateCredit(Option<draft18::UpdateCredit>);

use crate::modules::moqt::data_plane::stream::fetch_data_sender::RangeStatus;
use crate::modules::moqt::version::draft18::Revision;
use std::{
    sync::{Arc, Weak, atomic::Ordering},
    time::Duration,
};

use bytes::BytesMut;

use tokio::sync::{mpsc::UnboundedSender, oneshot::error::RecvError};
use tracing::Span;

use crate::modules::moqt::control_plane::control_messages::messages::fetch::FetchParams;
use crate::modules::moqt::names::{FullTrackName, TrackName, TrackNamespace};

use crate::{
    RequestFailure, TrackProperties,
    modules::{
        executor::{self, JoinHandle, now},
        moqt::{
            control_plane::control_messages::messages::parameters::{
                group_order::GroupOrder, location::Location,
            },
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::{
                    fetch::Fetch, fetch_cancel::FetchCancel, fetch_ok::FetchOk, go_away::GoAway,
                    max_request_id::MaxRequestId, namespace_ok::NamespaceOk,
                    parameters::authorization_token::AuthorizationToken,
                    parameters::trace_context::TraceContext, publish::Publish,
                    publish_namespace::PublishNamespace,
                    publish_namespace_done::PublishNamespaceDone, publish_ok::PublishOk,
                    requests_blocked::RequestsBlocked, subscribe::Subscribe,
                    subscribe_namespace::SubscribeNamespace, subscribe_ok::SubscribeOk,
                    subscribe_update::SubscribeUpdate, unsubscribe::Unsubscribe,
                },
                enums::{RequestId, ResponseMessage},
                error_codes::{
                    DataStreamResetCode, PublishDoneCode, RequestErrorCode, RequestKind,
                },
                handler::publish_done_handler::PublishDoneHandler,
                namespace_interest::NamespaceInterest,
                redirect::Redirect,
            },
            data_plane::{
                object::{
                    canonical_object::{Object, SubgroupStart},
                    extension_headers::ExtensionHeaders,
                },
                stream::{
                    fetch_data_receiver::{self, FetchDataReceiver},
                    stream_data_receiver::{StreamDataReceiver, SubgroupPart},
                    stream_receiver::StreamReceiveError,
                    stream_sender::StreamSender,
                },
            },
            domains::{connection::Connection, elapsed_ms, session_context::SessionContext},
            runtime::dispatch::incoming_object::IncomingDatagram,
            version::{
                draft14::{
                    control_message_decoder::BiStreamReceiver,
                    control_message_receive_task::ControlMessageReceiveTask,
                },
                track_subscriptions::SubscriptionRequest,
            },
        },
        transport::{
            application_protocol::{ApplicationProtocols, NegotiatedProtocol},
            connect_target::ConnectTarget,
            transport_connection::{BoxedConnection, BoxedReceiveStream},
            transport_send_stream::TransportSendError,
        },
    },
};

const DRAFT14_ALPN: &str = "moq-00";

const DRAFT18_PROTOCOL: &str = "moqt-18";
const DRAFT23_PROTOCOL: &str = "moqt-23";

const IMPLEMENTATION: &str = "MOQ-WASM";

pub(super) const CONTROL_MESSAGE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

pub const DEFAULT_VERSIONS: &[Version] = &[Version::Draft18, Version::Draft14];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Version {
    /// draft-ietf-moq-transport-14.
    Draft14,
    /// draft-ietf-moq-transport-18.
    Draft18,
    /// draft-ietf-moq-transport-23.
    Draft23,
}

impl std::str::FromStr for Version {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        match name {
            "draft-14" => Ok(Self::Draft14),
            "draft-18" => Ok(Self::Draft18),
            "draft-23" => Ok(Self::Draft23),
            _ => anyhow::bail!(
                "unknown MoQT version {name:?}; expected draft-14, draft-18 or draft-23"
            ),
        }
    }
}

impl Version {
    /// The drafts `names` lists, in its order, or `DEFAULT_VERSIONS` without
    /// it. Fails on a name other than `draft-14`, `draft-18` and `draft-23`.
    pub fn offered(names: Option<&[String]>) -> anyhow::Result<Vec<Version>> {
        match names {
            Some(names) => names.iter().map(|name| name.parse()).collect(),
            None => Ok(DEFAULT_VERSIONS.to_vec()),
        }
    }
}

pub(crate) fn application_protocols(versions: &[Version]) -> anyhow::Result<ApplicationProtocols> {
    anyhow::ensure!(!versions.is_empty(), "no MoQT version to offer");
    Ok(ApplicationProtocols {
        quic_alpns: versions.iter().map(|version| version.alpn()).collect(),
        web_transport: versions
            .iter()
            .filter_map(|version| version.web_transport_protocol())
            .collect(),
    })
}

/// What a server accepting `versions` selects from. A WebTransport session
/// without a subprotocol is draft-14, so the subprotocols listed after
/// draft-14 are left out: the server's order decides there too.
pub(crate) fn server_application_protocols(
    versions: &[Version],
) -> anyhow::Result<ApplicationProtocols> {
    let mut protocols = application_protocols(versions)?;
    protocols.web_transport = versions
        .iter()
        .take_while(|version| **version != Version::Draft14)
        .filter_map(|version| version.web_transport_protocol())
        .collect();
    Ok(protocols)
}

impl Version {
    /// The request-stream revision, `None` for draft-14, which has one
    /// control stream.
    pub(crate) fn revision(self) -> Option<Revision> {
        match self {
            Self::Draft14 => None,
            Self::Draft18 => Some(Revision::Draft18),
            Self::Draft23 => Some(Revision::Draft23),
        }
    }

    fn alpn(self) -> &'static str {
        match self {
            Self::Draft14 => DRAFT14_ALPN,
            Self::Draft18 => DRAFT18_PROTOCOL,
            Self::Draft23 => DRAFT23_PROTOCOL,
        }
    }

    fn web_transport_protocol(self) -> Option<&'static str> {
        match self {
            Self::Draft14 => None,
            Self::Draft18 => Some(DRAFT18_PROTOCOL),
            Self::Draft23 => Some(DRAFT23_PROTOCOL),
        }
    }

    pub(crate) fn termination_code(self, code: TerminationErrorCode) -> u32 {
        match code {
            TerminationErrorCode::NoError => 0x0,
            TerminationErrorCode::InternalError => 0x1,
            TerminationErrorCode::TooManyRequests => match self {
                Self::Draft14 => 0x7,
                Self::Draft18 | Self::Draft23 => 0x1,
            },
            TerminationErrorCode::Unauthorized => 0x2,
            TerminationErrorCode::ProtocolViolation => 0x3,
            TerminationErrorCode::InvalidRequestId => 0x4,
            TerminationErrorCode::DuplicateTrackAlias => 0x5,
            TerminationErrorCode::KeyValueFormattingError => 0x6,
            TerminationErrorCode::InvalidPath => 0x8,
            TerminationErrorCode::MalformedPath => 0x9,
            TerminationErrorCode::GoawayTimeout => 0x10,
            TerminationErrorCode::ControlMessageTimeout => 0x11,
            TerminationErrorCode::DataStreamTimeout => 0x12,
            TerminationErrorCode::AuthTokenCacheOverflow => 0x13,
            TerminationErrorCode::DuplicateAuthTokenAlias => 0x14,
            TerminationErrorCode::VersionNegotiationFailed => 0x15,
            TerminationErrorCode::MalformedAuthToken => 0x16,
            TerminationErrorCode::UnknownAuthTokenAlias => 0x17,
            TerminationErrorCode::ExpiredAuthToken => 0x18,
            TerminationErrorCode::InvalidAuthority => 0x19,
            TerminationErrorCode::MalformedAuthority => 0x1A,
        }
    }

    pub(crate) fn mixes_forwarding_preferences(self) -> bool {
        match self {
            Self::Draft14 => false,
            Self::Draft18 | Self::Draft23 => true,
        }
    }

    pub(crate) fn compares_duplicate_status(self) -> bool {
        match self {
            Self::Draft14 => true,
            Self::Draft18 | Self::Draft23 => false,
        }
    }

    pub(crate) fn has_malformed_immutable_properties(self, properties: &ExtensionHeaders) -> bool {
        match self {
            Self::Draft14 => draft14::objects::has_malformed_immutable_extensions(properties),
            Self::Draft18 | Self::Draft23 => {
                draft18::messages::has_malformed_immutable_properties(&properties.key_value_pairs)
            }
        }
    }

    pub(crate) fn fetch_carries_forwarding_preference(self) -> bool {
        match self {
            Self::Draft14 => false,
            Self::Draft18 | Self::Draft23 => true,
        }
    }

    pub(crate) fn understands(self, properties: &TrackProperties) -> bool {
        match self {
            Self::Draft14 => !draft18::messages::has_mandatory_track_property(self, properties),
            Self::Draft18 | Self::Draft23 => true,
        }
    }

    pub(crate) fn data_stream_reset_code(self, code: DataStreamResetCode) -> u64 {
        match self.revision() {
            None => draft14::error_codes::data_stream_reset_code_to_wire(code),
            Some(revision) => draft18::error_codes::stream_reset_code_to_wire(revision, code),
        }
    }

    pub(crate) fn data_stream_reset_code_from_wire(self, value: u64) -> DataStreamResetCode {
        match self.revision() {
            None => draft14::error_codes::data_stream_reset_code_from_wire(value),
            Some(revision) => draft18::error_codes::stream_reset_code_from_wire(revision, value),
        }
    }

    fn negotiated(protocol: &NegotiatedProtocol, accepted: &[Self]) -> anyhow::Result<Self> {
        let version = match protocol {
            NegotiatedProtocol::Quic { alpn } if alpn == DRAFT14_ALPN => Self::Draft14,
            NegotiatedProtocol::WebTransport { protocol: None } => Self::Draft14,
            NegotiatedProtocol::WebSocket { alpn: None } => Self::Draft14,
            NegotiatedProtocol::WebSocket { alpn: Some(alpn) } if alpn == DRAFT14_ALPN => {
                Self::Draft14
            }
            NegotiatedProtocol::Quic { alpn } if alpn == DRAFT18_PROTOCOL => Self::Draft18,
            NegotiatedProtocol::WebSocket { alpn: Some(alpn) } if alpn == DRAFT18_PROTOCOL => {
                Self::Draft18
            }
            NegotiatedProtocol::WebTransport {
                protocol: Some(protocol),
            } if protocol == DRAFT18_PROTOCOL => Self::Draft18,
            NegotiatedProtocol::Quic { alpn } if alpn == DRAFT23_PROTOCOL => Self::Draft23,
            NegotiatedProtocol::WebSocket { alpn: Some(alpn) } if alpn == DRAFT23_PROTOCOL => {
                Self::Draft23
            }
            NegotiatedProtocol::WebTransport {
                protocol: Some(protocol),
            } if protocol == DRAFT23_PROTOCOL => Self::Draft23,
            other => anyhow::bail!("no supported MoQT version negotiated: {other:?}"),
        };
        anyhow::ensure!(
            accepted.contains(&version),
            "{protocol:?} selects {version:?}, which this endpoint does not accept"
        );
        Ok(version)
    }

    pub(crate) fn encode_fetch_header(self, request_id: RequestId) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14 => draft14::objects::encode_fetch_header(request_id),
            Self::Draft18 | Self::Draft23 => Ok(draft18::objects::encode_fetch_header(request_id)),
        }
    }

    pub(crate) fn encode_datagram(
        self,
        track_alias: u64,
        object: &Object,
    ) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14 => draft14::objects::encode_datagram(track_alias, object),
            Self::Draft18 | Self::Draft23 => draft18::objects::encode_datagram(track_alias, object),
        }
    }

    pub(crate) fn decode_datagram(
        self,
        data: &mut BytesMut,
    ) -> anyhow::Result<Option<(u64, IncomingDatagram)>> {
        match self.revision() {
            None => draft14::objects::decode_datagram(data).map(|(track_alias, object)| {
                Some((track_alias, IncomingDatagram::new(object, Self::Draft14)))
            }),
            Some(revision) => Ok(draft18::objects::decode_datagram(revision, data)?),
        }
    }

    /// A draft-18 or draft-23 stream closes `connection` when it breaks a
    /// MUST, here or while its Objects are read.
    pub(crate) async fn accept_uni_stream(
        self,
        stream: BoxedReceiveStream,
        connection: Weak<Connection>,
    ) -> Result<Option<IncomingStream>, StreamReceiveError> {
        match self.revision() {
            None => draft14::objects::accept_uni_stream(stream).await,
            Some(revision) => {
                draft18::objects::accept_uni_stream(revision, stream, connection).await
            }
        }
    }
}

pub(crate) async fn await_answer<T>(
    receiver: impl Future<Output = Result<Option<T>, RecvError>>,
) -> Result<T, RequestFailure> {
    match executor::timeout(CONTROL_MESSAGE_RESPONSE_TIMEOUT, receiver).await {
        Ok(Ok(Some(answer))) => Ok(answer),
        Ok(Ok(None)) => Err(RequestFailure::Withdrawn),
        Ok(Err(_)) => Err(RequestFailure::SessionClosed(None)),
        Err(_) => Err(RequestFailure::Timeout),
    }
}

pub(crate) enum IncomingStream {
    Subgroup(StreamDataReceiver),
    Fetch(FetchDataReceiver),
}

#[derive(Debug)]
pub(crate) enum SubgroupReader {
    Draft14(draft14::objects::SubgroupReader),
    Draft18(draft18::objects::SubgroupReader),
}

impl SubgroupReader {
    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(reader) => reader.revision().version(),
        }
    }

    pub(crate) fn start(&self) -> Option<SubgroupStart> {
        match self {
            Self::Draft14(reader) => reader.start(),
            Self::Draft18(reader) => reader.start(),
        }
    }

    pub(crate) fn group_id(&self) -> u64 {
        match self {
            Self::Draft14(reader) => reader.group_id(),
            Self::Draft18(reader) => reader.group_id(),
        }
    }

    pub(crate) fn inherit_priority(&mut self, default_publisher_priority: u8) {
        match self {
            Self::Draft14(_) => {}
            Self::Draft18(reader) => reader.inherit_priority(default_publisher_priority),
        }
    }

    pub(crate) async fn next_part(&mut self) -> Result<Option<SubgroupPart>, StreamReceiveError> {
        match self {
            Self::Draft14(reader) => reader.next_part().await,
            Self::Draft18(reader) => reader.next_part().await,
        }
    }
}

#[derive(Debug)]
pub(crate) enum FetchReader {
    Draft14(draft14::objects::FetchReader),
    Draft18(draft18::objects::FetchReader),
}

impl FetchReader {
    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(reader) => reader.revision().version(),
        }
    }

    pub(crate) fn stop(&mut self, error_code: u64) {
        match self {
            Self::Draft14(reader) => reader.stop(error_code),
            Self::Draft18(reader) => reader.stop(error_code),
        }
    }

    pub(crate) fn set_group_order(&mut self, group_order: GroupOrder) {
        match self {
            Self::Draft14(_) => {}
            Self::Draft18(reader) => reader.set_group_order(group_order),
        }
    }

    pub(crate) async fn next(&mut self) -> Result<fetch_data_receiver::Fetch, StreamReceiveError> {
        match self {
            Self::Draft14(reader) => Ok(reader.next_object().await?.map_or(
                fetch_data_receiver::Fetch::End,
                fetch_data_receiver::Fetch::Object,
            )),
            Self::Draft18(reader) => reader.next().await,
        }
    }
}

pub(crate) enum SubgroupEncoder {
    Draft14(draft14::objects::SubgroupEncoder),
    Draft18(draft18::objects::SubgroupEncoder),
}

impl SubgroupEncoder {
    pub(crate) fn new(version: Version, track_alias: u64) -> Self {
        match version {
            Version::Draft14 => Self::Draft14(draft14::objects::SubgroupEncoder::new(track_alias)),
            Version::Draft18 => Self::Draft18(draft18::objects::SubgroupEncoder::new(
                Revision::Draft18,
                track_alias,
            )),
            Version::Draft23 => Self::Draft18(draft18::objects::SubgroupEncoder::new(
                Revision::Draft23,
                track_alias,
            )),
        }
    }

    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(encoder) => encoder.revision().version(),
        }
    }

    pub(crate) fn header(&mut self, start: SubgroupStart) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14(encoder) => encoder.header(start),
            Self::Draft18(encoder) => Ok(encoder.header(start)),
        }
    }

    pub(crate) fn object(&mut self, object: &Object) -> anyhow::Result<BytesMut> {
        let mut bytes = self.object_head(object, object.payload.len())?;
        bytes.extend_from_slice(&object.payload);
        Ok(bytes)
    }

    pub(crate) fn object_head(
        &mut self,
        object: &Object,
        payload_len: usize,
    ) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14(encoder) => encoder.object_head(object, payload_len),
            Self::Draft18(encoder) => encoder.object_head(object, payload_len),
        }
    }
}

fn object_id_delta(prev_object_id: Option<u64>, object_id: u64) -> anyhow::Result<u64> {
    match prev_object_id {
        None => Some(object_id),
        Some(prev) => prev
            .checked_add(1)
            .and_then(|next| object_id.checked_sub(next)),
    }
    .ok_or_else(|| {
        anyhow::anyhow!(
            "object {object_id} does not follow object {prev_object_id:?} in its subgroup"
        )
    })
}

pub(crate) enum FetchEncoder {
    Draft14,
    Draft18(draft18::objects::FetchEncoder),
}

impl FetchEncoder {
    pub(crate) fn new(version: Version) -> Self {
        match version {
            Version::Draft14 => Self::Draft14,
            Version::Draft18 => {
                Self::Draft18(draft18::objects::FetchEncoder::new(Revision::Draft18))
            }
            Version::Draft23 => {
                Self::Draft18(draft18::objects::FetchEncoder::new(Revision::Draft23))
            }
        }
    }

    pub(crate) fn object(&mut self, object: &Object) -> anyhow::Result<Option<BytesMut>> {
        match self {
            Self::Draft14 => draft14::objects::encode_fetch_object(object).map(Some),
            Self::Draft18(encoder) => encoder.object(object),
        }
    }

    pub(crate) fn omit_object(&mut self) {
        match self {
            Self::Draft14 => {}
            Self::Draft18(encoder) => encoder.omit_object(),
        }
    }

    pub(crate) fn gap(&mut self, ranges: &[(Location, RangeStatus)]) -> Option<BytesMut> {
        match self {
            Self::Draft14 => None,
            Self::Draft18(encoder) => encoder.gap(ranges),
        }
    }
}

pub(crate) enum OutgoingRequest {
    Subscribe(Subscribe),
    TrackStatus(Subscribe),
    Fetch(Fetch),
    Publish(Publish),
    PublishNamespace(PublishNamespace),
    SubscribedNamespace(PublishNamespace),
    SubscribeNamespace(SubscribeNamespace),
    SubscribeTracks(SubscribeNamespace, SubscribeTracksOption),
}

impl OutgoingRequest {
    fn subscription(&self) -> Option<(SubscriptionRequest, FullTrackName)> {
        match self {
            Self::Subscribe(subscribe) => {
                Some((SubscriptionRequest::Subscribe, subscribe.full_track_name()))
            }
            Self::Publish(publish) => {
                Some((SubscriptionRequest::Publish, publish.full_track_name()))
            }
            Self::TrackStatus(_)
            | Self::Fetch(_)
            | Self::PublishNamespace(_)
            | Self::SubscribedNamespace(_)
            | Self::SubscribeNamespace(_)
            | Self::SubscribeTracks(..) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RequestSummary {
    kind: RequestKind,
    request_id: RequestId,
    track_namespace: Option<String>,
    track_name: Option<String>,
}

// Calls spell `info!(..)` so that check-repo-rules.py finds each message and field.
macro_rules! log_request {
    ($this:ident, info!($($args:tt)*)) => {
        tracing::info!(
            request_id = $this.request_id,
            track_namespace = $this.track_namespace.as_deref(),
            track_name = $this.track_name.as_deref(),
            $($args)*
        )
    };
}

impl RequestSummary {
    pub(crate) fn new(
        kind: RequestKind,
        request_id: RequestId,
        track_namespace: Option<&TrackNamespace>,
        track_name: Option<&TrackName>,
    ) -> Self {
        Self {
            kind,
            request_id,
            track_namespace: track_namespace.map(ToString::to_string),
            track_name: track_name.map(ToString::to_string),
        }
    }

    fn of(request: &OutgoingRequest) -> Self {
        match request {
            OutgoingRequest::Subscribe(subscribe) => Self::new(
                RequestKind::Subscribe,
                subscribe.request_id,
                Some(&subscribe.track_namespace),
                Some(&subscribe.track_name),
            ),
            OutgoingRequest::TrackStatus(track_status) => Self::new(
                RequestKind::TrackStatus,
                track_status.request_id,
                Some(&track_status.track_namespace),
                Some(&track_status.track_name),
            ),
            OutgoingRequest::Fetch(fetch) => Self::of_fetch(fetch),
            OutgoingRequest::Publish(publish) => Self::new(
                RequestKind::Publish,
                publish.request_id,
                Some(&publish.track_namespace_tuple),
                Some(&publish.track_name),
            ),
            OutgoingRequest::PublishNamespace(publish_namespace)
            | OutgoingRequest::SubscribedNamespace(publish_namespace) => Self::new(
                RequestKind::PublishNamespace,
                publish_namespace.request_id,
                Some(&publish_namespace.track_namespace),
                None,
            ),
            OutgoingRequest::SubscribeNamespace(subscribe_namespace)
            | OutgoingRequest::SubscribeTracks(subscribe_namespace, _) => Self::new(
                RequestKind::SubscribeNamespace,
                subscribe_namespace.request_id,
                Some(&subscribe_namespace.track_namespace_prefix),
                None,
            ),
        }
    }

    pub(crate) fn of_fetch(fetch: &Fetch) -> Self {
        match &fetch.fetch_params {
            FetchParams::Standalone {
                track_namespace,
                track_name,
                ..
            } => Self::new(
                RequestKind::Fetch,
                fetch.request_id,
                Some(track_namespace),
                Some(track_name),
            ),
            FetchParams::RelativeJoining { .. } | FetchParams::AbsoluteJoining { .. } => {
                Self::new(RequestKind::Fetch, fetch.request_id, None, None)
            }
        }
    }

    pub(crate) fn kind(&self) -> RequestKind {
        self.kind
    }

    pub(crate) fn request_id(&self) -> RequestId {
        self.request_id
    }

    fn log_sent(&self) {
        match self.kind {
            RequestKind::Subscribe => log_request!(self, info!("SUBSCRIBE sent")),
            RequestKind::TrackStatus => log_request!(self, info!("TRACK_STATUS sent")),
            RequestKind::Fetch => log_request!(self, info!("FETCH sent")),
            RequestKind::Publish => log_request!(self, info!("PUBLISH sent")),
            RequestKind::PublishNamespace => log_request!(self, info!("PUBLISH_NAMESPACE sent")),
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id = self.request_id,
                track_namespace_prefix = self.track_namespace.as_deref(),
                "SUBSCRIBE_NAMESPACE sent"
            ),
        }
    }

    fn log_timed_out(&self, duration_ms: u64) {
        match self.kind {
            RequestKind::Subscribe => log_request!(self, info!(duration_ms, "SUBSCRIBE timed out")),
            RequestKind::TrackStatus => {
                log_request!(self, info!(duration_ms, "TRACK_STATUS timed out"))
            }
            RequestKind::Fetch => log_request!(self, info!(duration_ms, "FETCH timed out")),
            RequestKind::Publish => log_request!(self, info!(duration_ms, "PUBLISH timed out")),
            RequestKind::PublishNamespace => {
                log_request!(self, info!(duration_ms, "PUBLISH_NAMESPACE timed out"))
            }
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id = self.request_id,
                track_namespace_prefix = self.track_namespace.as_deref(),
                duration_ms,
                "SUBSCRIBE_NAMESPACE timed out"
            ),
        }
    }

    pub(crate) fn log_ok_sent(&self) {
        match self.kind {
            RequestKind::Subscribe => log_request!(self, info!("SUBSCRIBE_OK sent")),
            RequestKind::TrackStatus => log_request!(self, info!("TRACK_STATUS_OK sent")),
            RequestKind::Fetch => log_request!(self, info!("FETCH_OK sent")),
            RequestKind::Publish => log_request!(self, info!("PUBLISH_OK sent")),
            RequestKind::PublishNamespace => log_request!(self, info!("PUBLISH_NAMESPACE_OK sent")),
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id = self.request_id,
                track_namespace_prefix = self.track_namespace.as_deref(),
                "SUBSCRIBE_NAMESPACE_OK sent"
            ),
        }
    }

    pub(crate) fn log_error_sent(&self, error_code: RequestErrorCode, reason_phrase: &str) {
        match self.kind {
            RequestKind::Subscribe => log_request!(
                self,
                info!(?error_code, error_reason = %reason_phrase, "SUBSCRIBE_ERROR sent")
            ),
            RequestKind::TrackStatus => log_request!(
                self,
                info!(?error_code, error_reason = %reason_phrase, "TRACK_STATUS_ERROR sent")
            ),
            RequestKind::Fetch => {
                log_request!(
                    self,
                    info!(?error_code, error_reason = %reason_phrase, "FETCH_ERROR sent")
                )
            }
            RequestKind::Publish => log_request!(
                self,
                info!(?error_code, error_reason = %reason_phrase, "PUBLISH_ERROR sent")
            ),
            RequestKind::PublishNamespace => log_request!(
                self,
                info!(?error_code, error_reason = %reason_phrase, "PUBLISH_NAMESPACE_ERROR sent")
            ),
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id = self.request_id,
                track_namespace_prefix = self.track_namespace.as_deref(),
                ?error_code,
                error_reason = %reason_phrase,
                "SUBSCRIBE_NAMESPACE_ERROR sent"
            ),
        }
    }
}

pub(crate) enum OutgoingResponse {
    SubscribeOk(SubscribeOk),
    TrackStatusOk(SubscribeOk),
    PublishOk(PublishOk),
    /// With the Largest Object draft-23 names in it.
    FetchOk(FetchOk, Option<Location>),
    PublishNamespaceOk(NamespaceOk),
    SubscribeNamespaceOk(NamespaceOk),
    Error {
        kind: RequestKind,
        request_id: RequestId,
        code: RequestErrorCode,
        reason_phrase: String,
        /// Set only with a REDIRECT `code`; draft-14 has no REDIRECT and
        /// sends INTERNAL_ERROR without it.
        redirect: Option<Redirect>,
    },
}

pub(crate) enum Notification {
    Unsubscribe(Unsubscribe),
    PublishDone {
        request_id: RequestId,
        code: PublishDoneCode,
        stream_count: u64,
        reason: String,
    },
    FetchCancel(FetchCancel),
    PublishNamespaceDone(PublishNamespaceDone),
    PublishNamespaceCancel {
        namespace: TrackNamespace,
        code: RequestErrorCode,
        reason: String,
    },
    GoAway(GoAway),
    MaxRequestId(MaxRequestId),
    RequestsBlocked(RequestsBlocked),
}

pub(crate) struct RequestIdReservation<'a>(tokio::sync::MappedMutexGuard<'a, RequestId>);

impl RequestIdReservation<'_> {
    pub(crate) fn request_id(&self) -> RequestId {
        *self.0
    }
}

/// What a FETCH response stream answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseOwner {
    Fetch,
    /// A fill fetch stream, which ends and is cancelled apart from the
    /// subscription that asked for it (draft-23 §3.4.1).
    Fill,
    /// The request is no longer open.
    Gone,
}

pub(crate) enum ControlChannel {
    Draft14(Box<draft14::ControlChannel>),
    Draft18(Box<draft18::ControlChannel>),
}

impl ControlChannel {
    /// draft-23 has no Joining FETCH: a subscription is joined with a
    /// Standalone FETCH once SUBSCRIBE_OK has told the Largest Object.
    pub(crate) fn has_joining_fetch(&self) -> bool {
        self.version() != Version::Draft23
    }

    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(channel) => channel.revision().version(),
        }
    }

    pub(crate) fn peer_reads_trace_context(&self) -> bool {
        match self {
            Self::Draft14(channel) => channel.peer_reads_trace_context,
            Self::Draft18(channel) => channel.peer_reads_trace_context,
        }
    }

    fn peer_max_filter_ranges(&self) -> u64 {
        match self {
            Self::Draft14(_) => 0,
            Self::Draft18(channel) => channel.peer_max_filter_ranges(),
        }
    }

    /// Whether a SUBSCRIBE or FETCH with `filters` can be sent to the peer.
    fn check_range_filters(&self, filters: &RangeFilters) -> Result<(), RequestFailure> {
        if filters.is_empty() {
            return Ok(());
        }
        if filters
            .iter()
            .any(|filter| filter.target().kind() == FilterKind::TrackProperty)
        {
            return Err(RequestFailure::TrackPropertyFilterNotAllowed);
        }
        self.check_filter_ranges(filters.range_count())
    }

    /// Whether the peer allows a subscription or FETCH `requested` ranges of
    /// Range Filters. It allows no filter parameter at all when it declared
    /// no MAX_FILTER_RANGES, which no draft but draft-23 does.
    pub(crate) fn check_filter_ranges(&self, requested: usize) -> Result<(), RequestFailure> {
        let requested = requested as u64;
        let peer_limit = self.peer_max_filter_ranges();
        if peer_limit == 0 || requested > peer_limit {
            return Err(RequestFailure::RangeFiltersUnsupported {
                requested,
                peer_limit,
            });
        }
        Ok(())
    }

    pub(crate) async fn send_range_filter_update(
        &self,
        UpdateCredit(credit): UpdateCredit,
        reservation: RequestIdReservation<'_>,
        update: &RangeFilterUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        match self {
            Self::Draft14(_) => unreachable!("draft-14 peers allow no Range Filter"),
            Self::Draft18(channel) => {
                let credit = credit.expect("admit_update gives draft-18 its credit");
                channel
                    .send_range_filter_update(credit, reservation, update)
                    .await
            }
        }
    }

    pub(crate) fn wrote_request_id(&self, request_id: RequestId) -> bool {
        let written_request_id_end = match self {
            Self::Draft14(channel) => &channel.written_request_id_end,
            Self::Draft18(channel) => &channel.written_request_id_end,
        };
        let end = written_request_id_end.load(Ordering::Relaxed);
        request_id % 2 == end % 2 && request_id < end
    }

    pub(crate) fn fetch_request_end(
        connection: &Arc<Connection>,
        request_id: RequestId,
    ) -> Option<draft18::sent_requests::FetchRequestEnd> {
        match connection.control {
            Self::Draft14(_) => None,
            Self::Draft18(_) => Some(draft18::sent_requests::FetchRequestEnd::new(
                Arc::downgrade(connection),
                request_id,
            )),
        }
    }

    pub(crate) fn attach_fetch_response(
        &self,
        request_id: RequestId,
        response: &Arc<StreamSender>,
    ) -> ResponseOwner {
        match self {
            Self::Draft14(_) => ResponseOwner::Fetch,
            Self::Draft18(channel) => channel.attach_fetch_response(request_id, response),
        }
    }

    pub(crate) fn release_fill(&self, request_id: RequestId) {
        match self {
            Self::Draft14(_) => {}
            Self::Draft18(channel) => channel.release_fill(request_id),
        }
    }

    pub(crate) async fn fetch_response_stopped(
        &self,
        connection: &Arc<Connection>,
        request_id: RequestId,
    ) {
        match self {
            Self::Draft14(_) => {}
            Self::Draft18(_) => {
                draft18::ControlChannel::fetch_response_stopped(connection, request_id).await;
            }
        }
    }

    pub(crate) async fn fetch_response_ended(
        &self,
        request_id: RequestId,
    ) -> Result<(), TransportSendError> {
        match self {
            Self::Draft14(_) => Ok(()),
            Self::Draft18(channel) => channel.fetch_response_ended(request_id).await,
        }
    }

    pub(crate) fn default_publisher_priority(&self, request_id: RequestId) -> u8 {
        match self {
            Self::Draft14(_) => draft18::messages::DEFAULT_PUBLISHER_PRIORITY,
            Self::Draft18(channel) => channel.default_publisher_priority(request_id),
        }
    }

    pub(crate) fn namespace_requests(&self, interest: NamespaceInterest) -> Vec<NamespaceInterest> {
        match (self, interest) {
            (Self::Draft18(_), NamespaceInterest::NamespacesAndTracks) => {
                vec![NamespaceInterest::Namespaces, NamespaceInterest::Tracks]
            }
            (Self::Draft18(_), NamespaceInterest::Namespaces | NamespaceInterest::Tracks)
            | (Self::Draft14(_), _) => vec![interest],
        }
    }

    pub(crate) fn reserve_sent_track(
        &self,
        logical_id: RequestId,
        request: SubscriptionRequest,
        track: FullTrackName,
    ) {
        match self {
            Self::Draft14(channel) => channel.reserve_sent_track(logical_id, request, track),
            Self::Draft18(channel) => channel.reserve_sent_track(logical_id, request, track),
        }
    }

    pub(crate) fn release_sent_track(&self, logical_id: RequestId) {
        match self {
            Self::Draft14(channel) => channel.release_sent_track(logical_id),
            Self::Draft18(channel) => channel.release_sent_track(logical_id),
        }
    }

    pub(crate) async fn reserve_request_id(
        &self,
    ) -> Result<RequestIdReservation<'_>, RequestFailure> {
        match self {
            Self::Draft14(channel) => channel.reserve_request_id().await,
            Self::Draft18(channel) => Ok(channel.reserve_request_id().await),
        }
    }

    #[cfg(test)]
    pub(crate) fn awaits_draft14_response(&self, request_id: RequestId) -> bool {
        match self {
            Self::Draft14(channel) => channel.awaits_response(request_id),
            Self::Draft18(_) => panic!("only a draft-14 test asks"),
        }
    }

    #[cfg(test)]
    pub(crate) fn forget_track_subscriptions(&self) {
        match self {
            Self::Draft14(channel) => channel.forget_track_subscriptions(),
            Self::Draft18(channel) => channel.forget_track_subscriptions(),
        }
    }

    #[cfg(test)]
    pub(crate) async fn hold_draft14_send_stream(
        &self,
    ) -> tokio::sync::MutexGuard<'_, crate::modules::transport::transport_connection::BoxedSendStream>
    {
        match self {
            Self::Draft14(channel) => channel.hold_send_stream().await,
            Self::Draft18(_) => panic!("only a draft-14 test asks"),
        }
    }

    #[cfg(test)]
    pub(crate) async fn take_request_id(&self) -> RequestId {
        let RequestIdReservation(mut next_request_id) = self
            .reserve_request_id()
            .await
            .expect("a test's peer allows its requests");
        let request_id = *next_request_id;
        *next_request_id += 2;
        request_id
    }

    pub(crate) async fn send_request(
        &self,
        connection: &Arc<Connection>,
        reservation: RequestIdReservation<'_>,
        request: OutgoingRequest,
    ) -> Result<PendingResponse, RequestFailure> {
        match &request {
            OutgoingRequest::Subscribe(subscribe) => {
                self.check_range_filters(&subscribe.range_filters)?
            }
            OutgoingRequest::Fetch(fetch) => self.check_range_filters(&fetch.range_filters)?,
            // The one request that takes a Track Property filter.
            OutgoingRequest::SubscribeTracks(_, option) if !option.range_filters.is_empty() => {
                self.check_filter_ranges(option.range_filters.range_count())?
            }
            _ => {}
        }
        let sent = RequestSummary::of(&request);
        let draft = match self {
            Self::Draft14(channel) => DraftPendingResponse::Draft14(
                channel
                    .send_request(connection, reservation, request)
                    .await?,
            ),
            Self::Draft18(channel) => DraftPendingResponse::Draft18(
                channel
                    .send_request(connection, reservation, request)
                    .await?,
            ),
        };
        sent.log_sent();
        Ok(PendingResponse {
            draft,
            sent,
            sent_at: now(),
            connection: Arc::downgrade(connection),
        })
    }

    /// Waits until the peer takes another REQUEST_UPDATE of
    /// `subscription_request_id`. Call it before `reserve_request_id`.
    pub(crate) async fn admit_update(
        &self,
        subscription_request_id: u64,
    ) -> Result<UpdateCredit, TransportSendError> {
        match self {
            Self::Draft14(_) => Ok(UpdateCredit(None)),
            Self::Draft18(channel) => Ok(UpdateCredit(Some(
                channel.admit_update(subscription_request_id).await?,
            ))),
        }
    }

    pub(crate) async fn send_subscribe_update(
        &self,
        UpdateCredit(credit): UpdateCredit,
        reservation: RequestIdReservation<'_>,
        subscribe_update: SubscribeUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        match self {
            Self::Draft14(channel) => {
                channel
                    .send_subscribe_update(reservation, subscribe_update)
                    .await?;
                Ok(UpdateAnswer(None))
            }
            Self::Draft18(channel) => {
                let credit = credit.expect("admit_update gives draft-18 its credit");
                channel
                    .send_subscribe_update(credit, reservation, subscribe_update)
                    .await
            }
        }
    }

    pub(crate) async fn send_new_group_request(
        &self,
        UpdateCredit(credit): UpdateCredit,
        reservation: RequestIdReservation<'_>,
        new_group_request: u64,
    ) -> Result<bool, TransportSendError> {
        match self {
            Self::Draft14(_) => Ok(false),
            Self::Draft18(channel) => {
                let credit = credit.expect("admit_update gives draft-18 its credit");
                channel
                    .send_new_group_request(credit, reservation, new_group_request)
                    .await?;
                Ok(true)
            }
        }
    }

    pub(crate) async fn respond(
        &self,
        response: OutgoingResponse,
    ) -> Result<(), TransportSendError> {
        match self {
            Self::Draft14(channel) => channel.respond(response).await,
            Self::Draft18(channel) => channel.respond(response).await,
        }
    }

    pub(crate) async fn notify(
        &self,
        notification: Notification,
    ) -> Result<(), TransportSendError> {
        match self {
            Self::Draft14(channel) => channel.notify(notification).await,
            Self::Draft18(channel) => channel.notify(notification).await,
        }
    }

    pub(crate) async fn notify_end(
        &self,
        notification: Notification,
    ) -> Result<(), TransportSendError> {
        match self.notify(notification).await {
            Err(TransportSendError::ConnectionLost { .. }) => Ok(()),
            result => result,
        }
    }

    /// Writes the UNSUBSCRIBE_NAMESPACE without waiting for the peer's side
    /// of it.
    pub(crate) async fn unsubscribe_namespace(
        &self,
        track_namespace_prefix: TrackNamespace,
        interest: NamespaceInterest,
    ) -> Result<PendingUnsubscribeNamespace, TransportSendError> {
        match self {
            Self::Draft14(channel) => channel
                .unsubscribe_namespace(track_namespace_prefix)
                .await
                .map(|()| PendingUnsubscribeNamespace::Draft14),
            Self::Draft18(channel) => channel
                .unsubscribe_namespace(track_namespace_prefix, interest)
                .await
                .map(PendingUnsubscribeNamespace::Draft18),
        }
    }
}

/// A written UNSUBSCRIBE_NAMESPACE. On draft-18 the peer still ends the
/// request streams it reset.
pub(crate) enum PendingUnsubscribeNamespace {
    Draft14,
    Draft18(draft18::PendingUnsubscribeNamespace),
}

impl PendingUnsubscribeNamespace {
    /// The Request IDs of the PUBLISH_NAMESPACEs the withdrawal ended: on
    /// draft-18 those the subscription still announced, once the peer ended
    /// its streams or `CONTROL_MESSAGE_RESPONSE_TIMEOUT` passed; on draft-14
    /// none.
    pub(crate) async fn ended(self) -> Vec<RequestId> {
        match self {
            Self::Draft14 => Vec::new(),
            Self::Draft18(pending) => pending.ended().await,
        }
    }
}

pub(crate) enum ControlReceiver {
    Draft14(BiStreamReceiver),
    Draft18(draft18::setup::PeerStreams),
}

impl ControlReceiver {
    /// Starts reading the control stream, and hands back the Object streams
    /// accepted during setup, which the uni stream task has to read.
    pub(crate) fn spawn(
        self,
        session: Weak<SessionContext>,
        connection: Weak<Connection>,
        publish_done_sender: UnboundedSender<PublishDoneHandler>,
        span: Span,
    ) -> (JoinHandle, Vec<BoxedReceiveStream>) {
        match self {
            Self::Draft14(receive_stream) => {
                let task = ControlMessageReceiveTask::run(
                    receive_stream,
                    session,
                    connection,
                    publish_done_sender,
                    span,
                );
                (task, Vec::new())
            }
            Self::Draft18(streams) => {
                let task = draft18::request_streams::run_control_receiver(
                    streams.control,
                    session,
                    connection,
                    publish_done_sender,
                    span,
                );
                (task, streams.early_streams)
            }
        }
    }
}

pub(crate) fn negotiated_version(
    transport_connection: &BoxedConnection,
    accepted: &[Version],
) -> anyhow::Result<Version> {
    let protocol = transport_connection.negotiated_protocol();
    let version = Version::negotiated(&protocol, accepted)?;
    tracing::debug!(?protocol, ?version, "MoQT version negotiated");
    Ok(version)
}

pub(crate) async fn connect(
    transport_connection: &BoxedConnection,
    offered: &[Version],
    authorization_token: Option<&str>,
    target: &ConnectTarget,
    max_filter_ranges: u64,
) -> anyhow::Result<(ControlChannel, ControlReceiver)> {
    match negotiated_version(transport_connection, offered)? {
        Version::Draft14 => {
            let (channel, receiver) =
                draft14::setup::connect(transport_connection, authorization_token, target).await?;
            Ok((
                ControlChannel::Draft14(Box::new(channel)),
                ControlReceiver::Draft14(receiver),
            ))
        }
        version @ (Version::Draft18 | Version::Draft23) => {
            let revision = version.revision().expect("a request-stream version");
            let (channel, receiver) = draft18::setup::connect(
                revision,
                transport_connection,
                authorization_token,
                target,
                max_filter_ranges,
            )
            .await?;
            Ok((
                ControlChannel::Draft18(Box::new(channel)),
                ControlReceiver::Draft18(receiver),
            ))
        }
    }
}

pub(crate) async fn accept(
    transport_connection: &BoxedConnection,
    accepted: &[Version],
) -> anyhow::Result<ServerHandshake> {
    match negotiated_version(transport_connection, accepted)? {
        Version::Draft14 => Ok(ServerHandshake::Draft14(Box::new(
            draft14::setup::accept(transport_connection).await?,
        ))),
        Version::Draft18 => Ok(ServerHandshake::Draft18(Box::new(
            draft18::setup::accept(Revision::Draft18, transport_connection).await?,
        ))),
        Version::Draft23 => Ok(ServerHandshake::Draft18(Box::new(
            draft18::setup::accept(Revision::Draft23, transport_connection).await?,
        ))),
    }
}

pub(crate) enum ServerHandshake {
    Draft14(Box<draft14::setup::ServerHandshake>),
    Draft18(Box<draft18::setup::ServerHandshake>),
}

impl ServerHandshake {
    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(handshake) => handshake.revision().version(),
        }
    }

    pub(crate) fn authorization_tokens(&self) -> &[AuthorizationToken] {
        match self {
            Self::Draft14(handshake) => {
                &handshake.client_setup.setup_parameters.authorization_token
            }
            Self::Draft18(handshake) => &handshake.client_setup.authorization_tokens,
        }
    }

    pub(crate) fn trace_context(&self) -> Option<&TraceContext> {
        match self {
            Self::Draft14(handshake) => {
                handshake.client_setup.setup_parameters.traceparent.as_ref()
            }
            Self::Draft18(handshake) => handshake.client_setup.traceparent.as_ref(),
        }
    }

    pub(crate) async fn accept(
        self,
        transport_connection: &BoxedConnection,
        max_filter_ranges: u64,
    ) -> anyhow::Result<(ControlChannel, ControlReceiver)> {
        match self {
            Self::Draft14(handshake) => {
                let (channel, receiver) = handshake.accept().await?;
                Ok((
                    ControlChannel::Draft14(Box::new(channel)),
                    ControlReceiver::Draft14(receiver),
                ))
            }
            Self::Draft18(handshake) => {
                let (channel, receiver) = handshake
                    .accept(transport_connection, max_filter_ranges)
                    .await?;
                Ok((
                    ControlChannel::Draft18(Box::new(channel)),
                    ControlReceiver::Draft18(receiver),
                ))
            }
        }
    }
}

#[must_use = "dropping this abandons the request"]
pub(crate) struct PendingResponse {
    draft: DraftPendingResponse,
    sent: RequestSummary,
    sent_at: Duration,
    connection: Weak<Connection>,
}

enum DraftPendingResponse {
    Draft14(draft14::PendingResponse),
    Draft18(draft18::sent_requests::PendingResponse),
}

impl PendingResponse {
    pub(crate) fn sent_at(&self) -> Duration {
        self.sent_at
    }

    /// Abandoning this request does not count towards the unanswered requests
    /// draft-14 closes the session over; the caller bounds their number.
    pub(crate) fn uncounted(mut self) -> Self {
        if let DraftPendingResponse::Draft14(pending) = self.draft {
            self.draft = DraftPendingResponse::Draft14(pending.uncounted());
        }
        self
    }

    pub(crate) async fn response(self) -> Result<ReceivedResponse, RequestFailure> {
        let mut result = match self.draft {
            DraftPendingResponse::Draft14(pending) => {
                pending.response().await.map(ReceivedResponse::Draft14)
            }
            DraftPendingResponse::Draft18(pending) => {
                pending.response().await.map(ReceivedResponse::Draft18)
            }
        };
        if let Err(RequestFailure::Timeout) = result {
            self.sent.log_timed_out(elapsed_ms(self.sent_at));
        }
        if let Err(RequestFailure::SessionClosed(None)) = result
            && let Some(connection) = self.connection.upgrade()
        {
            result = Err(connection.session_closed().await);
        }
        result
    }
}

#[must_use = "dropping this withdraws the request"]
pub(crate) enum ReceivedResponse {
    Draft14(draft14::ReceivedResponse),
    Draft18(draft18::sent_requests::ReceivedResponse),
}

impl ReceivedResponse {
    pub(crate) fn message(&self) -> &ResponseMessage {
        match self {
            Self::Draft14(response) => response.message(),
            Self::Draft18(response) => response.message(),
        }
    }

    pub(crate) fn accept(self) -> ResponseMessage {
        match self {
            Self::Draft14(response) => response.accept(),
            Self::Draft18(response) => response.accept(),
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::{Version, application_protocols};
    use crate::modules::{
        test_support::{DRAFTS, wire_noise},
        transport::application_protocol::NegotiatedProtocol,
    };

    const BOTH: &[Version] = &[Version::Draft14, Version::Draft18];

    #[test]
    fn a_datagram_of_any_bytes_does_not_panic_the_decoder() {
        for version in DRAFTS {
            for datagram_type in 0..=u8::MAX {
                for mut bytes in wire_noise() {
                    // Arrange
                    bytes.insert(0, datagram_type);

                    // Act / Assert
                    let _ = version.decode_datagram(&mut BytesMut::from(&bytes[..]));
                }
            }
        }
    }

    #[test]
    fn both_drafts_are_offered_in_the_order_given() {
        // Act
        let protocols = application_protocols(&[Version::Draft18, Version::Draft14]).unwrap();

        // Assert
        assert_eq!(protocols.quic_alpns, ["moqt-18", "moq-00"]);
        assert_eq!(protocols.web_transport, ["moqt-18"]);
    }

    #[test]
    fn a_draft_is_parsed_from_its_name() {
        // Act / Assert
        assert_eq!("draft-14".parse::<Version>().unwrap(), Version::Draft14);
        assert_eq!("draft-18".parse::<Version>().unwrap(), Version::Draft18);
        assert_eq!("draft-23".parse::<Version>().unwrap(), Version::Draft23);
        assert!("draft-99".parse::<Version>().is_err());
    }

    #[test]
    fn the_default_is_offered_without_names() {
        // Act / Assert
        assert_eq!(Version::offered(None).unwrap(), super::DEFAULT_VERSIONS);
        assert_eq!(
            Version::offered(Some(&["draft-18".to_string(), "draft-14".to_string()])).unwrap(),
            [Version::Draft18, Version::Draft14]
        );
    }

    #[test]
    fn offering_no_version_fails() {
        // Act / Assert
        assert!(application_protocols(&[]).is_err());
    }

    #[test]
    fn the_draft14_alpn_selects_draft14() {
        // Act
        let version = Version::negotiated(
            &NegotiatedProtocol::Quic {
                alpn: "moq-00".to_string(),
            },
            BOTH,
        );

        // Assert
        assert_eq!(version.unwrap(), Version::Draft14);
    }

    #[test]
    fn a_web_transport_session_without_a_subprotocol_selects_draft14() {
        // Act
        let version =
            Version::negotiated(&NegotiatedProtocol::WebTransport { protocol: None }, BOTH);

        // Assert
        assert_eq!(version.unwrap(), Version::Draft14);
    }

    #[test]
    fn an_endpoint_without_draft14_refuses_a_web_transport_session_without_a_subprotocol() {
        // Act
        let version = Version::negotiated(
            &NegotiatedProtocol::WebTransport { protocol: None },
            &[Version::Draft18],
        );

        // Assert
        assert!(version.is_err());
    }

    #[test]
    fn the_draft18_alpn_and_subprotocol_select_draft18() {
        // Act
        let over_quic = Version::negotiated(
            &NegotiatedProtocol::Quic {
                alpn: "moqt-18".to_string(),
            },
            BOTH,
        );
        let over_web_transport = Version::negotiated(
            &NegotiatedProtocol::WebTransport {
                protocol: Some("moqt-18".to_string()),
            },
            BOTH,
        );

        // Assert
        assert_eq!(over_quic.unwrap(), Version::Draft18);
        assert_eq!(over_web_transport.unwrap(), Version::Draft18);
    }

    #[test]
    fn an_unsupported_alpn_selects_no_version() {
        // Arrange: an endpoint that accepts every draft
        let drafts = [Version::Draft14, Version::Draft18, Version::Draft23];
        let unknown = || "moqt-99".to_string();

        for protocol in [
            NegotiatedProtocol::Quic { alpn: unknown() },
            NegotiatedProtocol::WebSocket {
                alpn: Some(unknown()),
            },
            NegotiatedProtocol::WebTransport {
                protocol: Some(unknown()),
            },
        ] {
            // Act
            let version = Version::negotiated(&protocol, &drafts);

            // Assert
            assert!(version.is_err(), "{protocol:?}: {version:?}");
        }
    }
}
