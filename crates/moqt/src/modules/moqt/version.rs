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
pub(crate) mod draft18;
pub(crate) mod setup_uri;
pub(crate) mod track_subscriptions;
mod update_answer;

use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::{
    FilterKind, RangeFilters,
};
use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
pub(crate) use update_answer::UpdateAnswer;

pub(crate) use draft18::{
    ControlChannel, UpdateCredit,
    objects::{FetchEncoder, FetchReader, SubgroupEncoder, SubgroupReader},
    sent_requests::ReceivedResponse,
    setup::{PeerStreams as ControlReceiver, ServerHandshake},
};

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
    RequestFailure,
    modules::{
        executor::{self, JoinHandle, now},
        moqt::{
            control_plane::control_messages::messages::parameters::location::Location,
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::{
                    fetch::Fetch, fetch_cancel::FetchCancel, fetch_ok::FetchOk, go_away::GoAway,
                    namespace_ok::NamespaceOk, parameters::authorization_token::AuthorizationToken,
                    parameters::trace_context::TraceContext, publish::Publish,
                    publish_namespace::PublishNamespace,
                    publish_namespace_done::PublishNamespaceDone, publish_ok::PublishOk,
                    subscribe::Subscribe, subscribe_namespace::SubscribeNamespace,
                    subscribe_ok::SubscribeOk, unsubscribe::Unsubscribe,
                },
                enums::RequestId,
                error_codes::{
                    DataStreamResetCode, PublishDoneCode, RequestErrorCode, RequestKind,
                },
                handler::publish_done_handler::PublishDoneHandler,
                namespace_interest::NamespaceInterest,
                redirect::Redirect,
            },
            data_plane::{
                object::{canonical_object::Object, extension_headers::ExtensionHeaders},
                stream::{
                    fetch_data_receiver::FetchDataReceiver,
                    stream_data_receiver::StreamDataReceiver, stream_receiver::StreamReceiveError,
                },
            },
            domains::{connection::Connection, elapsed_ms, session_context::SessionContext},
            runtime::dispatch::incoming_object::IncomingDatagram,
            version::track_subscriptions::SubscriptionRequest,
        },
        transport::{
            application_protocol::{ApplicationProtocols, NegotiatedProtocol},
            connect_target::ConnectTarget,
            transport_connection::{BoxedConnection, BoxedReceiveStream},
            transport_send_stream::TransportSendError,
        },
    },
};

const DRAFT18_PROTOCOL: &str = "moqt-18";
const DRAFT23_PROTOCOL: &str = "moqt-23";

const IMPLEMENTATION: &str = "MOQ-WASM";

pub(super) const CONTROL_MESSAGE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

pub const DEFAULT_VERSIONS: &[Version] = &[Version::Draft18];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Version {
    /// draft-ietf-moq-transport-18.
    Draft18,
    /// draft-ietf-moq-transport-23.
    Draft23,
}

impl std::str::FromStr for Version {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        match name {
            "draft-18" => Ok(Self::Draft18),
            "draft-23" => Ok(Self::Draft23),
            _ => anyhow::bail!("unknown MoQT version {name:?}; expected draft-18 or draft-23"),
        }
    }
}

impl Version {
    /// The drafts `names` lists, in its order, or `DEFAULT_VERSIONS` without
    /// it. Fails on a name other than `draft-18` and `draft-23`.
    pub fn offered(names: Option<&[String]>) -> anyhow::Result<Vec<Version>> {
        match names {
            Some(names) => names.iter().map(|name| name.parse()).collect(),
            None => Ok(DEFAULT_VERSIONS.to_vec()),
        }
    }
}

pub(crate) fn application_protocols(versions: &[Version]) -> anyhow::Result<ApplicationProtocols> {
    anyhow::ensure!(!versions.is_empty(), "no MoQT version to offer");
    Ok(ApplicationProtocols(
        versions.iter().map(|version| version.alpn()).collect(),
    ))
}

impl Version {
    pub(crate) fn revision(self) -> Revision {
        match self {
            Self::Draft18 => Revision::Draft18,
            Self::Draft23 => Revision::Draft23,
        }
    }

    fn alpn(self) -> &'static str {
        match self {
            Self::Draft18 => DRAFT18_PROTOCOL,
            Self::Draft23 => DRAFT23_PROTOCOL,
        }
    }

    pub(crate) fn termination_code(self, code: TerminationErrorCode) -> u32 {
        match code {
            TerminationErrorCode::NoError => 0x0,
            TerminationErrorCode::InternalError => 0x1,
            // Neither draft defines it; it closes as INTERNAL_ERROR.
            TerminationErrorCode::TooManyRequests => 0x1,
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

    pub(crate) fn has_malformed_immutable_properties(self, properties: &ExtensionHeaders) -> bool {
        draft18::messages::has_malformed_immutable_properties(&properties.key_value_pairs)
    }

    pub(crate) fn data_stream_reset_code(self, code: DataStreamResetCode) -> u64 {
        draft18::error_codes::stream_reset_code_to_wire(self.revision(), code)
    }

    pub(crate) fn data_stream_reset_code_from_wire(self, value: u64) -> DataStreamResetCode {
        draft18::error_codes::stream_reset_code_from_wire(self.revision(), value)
    }

    fn negotiated(protocol: &NegotiatedProtocol, accepted: &[Self]) -> anyhow::Result<Self> {
        let name = match protocol {
            NegotiatedProtocol::Quic { alpn } => Some(alpn),
            NegotiatedProtocol::WebSocket { alpn } => alpn.as_ref(),
            NegotiatedProtocol::WebTransport { protocol } => protocol.as_ref(),
        };
        let version = match name.map(String::as_str) {
            Some(DRAFT18_PROTOCOL) => Self::Draft18,
            Some(DRAFT23_PROTOCOL) => Self::Draft23,
            Some(_) => anyhow::bail!("no supported MoQT version negotiated: {protocol:?}"),
            None => {
                anyhow::bail!("no MoQT version negotiated: {protocol:?} selected no subprotocol")
            }
        };
        anyhow::ensure!(
            accepted.contains(&version),
            "{protocol:?} selects {version:?}, which this endpoint does not accept"
        );
        Ok(version)
    }

    pub(crate) fn encode_datagram(
        self,
        track_alias: u64,
        object: &Object,
    ) -> anyhow::Result<BytesMut> {
        draft18::objects::encode_datagram(track_alias, object)
    }

    pub(crate) fn decode_datagram(
        self,
        data: &mut BytesMut,
    ) -> anyhow::Result<Option<(u64, IncomingDatagram)>> {
        Ok(draft18::objects::decode_datagram(self.revision(), data)?)
    }

    /// A draft-18 or draft-23 stream closes `connection` when it breaks a
    /// MUST, here or while its Objects are read.
    pub(crate) async fn accept_uni_stream(
        self,
        stream: BoxedReceiveStream,
        connection: Weak<Connection>,
    ) -> Result<Option<IncomingStream>, StreamReceiveError> {
        draft18::objects::accept_uni_stream(self.revision(), stream, connection).await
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

impl SubgroupReader {
    pub(crate) fn version(&self) -> Version {
        self.revision().version()
    }
}

impl FetchReader {
    pub(crate) fn version(&self) -> Version {
        self.revision().version()
    }
}

impl SubgroupEncoder {
    pub(crate) fn version(&self) -> Version {
        self.revision().version()
    }

    pub(crate) fn object(&mut self, object: &Object) -> anyhow::Result<BytesMut> {
        let mut bytes = self.object_head(object, object.payload.len())?;
        bytes.extend_from_slice(&object.payload);
        Ok(bytes)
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
        request_id: RequestId,
        code: RequestErrorCode,
        reason_phrase: String,
        /// Set only with a REDIRECT `code`.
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
    },
    GoAway(GoAway),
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

impl ControlChannel {
    /// draft-23 has no Joining FETCH: a subscription is joined with a
    /// Standalone FETCH once SUBSCRIBE_OK has told the Largest Object.
    pub(crate) fn has_joining_fetch(&self) -> bool {
        self.version() != Version::Draft23
    }

    pub(crate) fn version(&self) -> Version {
        self.revision().version()
    }

    pub(crate) fn peer_reads_trace_context(&self) -> bool {
        self.peer_reads_trace_context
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

    pub(crate) fn wrote_request_id(&self, request_id: RequestId) -> bool {
        let end = self.written_request_id_end.load(Ordering::Relaxed);
        request_id % 2 == end % 2 && request_id < end
    }

    pub(crate) fn fetch_request_end(
        connection: &Arc<Connection>,
        request_id: RequestId,
    ) -> draft18::sent_requests::FetchRequestEnd {
        draft18::sent_requests::FetchRequestEnd::new(Arc::downgrade(connection), request_id)
    }

    pub(crate) fn namespace_requests(&self, interest: NamespaceInterest) -> Vec<NamespaceInterest> {
        match interest {
            NamespaceInterest::NamespacesAndTracks => {
                vec![NamespaceInterest::Namespaces, NamespaceInterest::Tracks]
            }
            NamespaceInterest::Namespaces | NamespaceInterest::Tracks => vec![interest],
        }
    }
    #[cfg(test)]
    pub(crate) async fn take_request_id(&self) -> RequestId {
        let RequestIdReservation(mut next_request_id) = self.reserve_request_id().await;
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
        let draft = self.write_request(connection, reservation, request).await?;
        sent.log_sent();
        Ok(PendingResponse {
            draft,
            sent,
            sent_at: now(),
            connection: Arc::downgrade(connection),
        })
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
        let task = draft18::request_streams::run_control_receiver(
            self.control,
            session,
            connection,
            publish_done_sender,
            span,
        );
        (task, self.early_streams)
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
        version @ (Version::Draft18 | Version::Draft23) => {
            let revision = version.revision();
            let (channel, receiver) = draft18::setup::connect(
                revision,
                transport_connection,
                authorization_token,
                target,
                max_filter_ranges,
            )
            .await?;
            Ok((channel, receiver))
        }
    }
}

pub(crate) async fn accept(
    transport_connection: &BoxedConnection,
    accepted: &[Version],
) -> anyhow::Result<ServerHandshake> {
    match negotiated_version(transport_connection, accepted)? {
        version @ (Version::Draft18 | Version::Draft23) => {
            draft18::setup::accept(version.revision(), transport_connection).await
        }
    }
}

impl ServerHandshake {
    pub(crate) fn version(&self) -> Version {
        self.revision().version()
    }

    pub(crate) fn authorization_tokens(&self) -> &[AuthorizationToken] {
        &self.client_setup.authorization_tokens
    }

    pub(crate) fn trace_context(&self) -> Option<&TraceContext> {
        self.client_setup.traceparent.as_ref()
    }
}

#[must_use = "dropping this abandons the request"]
pub(crate) struct PendingResponse {
    draft: draft18::sent_requests::PendingResponse,
    sent: RequestSummary,
    sent_at: Duration,
    connection: Weak<Connection>,
}

impl PendingResponse {
    pub(crate) fn sent_at(&self) -> Duration {
        self.sent_at
    }

    pub(crate) async fn response(self) -> Result<ReceivedResponse, RequestFailure> {
        let mut result = self.draft.response().await;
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

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::{Version, application_protocols};
    use crate::modules::{
        test_support::{DRAFTS, wire_noise},
        transport::application_protocol::NegotiatedProtocol,
    };

    const BOTH: &[Version] = &[Version::Draft18, Version::Draft23];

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
        let protocols = application_protocols(&[Version::Draft23, Version::Draft18]).unwrap();

        // Assert
        assert_eq!(protocols.0, ["moqt-23", "moqt-18"]);
    }

    #[test]
    fn a_draft_is_parsed_from_its_name() {
        // Act / Assert
        assert_eq!("draft-18".parse::<Version>().unwrap(), Version::Draft18);
        assert_eq!("draft-23".parse::<Version>().unwrap(), Version::Draft23);
        assert!("draft-99".parse::<Version>().is_err());
    }

    #[test]
    fn draft_14_is_refused_as_a_name_that_lists_the_valid_ones() {
        // Act
        let error = "draft-14".parse::<Version>().unwrap_err();

        // Assert
        assert_eq!(
            error.to_string(),
            r#"unknown MoQT version "draft-14"; expected draft-18 or draft-23"#
        );
    }

    #[test]
    fn the_default_is_offered_without_names() {
        // Act / Assert
        assert_eq!(Version::offered(None).unwrap(), super::DEFAULT_VERSIONS);
        assert_eq!(
            Version::offered(Some(&["draft-23".to_string(), "draft-18".to_string()])).unwrap(),
            [Version::Draft23, Version::Draft18]
        );
    }

    #[test]
    fn offering_no_version_fails() {
        // Act / Assert
        assert!(application_protocols(&[]).is_err());
    }

    #[test]
    fn a_session_without_a_subprotocol_is_refused() {
        for protocol in [
            NegotiatedProtocol::WebTransport { protocol: None },
            NegotiatedProtocol::WebSocket { alpn: None },
        ] {
            // Act
            let error = Version::negotiated(&protocol, BOTH).unwrap_err();

            // Assert
            assert!(
                error.to_string().contains("selected no subprotocol"),
                "{error}"
            );
        }
    }

    #[test]
    fn the_draft14_alpn_selects_no_version() {
        // Act
        let version = Version::negotiated(
            &NegotiatedProtocol::Quic {
                alpn: "moq-00".to_string(),
            },
            BOTH,
        );

        // Assert
        assert!(version.is_err());
    }

    #[test]
    fn an_endpoint_refuses_a_draft_it_does_not_accept() {
        // Act
        let version = Version::negotiated(
            &NegotiatedProtocol::Quic {
                alpn: "moqt-23".to_string(),
            },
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
            let version = Version::negotiated(&protocol, BOTH);

            // Assert
            assert!(version.is_err(), "{protocol:?}: {version:?}");
        }
    }
}
