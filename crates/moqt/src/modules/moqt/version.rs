//! The per-draft adapters of a session. Everything above this module (the
//! `Session`, `Publisher`, `Subscriber`, the handlers) states what to send
//! and receive; the adapter decides how a draft carries it: which streams
//! hold control messages, how a response finds its request, how a request
//! is cancelled.
//!
//! draft-14 and draft-18 are implemented.

#[cfg(test)]
mod cross_draft_codec;
pub(crate) mod draft14;
pub(crate) mod draft18;
pub(crate) mod setup_uri;
mod track_subscriptions;
mod update_answer;

pub(crate) use update_answer::UpdateAnswer;

use crate::modules::moqt::domains::join_namespace;
use std::{
    sync::{Arc, Weak, atomic::Ordering},
    time::Duration,
};

use bytes::BytesMut;

use tokio::sync::mpsc::UnboundedSender;
use tracing::Span;

use crate::modules::moqt::control_plane::control_messages::messages::fetch::FetchParams;

use crate::{
    RequestFailure, TrackProperties,
    modules::{
        executor::{JoinHandle, now},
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
                track_subscriptions::{FullTrackName, SubscriptionRequest},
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

/// draft-14 §3.1.2; SETUP then negotiates the version (§3.2).
const DRAFT14_ALPN: &str = "moq-00";

/// draft-18 §3.1.3 / §3.1.4: the WebTransport subprotocol and the ALPN.
const DRAFT18_PROTOCOL: &str = "moqt-18";

/// The MOQT Implementation value this crate sends in its SETUP messages.
const IMPLEMENTATION: &str = "MOQ-WASM";

pub(super) const CONTROL_MESSAGE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// The drafts `ClientConfig::default()` offers.
pub const DEFAULT_VERSIONS: &[Version] = &[Version::Draft18, Version::Draft14];

/// A MoQT draft a session can speak; the one both ends offer is chosen when
/// the session is established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Version {
    /// draft-ietf-moq-transport-14.
    Draft14,
    /// draft-ietf-moq-transport-18.
    Draft18,
}

impl std::str::FromStr for Version {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        match name {
            "draft-14" => Ok(Self::Draft14),
            "draft-18" => Ok(Self::Draft18),
            _ => anyhow::bail!("unknown MoQT version {name:?}; expected draft-14 or draft-18"),
        }
    }
}

impl Version {
    /// The drafts `names` lists, in its order, or `DEFAULT_VERSIONS` without
    /// it. Fails on a name other than `draft-14` and `draft-18`.
    pub fn offered(names: Option<&[String]>) -> anyhow::Result<Vec<Version>> {
        match names {
            Some(names) => names.iter().map(|name| name.parse()).collect(),
            None => Ok(DEFAULT_VERSIONS.to_vec()),
        }
    }
}

/// The ALPNs and WebTransport subprotocols that offer `versions`, in their order.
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
    fn alpn(self) -> &'static str {
        match self {
            Self::Draft14 => DRAFT14_ALPN,
            Self::Draft18 => DRAFT18_PROTOCOL,
        }
    }

    fn web_transport_protocol(self) -> Option<&'static str> {
        match self {
            // draft-14 defines no WebTransport subprotocol (§3.1.1).
            Self::Draft14 => None,
            Self::Draft18 => Some(DRAFT18_PROTOCOL),
        }
    }

    pub(crate) fn termination_code(self, code: TerminationErrorCode) -> u32 {
        match self {
            Self::Draft14 => draft14::error_codes::termination_code_to_wire(code),
            Self::Draft18 => draft18::error_codes::termination_code_to_wire(code),
        }
    }

    /// Whether a track may carry objects on subgroup streams and in
    /// datagrams alike: draft-18 §11 allows it, draft-14 §10 forbids it.
    pub(crate) fn mixes_forwarding_preferences(self) -> bool {
        match self {
            Self::Draft14 => false,
            Self::Draft18 => true,
        }
    }

    /// Whether a duplicate object whose status moves between Normal, End of
    /// Group and End of Track makes its track malformed: draft-14 §8.1 says
    /// so; draft-18 §9.1 compares only the forwarding preference, subgroup,
    /// priority and payload.
    pub(crate) fn compares_duplicate_status(self) -> bool {
        match self {
            Self::Draft14 => true,
            Self::Draft18 => false,
        }
    }

    /// Whether `properties` hold Immutable Properties that hold Immutable
    /// Properties or a Key-Value-Pair that does not parse, in the
    /// Key-Value-Pair form of the draft (draft-14 §11.2, draft-18 §12.7).
    pub(crate) fn has_malformed_immutable_properties(self, properties: &ExtensionHeaders) -> bool {
        match self {
            Self::Draft14 => draft14::objects::has_malformed_immutable_extensions(properties),
            Self::Draft18 => {
                draft18::messages::has_malformed_immutable_properties(&properties.key_value_pairs)
            }
        }
    }

    /// draft-18 marks a datagram object in FETCH (§11.4.4); draft-14 does not (§10.4.4).
    pub(crate) fn fetch_carries_forwarding_preference(self) -> bool {
        match self {
            Self::Draft14 => false,
            Self::Draft18 => true,
        }
    }

    /// Whether a peer of this draft may be sent a track with `properties`:
    /// draft-14 has no Track Properties, so it understands no Mandatory
    /// Track Property (draft-18 §2.5.1).
    pub(crate) fn understands(self, properties: &TrackProperties) -> bool {
        match self {
            Self::Draft14 => !draft18::messages::has_mandatory_track_property(properties),
            Self::Draft18 => true,
        }
    }

    pub(crate) fn data_stream_reset_code(self, code: DataStreamResetCode) -> u64 {
        match self {
            Self::Draft14 => draft14::error_codes::data_stream_reset_code_to_wire(code),
            Self::Draft18 => draft18::error_codes::stream_reset_code_to_wire(code),
        }
    }

    pub(crate) fn data_stream_reset_code_from_wire(self, value: u64) -> DataStreamResetCode {
        match self {
            Self::Draft14 => draft14::error_codes::data_stream_reset_code_from_wire(value),
            Self::Draft18 => draft18::error_codes::stream_reset_code_from_wire(value),
        }
    }

    /// The draft `protocol` selects, when it is one of `accepted`. A
    /// WebTransport session without a subprotocol selects draft-14, which
    /// defines none, so an endpoint that does not accept draft-14 refuses it.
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
            other => anyhow::bail!("no supported MoQT version negotiated: {other:?}"),
        };
        anyhow::ensure!(
            accepted.contains(&version),
            "{protocol:?} selects {version:?}, which this endpoint does not accept"
        );
        Ok(version)
    }

    /// Fails when draft-14 cannot carry `request_id`.
    pub(crate) fn encode_fetch_header(self, request_id: RequestId) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14 => draft14::objects::encode_fetch_header(request_id),
            Self::Draft18 => Ok(draft18::objects::encode_fetch_header(request_id)),
        }
    }

    /// Fails with `UnencodableObject` when draft-14 cannot carry the object's
    /// fields.
    pub(crate) fn encode_datagram(
        self,
        track_alias: u64,
        object: &Object,
    ) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14 => draft14::objects::encode_datagram(track_alias, object),
            Self::Draft18 => draft18::objects::encode_datagram(track_alias, object),
        }
    }

    /// Returns `(track alias, datagram)`, or `None` for a datagram that
    /// carries no object (draft-18 padding).
    pub(crate) fn decode_datagram(
        self,
        data: &mut BytesMut,
    ) -> anyhow::Result<Option<(u64, IncomingDatagram)>> {
        match self {
            Self::Draft14 => {
                draft14::objects::decode_datagram(data).map(|(track_alias, object)| {
                    Some((track_alias, IncomingDatagram::new(object, Self::Draft14)))
                })
            }
            Self::Draft18 => Ok(draft18::objects::decode_datagram(data)?),
        }
    }

    /// Reads the header of a unidirectional stream the peer opened.
    /// `Ok(None)` means the stream finished before its header.
    pub(crate) async fn accept_uni_stream(
        self,
        stream: BoxedReceiveStream,
    ) -> Result<Option<IncomingStream>, StreamReceiveError> {
        match self {
            Self::Draft14 => draft14::objects::accept_uni_stream(stream).await,
            Self::Draft18 => draft18::objects::accept_uni_stream(stream).await,
        }
    }
}

/// A unidirectional stream the peer opened, told apart by its header.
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
            Self::Draft18(_) => Version::Draft18,
        }
    }

    /// `None` until the first object arrives, for header types that take the
    /// subgroup id from it.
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

    /// draft-14 headers always carry a priority.
    pub(crate) fn inherit_priority(&mut self, default_publisher_priority: u8) {
        match self {
            Self::Draft14(_) => {}
            Self::Draft18(reader) => reader.inherit_priority(default_publisher_priority),
        }
    }

    /// Objects and payload parts, never a header. `Ok(None)` means the peer
    /// finished the stream (FIN).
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
            Self::Draft18(_) => Version::Draft18,
        }
    }

    pub(crate) fn stop(&mut self, error_code: u64) {
        match self {
            Self::Draft14(reader) => reader.stop(error_code),
            Self::Draft18(reader) => reader.stop(error_code),
        }
    }

    /// draft-18 encodes Group IDs as deltas in the FETCH's group order.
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
            Version::Draft18 => Self::Draft18(draft18::objects::SubgroupEncoder::new(track_alias)),
        }
    }

    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(_) => Version::Draft18,
        }
    }

    /// Fails when draft-14 cannot carry the header's fields, with
    /// `UnencodableObject` for the Group ID and the Subgroup ID.
    pub(crate) fn header(&mut self, start: SubgroupStart) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14(encoder) => encoder.header(start),
            Self::Draft18(encoder) => Ok(encoder.header(start)),
        }
    }

    /// Fails when the object id is not greater than the previous object's, or
    /// with `UnencodableObject` when draft-14 cannot carry the object's fields.
    pub(crate) fn object(&mut self, object: &Object) -> anyhow::Result<BytesMut> {
        match self {
            Self::Draft14(encoder) => encoder.object(object),
            Self::Draft18(encoder) => encoder.object(object),
        }
    }

    /// The bytes of `object` before a payload of `payload_len` bytes; fails
    /// like `object`.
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

/// The Object ID Delta of a subgroup object after `prev_object_id`, or its id
/// when it is the first.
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

/// Encodes the objects of one FETCH response.
pub(crate) enum FetchEncoder {
    Draft14,
    Draft18(draft18::objects::FetchEncoder),
}

impl FetchEncoder {
    pub(crate) fn new(version: Version) -> Self {
        match version {
            Version::Draft14 => Self::Draft14,
            Version::Draft18 => Self::Draft18(draft18::objects::FetchEncoder::default()),
        }
    }

    /// `Ok(None)` for an object the draft cannot carry in a FETCH response;
    /// fails with `UnencodableObject` when draft-14 cannot carry the object's
    /// fields.
    pub(crate) fn object(&mut self, object: &Object) -> anyhow::Result<Option<BytesMut>> {
        match self {
            Self::Draft14 => draft14::objects::encode_fetch_object(object).map(Some),
            Self::Draft18(encoder) => encoder.object(object),
        }
    }

    /// The marker saying the objects through `last` have unknown status;
    /// `None` where the draft cannot express it: draft-14 has no marker, and
    /// draft-18 cannot end a range in the group of the prior object.
    pub(crate) fn end_of_unknown_range(&mut self, last: Location) -> Option<BytesMut> {
        match self {
            Self::Draft14 => None,
            Self::Draft18(encoder) => encoder.end_of_unknown_range(last),
        }
    }
}

pub(crate) enum OutgoingRequest {
    Subscribe(Subscribe),
    TrackStatus(Subscribe),
    Fetch(Fetch),
    Publish(Publish),
    PublishNamespace(PublishNamespace),
    /// A PUBLISH_NAMESPACE meant for the peer's namespace subscriptions:
    /// draft-18 sends it only as NAMESPACE on a SUBSCRIBE_NAMESPACE covering
    /// it, else fails with `NoNamespaceSubscription`.
    SubscribedNamespace(PublishNamespace),
    SubscribeNamespace(SubscribeNamespace),
    /// draft-18's SUBSCRIBE_TRACKS; draft-14 sends it as SUBSCRIBE_NAMESPACE,
    /// which also asks for the tracks.
    SubscribeTracks(SubscribeNamespace),
}

impl OutgoingRequest {
    /// The track a SUBSCRIBE or PUBLISH starts a subscription to.
    fn subscription(&self) -> Option<(SubscriptionRequest, FullTrackName)> {
        match self {
            Self::Subscribe(subscribe) => Some((
                SubscriptionRequest::Subscribe,
                (
                    subscribe.track_namespace.clone(),
                    subscribe.track_name.clone(),
                ),
            )),
            Self::Publish(publish) => Some((
                SubscriptionRequest::Publish,
                (
                    publish.track_namespace_tuple.clone(),
                    publish.track_name.clone(),
                ),
            )),
            Self::TrackStatus(_)
            | Self::Fetch(_)
            | Self::PublishNamespace(_)
            | Self::SubscribedNamespace(_)
            | Self::SubscribeNamespace(_)
            | Self::SubscribeTracks(_) => None,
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

impl RequestSummary {
    /// `track_namespace` is the prefix for SUBSCRIBE_NAMESPACE; a joining
    /// FETCH names no track.
    pub(crate) fn new(
        kind: RequestKind,
        request_id: RequestId,
        track_namespace: Option<&[String]>,
        track_name: Option<&str>,
    ) -> Self {
        Self {
            kind,
            request_id,
            track_namespace: track_namespace.map(join_namespace),
            track_name: track_name.map(str::to_string),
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
            | OutgoingRequest::SubscribeTracks(subscribe_namespace) => Self::new(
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
        let request_id = self.request_id;
        let track_namespace = self.track_namespace.as_deref();
        let track_name = self.track_name.as_deref();
        match self.kind {
            RequestKind::Subscribe => {
                tracing::info!(request_id, track_namespace, track_name, "SUBSCRIBE sent")
            }
            RequestKind::TrackStatus => {
                tracing::info!(request_id, track_namespace, track_name, "TRACK_STATUS sent")
            }
            RequestKind::Fetch => {
                tracing::info!(request_id, track_namespace, track_name, "FETCH sent")
            }
            RequestKind::Publish => {
                tracing::info!(request_id, track_namespace, track_name, "PUBLISH sent")
            }
            RequestKind::PublishNamespace => {
                tracing::info!(request_id, track_namespace, "PUBLISH_NAMESPACE sent")
            }
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id,
                track_namespace_prefix = track_namespace,
                "SUBSCRIBE_NAMESPACE sent"
            ),
        }
    }

    fn log_timed_out(&self, duration_ms: u64) {
        let request_id = self.request_id;
        let track_namespace = self.track_namespace.as_deref();
        let track_name = self.track_name.as_deref();
        match self.kind {
            RequestKind::Subscribe => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                duration_ms,
                "SUBSCRIBE timed out"
            ),
            RequestKind::TrackStatus => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                duration_ms,
                "TRACK_STATUS timed out"
            ),
            RequestKind::Fetch => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                duration_ms,
                "FETCH timed out"
            ),
            RequestKind::Publish => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                duration_ms,
                "PUBLISH timed out"
            ),
            RequestKind::PublishNamespace => tracing::info!(
                request_id,
                track_namespace,
                duration_ms,
                "PUBLISH_NAMESPACE timed out"
            ),
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id,
                track_namespace_prefix = track_namespace,
                duration_ms,
                "SUBSCRIBE_NAMESPACE timed out"
            ),
        }
    }

    pub(crate) fn log_ok_sent(&self) {
        let request_id = self.request_id;
        let track_namespace = self.track_namespace.as_deref();
        let track_name = self.track_name.as_deref();
        match self.kind {
            RequestKind::Subscribe => {
                tracing::info!(request_id, track_namespace, track_name, "SUBSCRIBE_OK sent")
            }
            RequestKind::TrackStatus => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                "TRACK_STATUS_OK sent"
            ),
            RequestKind::Fetch => {
                tracing::info!(request_id, track_namespace, track_name, "FETCH_OK sent")
            }
            RequestKind::Publish => {
                tracing::info!(request_id, track_namespace, track_name, "PUBLISH_OK sent")
            }
            RequestKind::PublishNamespace => {
                tracing::info!(request_id, track_namespace, "PUBLISH_NAMESPACE_OK sent")
            }
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id,
                track_namespace_prefix = track_namespace,
                "SUBSCRIBE_NAMESPACE_OK sent"
            ),
        }
    }

    pub(crate) fn log_error_sent(&self, error_code: RequestErrorCode, reason_phrase: &str) {
        let request_id = self.request_id;
        let track_namespace = self.track_namespace.as_deref();
        let track_name = self.track_name.as_deref();
        match self.kind {
            RequestKind::Subscribe => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                ?error_code,
                %reason_phrase,
                "SUBSCRIBE_ERROR sent"
            ),
            RequestKind::TrackStatus => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                ?error_code,
                %reason_phrase,
                "TRACK_STATUS_ERROR sent"
            ),
            RequestKind::Fetch => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                ?error_code,
                %reason_phrase,
                "FETCH_ERROR sent"
            ),
            RequestKind::Publish => tracing::info!(
                request_id,
                track_namespace,
                track_name,
                ?error_code,
                %reason_phrase,
                "PUBLISH_ERROR sent"
            ),
            RequestKind::PublishNamespace => tracing::info!(
                request_id,
                track_namespace,
                ?error_code,
                %reason_phrase,
                "PUBLISH_NAMESPACE_ERROR sent"
            ),
            RequestKind::SubscribeNamespace => tracing::info!(
                request_id,
                track_namespace_prefix = track_namespace,
                ?error_code,
                %reason_phrase,
                "SUBSCRIBE_NAMESPACE_ERROR sent"
            ),
        }
    }
}

pub(crate) enum OutgoingResponse {
    SubscribeOk(SubscribeOk),
    TrackStatusOk(SubscribeOk),
    PublishOk(PublishOk),
    FetchOk(FetchOk),
    PublishNamespaceOk(NamespaceOk),
    SubscribeNamespaceOk(NamespaceOk),
    Error {
        kind: RequestKind,
        request_id: RequestId,
        code: RequestErrorCode,
        reason_phrase: String,
    },
}

/// A control message that neither waits on nor answers a request.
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
        namespace: Vec<String>,
        code: RequestErrorCode,
        reason: String,
    },
    /// Withdraws the namespace subscriptions for the prefix that cover
    /// `interest`.
    UnsubscribeNamespace {
        track_namespace_prefix: Vec<String>,
        interest: NamespaceInterest,
    },
    GoAway(GoAway),
    MaxRequestId(MaxRequestId),
    RequestsBlocked(RequestsBlocked),
}

/// The Request ID of this side's next request (draft-14 §9.1).
pub(crate) struct RequestIdReservation<'a>(tokio::sync::MappedMutexGuard<'a, RequestId>);

impl RequestIdReservation<'_> {
    pub(crate) fn request_id(&self) -> RequestId {
        *self.0
    }
}

/// How a session's control messages reach the peer.
pub(crate) enum ControlChannel {
    Draft14(Box<draft14::ControlChannel>),
    Draft18(Box<draft18::ControlChannel>),
}

impl ControlChannel {
    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(_) => Version::Draft18,
        }
    }

    /// Whether the peer's SETUP declared the TRACE_CONTEXT Setup Option.
    pub(crate) fn peer_reads_trace_context(&self) -> bool {
        match self {
            Self::Draft14(channel) => channel.peer_reads_trace_context,
            Self::Draft18(channel) => channel.peer_reads_trace_context,
        }
    }

    /// Whether `request_id` names a request this side wrote: one of its own
    /// parity below the end of the Request IDs it wrote, since each endpoint
    /// uses its Request IDs in order (draft-14 §9.1).
    pub(crate) fn wrote_request_id(&self, request_id: RequestId) -> bool {
        let written_request_id_end = match self {
            Self::Draft14(channel) => &channel.written_request_id_end,
            Self::Draft18(channel) => &channel.written_request_id_end,
        };
        let end = written_request_id_end.load(Ordering::Relaxed);
        request_id % 2 == end % 2 && request_id < end
    }

    /// `None` for draft-14, whose FETCH has no request stream of its own.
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

    /// Registers `response` as the response stream of the FETCH `request_id`
    /// the peer sent, so that draft-18 resets it when the FETCH is cancelled
    /// (§5.2). `false` when that FETCH is no longer open.
    pub(crate) fn attach_fetch_response(
        &self,
        request_id: RequestId,
        response: &Arc<StreamSender>,
    ) -> bool {
        match self {
            Self::Draft14(_) => true,
            Self::Draft18(channel) => channel.attach_fetch_response(request_id, response),
        }
    }

    /// The peer sent STOP_SENDING on the response stream of the FETCH
    /// `request_id` it sent: draft-18 cancels the FETCH (§5.2), while draft-14
    /// waits for its FETCH_CANCEL.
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

    /// The response stream of the FETCH `request_id` the peer sent ended
    /// with FIN or a reset (draft-18 §5.2).
    pub(crate) async fn fetch_response_ended(
        &self,
        request_id: RequestId,
    ) -> Result<(), TransportSendError> {
        match self {
            Self::Draft14(_) => Ok(()),
            Self::Draft18(channel) => channel.fetch_response_ended(request_id).await,
        }
    }

    /// draft-14 objects always carry a priority, so its value goes unused.
    pub(crate) fn default_publisher_priority(&self, request_id: RequestId) -> u8 {
        match self {
            Self::Draft14(_) => draft18::messages::DEFAULT_PUBLISHER_PRIORITY,
            Self::Draft18(channel) => channel.default_publisher_priority(request_id),
        }
    }

    /// The interests a namespace subscription of `interest` is sent as, one
    /// request each: draft-18 asks for namespaces with SUBSCRIBE_NAMESPACE and
    /// for tracks with SUBSCRIBE_TRACKS (draft-18 §6.1), while draft-14's
    /// single SUBSCRIBE_NAMESPACE covers both (draft-14 §6.1).
    pub(crate) fn namespace_requests(&self, interest: NamespaceInterest) -> Vec<NamespaceInterest> {
        match (self, interest) {
            (Self::Draft18(_), NamespaceInterest::NamespacesAndTracks) => {
                vec![NamespaceInterest::Namespaces, NamespaceInterest::Tracks]
            }
            (Self::Draft18(_), NamespaceInterest::Namespaces | NamespaceInterest::Tracks)
            | (Self::Draft14(_), _) => vec![interest],
        }
    }

    /// Blocks other requests on this channel until the reservation is
    /// passed to `send_request` or `send_subscribe_update`, or dropped.
    /// Dropping it, or the send future before the request is written, leaves
    /// the Request ID unused. Fails with `RequestFailure::Timeout` when the
    /// peer does not raise its Maximum Request ID within the control message
    /// timeout.
    pub(crate) async fn reserve_request_id(
        &self,
    ) -> Result<RequestIdReservation<'_>, RequestFailure> {
        match self {
            Self::Draft14(channel) => channel.reserve_request_id().await,
            Self::Draft18(channel) => Ok(channel.reserve_request_id().await),
        }
    }

    /// Whether the response of this side's draft-14 request `request_id` has
    /// not been handed to its caller.
    #[cfg(test)]
    pub(crate) fn awaits_draft14_response(&self, request_id: RequestId) -> bool {
        match self {
            Self::Draft14(channel) => channel.awaits_response(request_id),
            Self::Draft18(_) => panic!("only a draft-14 test asks"),
        }
    }

    /// Forgets which tracks this side subscribes to, as a peer that does not
    /// keep draft-18 §5.1 would.
    #[cfg(test)]
    pub(crate) fn forget_track_subscriptions(&self) {
        match self {
            Self::Draft14(channel) => channel.forget_track_subscriptions(),
            Self::Draft18(channel) => channel.forget_track_subscriptions(),
        }
    }

    /// Holds this side's draft-14 control stream: no control message is
    /// written until the guard drops.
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

    /// Uses the next Request ID for a request a test writes itself.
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

    /// Fails with `RequestFailure::Send` when the request cannot be written.
    /// Dropping the returned `PendingResponse` abandons the request.
    /// `connection` owns this channel; draft-18 opens a stream on it per
    /// request.
    pub(crate) async fn send_request(
        &self,
        connection: &Arc<Connection>,
        reservation: RequestIdReservation<'_>,
        request: OutgoingRequest,
    ) -> Result<PendingResponse, RequestFailure> {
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

    pub(crate) async fn send_subscribe_update(
        &self,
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
                channel
                    .send_subscribe_update(reservation, subscribe_update)
                    .await
            }
        }
    }

    /// Sends a draft-18 REQUEST_UPDATE that asks for a new group (§10.2.13)
    /// and returns true. Draft-14 has no NEW_GROUP_REQUEST: nothing is sent
    /// and this returns false.
    pub(crate) async fn send_new_group_request(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: u64,
        new_group_request: u64,
    ) -> Result<bool, TransportSendError> {
        match self {
            Self::Draft14(_) => Ok(false),
            Self::Draft18(channel) => {
                channel
                    .send_new_group_request(reservation, subscription_request_id, new_group_request)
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

    /// `notify` for a message that ends a request (UNSUBSCRIBE,
    /// UNSUBSCRIBE_NAMESPACE, PUBLISH_NAMESPACE_DONE, PUBLISH_DONE): a lost
    /// connection has already ended it, so `ConnectionLost` returns `Ok`.
    pub(crate) async fn notify_end(
        &self,
        notification: Notification,
    ) -> Result<(), TransportSendError> {
        match self.notify(notification).await {
            Err(TransportSendError::ConnectionLost { .. }) => Ok(()),
            result => result,
        }
    }

    /// `notify_end` for UNSUBSCRIBE_NAMESPACE that also returns the Request
    /// IDs it ended (`Subscriber::unsubscribe_namespace`); empty on draft-14.
    pub(crate) async fn unsubscribe_namespace(
        &self,
        track_namespace_prefix: Vec<String>,
        interest: NamespaceInterest,
    ) -> Result<Vec<RequestId>, TransportSendError> {
        match self {
            Self::Draft14(_) => self
                .notify_end(Notification::UnsubscribeNamespace {
                    track_namespace_prefix,
                    interest,
                })
                .await
                .map(|()| Vec::new()),
            Self::Draft18(channel) => {
                channel
                    .unsubscribe_namespace(track_namespace_prefix, interest)
                    .await
            }
        }
    }
}

/// The receiving half of a control channel, consumed when the session starts.
pub(crate) enum ControlReceiver {
    Draft14(BiStreamReceiver),
    Draft18(draft18::message_stream::MessageReceiver),
}

impl ControlReceiver {
    /// Spawns the task that reads the peer's control messages into session
    /// events and responses; every PUBLISH_DONE also goes to
    /// `publish_done_sender`.
    pub(crate) fn spawn(
        self,
        session: Weak<SessionContext>,
        connection: Weak<Connection>,
        publish_done_sender: UnboundedSender<PublishDoneHandler>,
        span: Span,
    ) -> JoinHandle {
        match self {
            Self::Draft14(receive_stream) => ControlMessageReceiveTask::run(
                receive_stream,
                session,
                connection,
                publish_done_sender,
                span,
            ),
            Self::Draft18(control_stream) => draft18::request_streams::run_control_receiver(
                control_stream,
                session,
                connection,
                publish_done_sender,
                span,
            ),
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

/// Opens a client session's control stream and runs the setup exchange in
/// the negotiated draft, which must be one of `offered`.
pub(crate) async fn connect(
    transport_connection: &BoxedConnection,
    offered: &[Version],
    authorization_token: Option<&str>,
    target: &ConnectTarget,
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
        Version::Draft18 => {
            let (channel, receiver) =
                draft18::setup::connect(transport_connection, authorization_token, target).await?;
            Ok((
                ControlChannel::Draft18(Box::new(channel)),
                ControlReceiver::Draft18(receiver),
            ))
        }
    }
}

/// Reads the client's setup so the server can decide before calling
/// `ServerHandshake::accept`. Fails when the negotiated draft is not one of
/// `accepted`.
pub(crate) async fn accept(
    transport_connection: &BoxedConnection,
    accepted: &[Version],
) -> anyhow::Result<ServerHandshake> {
    match negotiated_version(transport_connection, accepted)? {
        Version::Draft14 => Ok(ServerHandshake::Draft14(Box::new(
            draft14::setup::accept(transport_connection).await?,
        ))),
        Version::Draft18 => Ok(ServerHandshake::Draft18(
            draft18::setup::accept(transport_connection).await?,
        )),
    }
}

pub(crate) enum ServerHandshake {
    Draft14(Box<draft14::setup::ServerHandshake>),
    Draft18(draft18::setup::ServerHandshake),
}

impl ServerHandshake {
    pub(crate) fn version(&self) -> Version {
        match self {
            Self::Draft14(_) => Version::Draft14,
            Self::Draft18(_) => Version::Draft18,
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

    /// Answers the client's setup and opens the session's control channel.
    pub(crate) async fn accept(
        self,
        transport_connection: &BoxedConnection,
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
                let (channel, receiver) = handshake.accept(transport_connection).await?;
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
    /// An `executor::now` reading.
    sent_at: Duration,
    /// Reports how the transport closed when the response cannot arrive.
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

    /// Fails with `RequestFailure::Timeout` after 10 s (the session stays
    /// open), with `RequestFailure::Withdrawn` when this side withdrew the
    /// request first (draft-18), or with `RequestFailure::SessionClosed` when
    /// the control stream closes first.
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

/// Dropping this before `accept` withdraws the request at the peer
/// (UNSUBSCRIBE, FETCH_CANCEL, ...), as for a response that arrives after the
/// caller stopped waiting.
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

    /// The caller takes over what the response established at the peer.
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
        // Act
        let version = Version::negotiated(
            &NegotiatedProtocol::Quic {
                alpn: "moqt-99".to_string(),
            },
            BOTH,
        );

        // Assert
        assert!(version.is_err());
    }
}
