use crate::modules::extensions::mutex::lock_ignoring_poison;
use crate::modules::moqt::names::{FullTrackName, TrackNamespace};
pub(crate) mod control_message_decoder;
pub(crate) mod control_message_receive_task;
pub(crate) mod error_codes;
pub(crate) mod objects;
pub(crate) mod received_message;
pub(crate) mod setup;

use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::BytesMut;

use crate::{
    RequestFailure, Subscriber,
    modules::{
        executor,
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::{
                    control_message_type::ControlMessageType,
                    messages::{
                        fetch_cancel::FetchCancel, max_request_id::MaxRequestId,
                        publish_done::PublishDone,
                        publish_namespace_cancel::PublishNamespaceCancel,
                        publish_namespace_done::PublishNamespaceDone, request_error::RequestError,
                        requests_blocked::RequestsBlocked, subscribe_update::SubscribeUpdate,
                        unsubscribe::Unsubscribe, unsubscribe_namespace::UnsubscribeNamespace,
                    },
                },
                enums::{RequestId, ResponseMessage},
                error_codes::{PublishDoneCode, RequestKind},
            },
            data_plane::stream::{bi_stream_sender::BiStreamSender, stream_sender::QueuedMessage},
            domains::{connection::Connection, session_context::SessionContext},
            version::{
                self, Notification, OutgoingRequest, OutgoingResponse, RequestIdReservation,
                track_subscriptions::{self, TrackSubscriptions},
            },
        },
        transport::transport_send_stream::TransportSendError,
    },
};

pub(super) const REQUEST_ID_WINDOW: RequestId = 1000;

const MAX_ABANDONED_REQUESTS: usize = 100;

/// A request of the peer's that is open: it holds one of the Request IDs the
/// peer may have open at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PeerRequest {
    Subscribe,
    Publish,
    Fetch,
    TrackStatus,
    PublishNamespace(TrackNamespace),
    SubscribeNamespace(TrackNamespace),
}

#[derive(Debug)]
enum LateResponseAction {
    Discard,
    Unsubscribe,
    Unsubscribed,
    UnsubscribeNamespace { namespace: TrackNamespace },
    PublishNamespaceDone { namespace: TrackNamespace },
    PublishDone,
    FetchCancel,
}

enum Entry {
    Waiting {
        sender: tokio::sync::oneshot::Sender<Option<ReceivedResponse>>,
        on_late_response: LateResponseAction,
    },
    Abandoned(LateResponseAction),
}

enum InflightRequests {
    Open(HashMap<RequestId, Entry>),
    Closed,
}

impl Default for InflightRequests {
    fn default() -> Self {
        Self::Open(HashMap::new())
    }
}

impl InflightRequests {
    fn register(&mut self, request_id: RequestId, entry: Entry) {
        if let Self::Open(requests) = self {
            requests.insert(request_id, entry);
        }
    }

    fn take(&mut self, request_id: RequestId) -> Option<Entry> {
        match self {
            Self::Open(requests) => requests.remove(&request_id),
            Self::Closed => None,
        }
    }

    fn abandon(&mut self, request_id: RequestId) -> Option<bool> {
        let Self::Open(requests) = self else {
            return None;
        };
        let entry = requests.get_mut(&request_id)?;
        let Entry::Waiting {
            on_late_response, ..
        } = entry
        else {
            return None;
        };
        let action = std::mem::replace(on_late_response, LateResponseAction::Discard);
        *entry = Entry::Abandoned(action);
        let abandoned = requests
            .values()
            .filter(|entry| {
                matches!(entry, Entry::Abandoned(action)
                    if !matches!(action, LateResponseAction::Unsubscribed))
            })
            .count();
        Some(abandoned > MAX_ABANDONED_REQUESTS)
    }

    fn close(&mut self) {
        *self = Self::Closed;
    }
}

struct OutgoingRequestIds {
    next: RequestId,
    blocked: Option<RequestId>,
}

impl OutgoingRequestIds {
    fn block_on(&mut self, limit: RequestId) -> bool {
        self.blocked.replace(limit) != Some(limit)
    }
}

pub(super) struct RequestIdViolation {
    pub(super) code: TerminationErrorCode,
    pub(super) reason: &'static str,
}

pub(crate) struct ControlChannel {
    send_stream: BiStreamSender,
    request_ids: tokio::sync::Mutex<OutgoingRequestIds>,
    peer_request_id_limit: tokio::sync::watch::Sender<RequestId>,
    next_peer_request_id: AtomicU64,
    /// The Maximum Request ID the peer may use, written under the
    /// `open_peer_requests` lock.
    request_id_limit: AtomicU64,
    open_peer_requests: std::sync::Mutex<HashMap<RequestId, PeerRequest>>,
    allowed_open_peer_requests: AtomicU64,
    /// Held while MAX_REQUEST_ID is queued, so the values go out increasing.
    max_request_id_sent: tokio::sync::Mutex<RequestId>,
    #[cfg(test)]
    test_request_id_window: AtomicU64,
    pub(super) written_request_id_end: AtomicU64,
    inflight_requests: Arc<std::sync::Mutex<InflightRequests>>,
    subscriptions: Arc<std::sync::Mutex<TrackSubscriptions>>,
    pub(super) peer_reads_trace_context: bool,
}

impl ControlChannel {
    fn new(
        send_stream: BiStreamSender,
        first_request_id: RequestId,
        peer_request_id_limit: RequestId,
        peer_reads_trace_context: bool,
        allowed_open_peer_requests: u64,
    ) -> Self {
        Self {
            send_stream,
            request_ids: tokio::sync::Mutex::new(OutgoingRequestIds {
                next: first_request_id,
                blocked: None,
            }),
            peer_request_id_limit: tokio::sync::watch::Sender::new(peer_request_id_limit),
            next_peer_request_id: AtomicU64::new(first_request_id ^ 1),
            request_id_limit: AtomicU64::new(REQUEST_ID_WINDOW),
            open_peer_requests: std::sync::Mutex::default(),
            allowed_open_peer_requests: AtomicU64::new(allowed_open_peer_requests),
            max_request_id_sent: tokio::sync::Mutex::new(REQUEST_ID_WINDOW),
            #[cfg(test)]
            test_request_id_window: AtomicU64::new(REQUEST_ID_WINDOW),
            written_request_id_end: AtomicU64::new(first_request_id),
            inflight_requests: Arc::default(),
            subscriptions: Arc::default(),
            peer_reads_trace_context,
        }
    }

    pub(super) fn carry_control_messages_of(&self, connection: Weak<Connection>) {
        self.send_stream.carry_control_messages_of(connection);
    }

    fn of(connection: &Connection) -> &Self {
        let version::ControlChannel::Draft14(channel) = &connection.control else {
            unreachable!("draft-14 tasks run only on draft-14 connections")
        };
        channel
    }

    fn subscriptions(&self) -> std::sync::MutexGuard<'_, TrackSubscriptions> {
        self.subscriptions
            .lock()
            .expect("track subscriptions poisoned")
    }

    pub(super) fn reserve_sent_track(
        &self,
        request: track_subscriptions::SubscriptionRequest,
        track: FullTrackName,
    ) {
        self.subscriptions().reserve(request, track);
    }

    pub(super) fn release_sent_track(
        &self,
        request: track_subscriptions::SubscriptionRequest,
        track: &FullTrackName,
    ) {
        self.subscriptions().release(request, track);
    }

    pub(super) async fn reserve_request_id(
        &self,
    ) -> Result<RequestIdReservation<'_>, RequestFailure> {
        executor::timeout(
            version::CONTROL_MESSAGE_RESPONSE_TIMEOUT,
            self.wait_for_request_id(),
        )
        .await
        .map_err(|()| RequestFailure::Timeout)
    }

    fn request_id_has_existed(&self, request_id: RequestId) -> bool {
        let next = if request_id % 2 == self.next_peer_request_id.load(Ordering::Relaxed) % 2 {
            &self.next_peer_request_id
        } else {
            &self.written_request_id_end
        };
        request_id < next.load(Ordering::Relaxed)
    }

    async fn wait_for_request_id(&self) -> RequestIdReservation<'_> {
        let mut request_ids = self.request_ids.lock().await;
        let mut peer_request_id_limit = self.peer_request_id_limit.subscribe();
        loop {
            let limit = *peer_request_id_limit.borrow_and_update();
            if request_ids.next < limit {
                break;
            }
            if request_ids.block_on(limit) {
                tracing::debug!(
                    maximum_request_id = limit,
                    "requests blocked by the peer's Maximum Request ID"
                );
                let blocked = Notification::RequestsBlocked(RequestsBlocked::new(limit));
                if let Err(error) = self.notify(blocked).await {
                    tracing::debug!(%error, "failed to send REQUESTS_BLOCKED");
                }
            }
            let _ = peer_request_id_limit.changed().await;
        }
        RequestIdReservation(tokio::sync::MutexGuard::map(request_ids, |ids| {
            &mut ids.next
        }))
    }

    fn request_id_window(&self) -> RequestId {
        #[cfg(test)]
        {
            self.test_request_id_window.load(Ordering::Relaxed)
        }
        #[cfg(not(test))]
        {
            REQUEST_ID_WINDOW
        }
    }

    /// `opens` is `None` for SUBSCRIBE_UPDATE, which opens no request.
    fn accept_peer_request_id(
        &self,
        request_id: RequestId,
        opens: Option<PeerRequest>,
    ) -> Result<(), RequestIdViolation> {
        let invalid = |reason| RequestIdViolation {
            code: TerminationErrorCode::InvalidRequestId,
            reason,
        };
        let mut open = self.open_peer_requests();
        let next = self.next_peer_request_id.load(Ordering::Relaxed);
        if request_id % 2 != next % 2 {
            return Err(invalid("Request ID has the parity of the other endpoint"));
        }
        let limit = self.request_id_limit.load(Ordering::Relaxed);
        if request_id >= limit {
            return Err(RequestIdViolation {
                code: TerminationErrorCode::TooManyRequests,
                reason: "Request ID reaches the Maximum Request ID",
            });
        }
        if request_id != next {
            return Err(invalid("Request ID is not the next expected one"));
        }
        self.next_peer_request_id
            .store(request_id + 2, Ordering::Relaxed);
        if let Some(opens) = opens {
            open.insert(request_id, opens);
        }
        self.raise_request_id_limit(&open);
        Ok(())
    }

    fn open_peer_requests(&self) -> std::sync::MutexGuard<'_, HashMap<RequestId, PeerRequest>> {
        lock_ignoring_poison(&self.open_peer_requests)
    }

    /// Offers the peer as many Request IDs as it may still open, at most a
    /// window of them, once that raises the limit by half a window or the
    /// peer has none left. The limit never goes down (§9.5).
    fn raise_request_id_limit(&self, open: &HashMap<RequestId, PeerRequest>) {
        let next = self.next_peer_request_id.load(Ordering::Relaxed);
        let limit = self.request_id_limit.load(Ordering::Relaxed);
        let allowed = self.allowed_open_peer_requests.load(Ordering::Relaxed);
        let window = self.request_id_window().min(allowed.saturating_mul(2));
        let free = allowed.saturating_sub(open.len() as u64);
        let offered = next + free.saturating_mul(2).min(window);
        if offered > limit && (offered - limit >= window / 2 || next >= limit) {
            self.request_id_limit.store(offered, Ordering::Relaxed);
        }
    }

    /// Ends the peer's request `request_id` if it is open and of a kind the
    /// message can end.
    pub(super) fn end_peer_request(
        &self,
        request_id: RequestId,
        is: impl FnOnce(&PeerRequest) -> bool,
    ) {
        let mut open = self.open_peer_requests();
        if open.get(&request_id).is_some_and(is) {
            open.remove(&request_id);
            self.raise_request_id_limit(&open);
        }
    }

    /// Ends every request of the peer's equal to `ended`, for the messages
    /// that name a namespace instead of a Request ID.
    pub(super) fn end_peer_requests(&self, ended: &PeerRequest) {
        let mut open = self.open_peer_requests();
        open.retain(|_, request| request != ended);
        self.raise_request_id_limit(&open);
    }

    pub(super) async fn end_peer_fetch(&self, request_id: RequestId) {
        self.end_peer_request(request_id, |request| *request == PeerRequest::Fetch);
        self.send_max_request_id().await;
    }

    /// Sends MAX_REQUEST_ID when the limit rose since the peer was last told.
    pub(super) async fn send_max_request_id(&self) {
        let mut sent = self.max_request_id_sent.lock().await;
        let limit = self.request_id_limit.load(Ordering::Relaxed);
        if limit <= *sent {
            return;
        }
        tracing::debug!(
            maximum_request_id = limit,
            "raising the peer's Maximum Request ID"
        );
        let queued = match MaxRequestId::new(limit).encode() {
            Ok(payload) => {
                self.send_stream
                    .queue(ControlMessageType::MaxRequestId, payload)
                    .await
            }
            Err(error) => Err(encode_error(error)),
        };
        let written = match queued {
            Ok(queued) => {
                // `write` completes even if this future is dropped, so `sent`
                // is updated before awaiting it.
                let write = queued.write();
                *sent = limit;
                write.await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = written {
            tracing::debug!(%error, "failed to send MAX_REQUEST_ID");
        }
    }

    fn raise_peer_request_id_limit(&self, limit: RequestId) -> Result<(), &'static str> {
        let raised = self.peer_request_id_limit.send_if_modified(|current| {
            let raised = limit > *current;
            if raised {
                *current = limit;
            }
            raised
        });
        raised
            .then_some(())
            .ok_or("MAX_REQUEST_ID does not increase the Maximum Request ID")
    }

    pub(super) async fn send_request(
        &self,
        connection: &Arc<Connection>,
        mut reservation: RequestIdReservation<'_>,
        request: OutgoingRequest,
    ) -> Result<PendingResponse, RequestFailure> {
        let subscription = request.subscription();
        let (request_id, message_type, payload, on_late_response) = match request {
            OutgoingRequest::Subscribe(subscribe) => (
                subscribe.request_id,
                ControlMessageType::Subscribe,
                subscribe.encode(),
                LateResponseAction::Unsubscribe,
            ),
            OutgoingRequest::TrackStatus(track_status) => (
                track_status.request_id,
                ControlMessageType::TrackStatus,
                track_status.encode(),
                LateResponseAction::Discard,
            ),
            OutgoingRequest::Fetch(fetch) => (
                fetch.request_id,
                ControlMessageType::Fetch,
                fetch.encode(),
                LateResponseAction::FetchCancel,
            ),
            OutgoingRequest::Publish(publish) => (
                publish.request_id,
                ControlMessageType::Publish,
                publish.encode(),
                LateResponseAction::PublishDone,
            ),
            OutgoingRequest::PublishNamespace(publish_namespace)
            | OutgoingRequest::SubscribedNamespace(publish_namespace) => (
                publish_namespace.request_id,
                ControlMessageType::PublishNamespace,
                publish_namespace.encode(),
                LateResponseAction::PublishNamespaceDone {
                    namespace: publish_namespace.track_namespace,
                },
            ),
            OutgoingRequest::SubscribeNamespace(subscribe_namespace)
            | OutgoingRequest::SubscribeTracks(subscribe_namespace) => (
                subscribe_namespace.request_id,
                ControlMessageType::SubscribeNamespace,
                subscribe_namespace.encode(),
                LateResponseAction::UnsubscribeNamespace {
                    namespace: subscribe_namespace.track_namespace_prefix,
                },
            ),
        };
        let payload = payload
            .map_err(|_| RequestFailure::ProtocolViolation("request could not be encoded"))?;
        debug_assert_eq!(request_id, reservation.request_id());
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut registered = self.register(connection, request_id, sender, on_late_response);
        let queued = self.send_stream.queue(message_type, payload).await?;
        if let Some((subscription, track)) = subscription
            && !self.subscriptions().sent(subscription, request_id, track)
        {
            return Err(RequestFailure::DuplicateSubscription);
        }
        let write = self.write_with_request_id(&mut reservation, queued);
        registered.write = RequestWrite::Sent;
        if let Err(error) = write.await {
            registered.write = RequestWrite::Unsent;
            return Err(error.into());
        }
        Ok(PendingResponse {
            receiver,
            _registered: registered,
        })
    }

    pub(super) async fn send_subscribe_update(
        &self,
        mut reservation: RequestIdReservation<'_>,
        subscribe_update: SubscribeUpdate,
    ) -> Result<(), TransportSendError> {
        debug_assert_eq!(subscribe_update.request_id, reservation.request_id());
        let payload = subscribe_update.encode().map_err(encode_error)?;
        let queued = self
            .send_stream
            .queue(ControlMessageType::SubscribeUpdate, payload)
            .await?;
        self.write_with_request_id(&mut reservation, queued).await
    }

    fn write_with_request_id(
        &self,
        reservation: &mut RequestIdReservation<'_>,
        queued: QueuedMessage,
    ) -> impl Future<Output = Result<(), TransportSendError>> {
        let RequestIdReservation(next_request_id) = reservation;
        **next_request_id += 2;
        self.written_request_id_end
            .store(**next_request_id, Ordering::Relaxed);
        queued.write()
    }

    pub(super) async fn respond(
        &self,
        response: OutgoingResponse,
    ) -> Result<(), TransportSendError> {
        let (message_type, payload) = match response {
            OutgoingResponse::SubscribeOk(ok) => (ControlMessageType::SubscribeOk, ok.encode()),
            OutgoingResponse::TrackStatusOk(ok) => {
                self.end_peer_request(ok.request_id, |_| true);
                (ControlMessageType::TrackStatusOk, ok.encode())
            }
            OutgoingResponse::PublishOk(ok) => (ControlMessageType::PublishOk, ok.encode()),
            OutgoingResponse::FetchOk(ok) => (ControlMessageType::FetchOk, ok.encode()),
            OutgoingResponse::PublishNamespaceOk(ok) => {
                (ControlMessageType::PublishNamespaceOk, ok.encode())
            }
            OutgoingResponse::SubscribeNamespaceOk(ok) => {
                (ControlMessageType::SubscribeNamespaceOk, ok.encode())
            }
            OutgoingResponse::Error {
                kind,
                request_id,
                code,
                reason_phrase,
                redirect: _,
            } => {
                self.subscription_ended(request_id);
                self.end_peer_request(request_id, |_| true);
                let error = RequestError {
                    request_id,
                    error_code: error_codes::request_error_code_to_wire(code, kind),
                    reason_phrase,
                };
                (error_message_type(kind), error.encode())
            }
        };
        let sent = self.send_answer(message_type, payload).await;
        self.send_max_request_id().await;
        sent
    }

    pub(super) async fn notify(
        &self,
        notification: Notification,
    ) -> Result<(), TransportSendError> {
        let (message_type, payload) = match notification {
            Notification::Unsubscribe(m) => {
                self.subscription_ended(m.request_id);
                self.end_peer_request(m.request_id, |request| *request == PeerRequest::Publish);
                (ControlMessageType::UnSubscribe, m.encode())
            }
            Notification::PublishDone {
                request_id,
                code,
                stream_count,
                reason,
            } => {
                self.subscription_ended(request_id);
                self.end_peer_request(request_id, |request| *request == PeerRequest::Subscribe);
                let publish_done = PublishDone::new(
                    request_id,
                    error_codes::publish_done_code_to_wire(code),
                    stream_count,
                    reason,
                );
                (ControlMessageType::PublishDone, publish_done.encode())
            }
            Notification::FetchCancel(m) => (ControlMessageType::FetchCancel, m.encode()),
            Notification::PublishNamespaceDone(m) => {
                (ControlMessageType::PublishNamespaceDone, m.encode())
            }
            Notification::PublishNamespaceCancel {
                namespace,
                code,
                reason,
            } => {
                self.end_peer_requests(&PeerRequest::PublishNamespace(namespace.clone()));
                let cancel = PublishNamespaceCancel::new(
                    namespace,
                    error_codes::request_error_code_to_wire(code, RequestKind::PublishNamespace),
                    reason,
                );
                (ControlMessageType::PublishNamespaceCancel, cancel.encode())
            }
            Notification::GoAway(m) => (ControlMessageType::GoAway, m.encode()),
            Notification::RequestsBlocked(m) => (ControlMessageType::RequestsBlocked, m.encode()),
        };
        let sent = self.send_answer(message_type, payload).await;
        self.send_max_request_id().await;
        sent
    }

    pub(super) async fn unsubscribe_namespace(
        &self,
        track_namespace_prefix: TrackNamespace,
    ) -> Result<(), TransportSendError> {
        let result = self
            .send_answer(
                ControlMessageType::UnSubscribeNamespace,
                UnsubscribeNamespace::new(track_namespace_prefix).encode(),
            )
            .await;
        match result {
            Err(TransportSendError::ConnectionLost { .. }) => Ok(()),
            result => result,
        }
    }

    async fn send_answer(
        &self,
        message_type: ControlMessageType,
        payload: anyhow::Result<BytesMut>,
    ) -> Result<(), TransportSendError> {
        let payload = payload.map_err(|error| {
            tracing::warn!(
                ?message_type,
                %error,
                "control message not sent: draft-14 cannot carry its values"
            );
            encode_error(error)
        })?;
        self.send_stream.send(message_type, payload).await
    }

    fn register(
        &self,
        connection: &Arc<Connection>,
        request_id: RequestId,
        sender: tokio::sync::oneshot::Sender<Option<ReceivedResponse>>,
        on_late_response: LateResponseAction,
    ) -> RegisteredSender {
        self.inflight_requests
            .lock()
            .expect("inflight_requests poisoned")
            .register(
                request_id,
                Entry::Waiting {
                    sender,
                    on_late_response,
                },
            );
        RegisteredSender {
            inflight_requests: self.inflight_requests.clone(),
            subscriptions: self.subscriptions.clone(),
            connection: Arc::downgrade(connection),
            request_id,
            write: RequestWrite::Unsent,
        }
    }

    pub(super) fn subscription_ended(&self, request_id: RequestId) {
        self.subscriptions().ended(request_id);
    }

    pub(super) async fn withdraw_replaced_subscribe(
        &self,
        request_id: RequestId,
        track: &FullTrackName,
    ) {
        let entry = {
            let mut inflight = self
                .inflight_requests
                .lock()
                .expect("inflight_requests poisoned");
            let entry = inflight.take(request_id);
            inflight.register(
                request_id,
                Entry::Abandoned(LateResponseAction::Unsubscribed),
            );
            entry
        };
        if let Some(Entry::Waiting { sender, .. }) = entry {
            let _ = sender.send(None);
        }
        track_subscriptions::log_withdrawn(request_id, track);
        let unsubscribe = Notification::Unsubscribe(Unsubscribe { request_id });
        if let Err(error) = self.notify(unsubscribe).await {
            tracing::debug!(request_id, %error, "failed to send UNSUBSCRIBE");
        }
    }

    #[cfg(test)]
    pub(super) fn forget_track_subscriptions(&self) {
        self.subscriptions().clear();
    }

    #[cfg(test)]
    pub(super) async fn hold_send_stream(
        &self,
    ) -> tokio::sync::MutexGuard<'_, crate::modules::transport::transport_connection::BoxedSendStream>
    {
        self.send_stream.hold().await
    }

    #[cfg(test)]
    pub(super) fn awaits_response(&self, request_id: RequestId) -> bool {
        let inflight = self
            .inflight_requests
            .lock()
            .expect("inflight_requests poisoned");
        matches!(&*inflight, InflightRequests::Open(requests) if requests.contains_key(&request_id))
    }

    fn take_inflight_request(&self, request_id: RequestId) -> Option<Entry> {
        self.inflight_requests
            .lock()
            .expect("inflight_requests poisoned")
            .take(request_id)
    }

    fn fail_inflight_requests_on_drop(&self) -> FailInflightRequests {
        FailInflightRequests {
            inflight_requests: self.inflight_requests.clone(),
            peer_request_id_limit: self.peer_request_id_limit.clone(),
        }
    }
}

/// Owned by the control message receive task, so the requests awaiting a
/// response, and those waiting for a Request ID, fail with `SessionClosed`
/// however the task ends, an abort included. It holds no `Connection`, which
/// the abort may drop first.
struct FailInflightRequests {
    inflight_requests: Arc<std::sync::Mutex<InflightRequests>>,
    peer_request_id_limit: tokio::sync::watch::Sender<RequestId>,
}

impl Drop for FailInflightRequests {
    fn drop(&mut self) {
        if let Ok(mut inflight) = self.inflight_requests.lock() {
            inflight.close();
        }
        self.peer_request_id_limit.send_replace(RequestId::MAX);
    }
}

fn encode_error(source: anyhow::Error) -> TransportSendError {
    TransportSendError::Unencodable { source }
}

fn error_message_type(kind: RequestKind) -> ControlMessageType {
    match kind {
        RequestKind::Subscribe => ControlMessageType::SubscribeError,
        RequestKind::Publish => ControlMessageType::PublishError,
        RequestKind::Fetch => ControlMessageType::FetchError,
        RequestKind::TrackStatus => ControlMessageType::TrackStatusError,
        RequestKind::PublishNamespace => ControlMessageType::PublishNamespaceError,
        RequestKind::SubscribeNamespace => ControlMessageType::SubscribeNamespaceError,
    }
}

struct RegisteredSender {
    inflight_requests: Arc<std::sync::Mutex<InflightRequests>>,
    subscriptions: Arc<std::sync::Mutex<TrackSubscriptions>>,
    connection: Weak<Connection>,
    request_id: RequestId,
    write: RequestWrite,
}

enum RequestWrite {
    Unsent,
    Sent,
}

impl Drop for RegisteredSender {
    fn drop(&mut self) {
        let Ok(mut inflight) = self.inflight_requests.lock() else {
            return;
        };
        let abandoned = match self.write {
            RequestWrite::Unsent => {
                inflight.take(self.request_id);
                Some(false)
            }
            RequestWrite::Sent => inflight.abandon(self.request_id),
        };
        drop(inflight);
        let Some(too_many) = abandoned else {
            return;
        };
        if let Ok(mut subscriptions) = self.subscriptions.lock() {
            subscriptions.ended(self.request_id);
        }
        if too_many && let Some(connection) = self.connection.upgrade() {
            tracing::error!(
                request_id = self.request_id,
                "the peer left too many requests unanswered; closing session"
            );
            connection.close(
                TerminationErrorCode::ControlMessageTimeout,
                "too many requests unanswered",
            );
        }
    }
}

pub(crate) struct PendingResponse {
    receiver: tokio::sync::oneshot::Receiver<Option<ReceivedResponse>>,
    _registered: RegisteredSender,
}

impl PendingResponse {
    pub(super) async fn response(self) -> Result<ReceivedResponse, RequestFailure> {
        version::await_answer(self.receiver).await
    }
}

pub(crate) struct ReceivedResponse {
    unaccepted: Option<UnacceptedResponse>,
    _handed_over: tokio::sync::oneshot::Sender<()>,
}

struct UnacceptedResponse {
    message: ResponseMessage,
    session: Weak<SessionContext>,
    connection: Weak<Connection>,
    request_id: RequestId,
    action: LateResponseAction,
}

impl ReceivedResponse {
    fn new(
        message: ResponseMessage,
        session: &Arc<SessionContext>,
        connection: &Arc<Connection>,
        request_id: RequestId,
        action: LateResponseAction,
        handed_over: tokio::sync::oneshot::Sender<()>,
    ) -> Self {
        Self {
            unaccepted: Some(UnacceptedResponse {
                message,
                session: Arc::downgrade(session),
                connection: Arc::downgrade(connection),
                request_id,
                action,
            }),
            _handed_over: handed_over,
        }
    }

    // Only `accept` and `drop` take the response, and both consume `self`.
    pub(super) fn message(&self) -> &ResponseMessage {
        &self
            .unaccepted
            .as_ref()
            .expect("taken only on consume")
            .message
    }

    pub(super) fn accept(mut self) -> ResponseMessage {
        self.unaccepted
            .take()
            .expect("taken only on consume")
            .message
    }
}

impl Drop for ReceivedResponse {
    fn drop(&mut self) {
        let Some(unaccepted) = self.unaccepted.take() else {
            return;
        };
        let (Some(session), Some(connection)) = (
            unaccepted.session.upgrade(),
            unaccepted.connection.upgrade(),
        ) else {
            return;
        };
        executor::try_spawn("Abandoned Response Withdrawal", async move {
            handle_late_response(
                &session,
                &connection,
                unaccepted.request_id,
                unaccepted.action,
                unaccepted.message,
            )
            .await;
        });
    }
}

async fn handle_late_response(
    session: &Arc<SessionContext>,
    connection: &Arc<Connection>,
    request_id: RequestId,
    action: LateResponseAction,
    response: ResponseMessage,
) {
    let channel = ControlChannel::of(connection);
    let send_result = match &response {
        ResponseMessage::SubscribeOk(subscribe_ok) => match &action {
            LateResponseAction::Unsubscribe => {
                tracing::warn!(
                    request_id,
                    "SUBSCRIBE_OK of an abandoned request; sending UNSUBSCRIBE"
                );
                session
                    .cancel_unclaimed_track_alias(connection, subscribe_ok.track_alias)
                    .await;
                session.cancel_subscription(connection, request_id).await;
                channel
                    .notify(Notification::Unsubscribe(Unsubscribe { request_id }))
                    .await
            }
            LateResponseAction::Unsubscribed => {
                session
                    .cancel_unclaimed_track_alias(connection, subscribe_ok.track_alias)
                    .await;
                discard_withdrawn_subscribe_answer(request_id, &response)
            }
            _ => close_on_mismatched_late_response(connection, request_id, &response),
        },
        ResponseMessage::SubscribeNameSpaceOk => match action {
            LateResponseAction::UnsubscribeNamespace { namespace } => {
                tracing::warn!(
                    request_id,
                    "SUBSCRIBE_NAMESPACE_OK of an abandoned request; withdrawing it"
                );
                // Spawned: the withdrawal reads `carried`, which a migration
                // may wait to write until a SUBSCRIBE gets its answer from
                // the receive task.
                let subscriber = Subscriber {
                    session: session.clone(),
                };
                let connection = connection.clone();
                executor::try_spawn("withdraw a late SUBSCRIBE_NAMESPACE_OK", async move {
                    if let Err(error) = subscriber
                        .withdraw_late_subscribe_namespace(&connection, request_id, &namespace)
                        .await
                    {
                        tracing::warn!(request_id, %error, "failed to withdraw an abandoned request");
                    }
                });
                Ok(())
            }
            _ => close_on_mismatched_late_response(connection, request_id, &response),
        },
        ResponseMessage::PublishNamespaceOk => match &action {
            LateResponseAction::PublishNamespaceDone { namespace } => {
                tracing::warn!(
                    request_id,
                    "PUBLISH_NAMESPACE_OK of an abandoned request; sending PUBLISH_NAMESPACE_DONE"
                );
                channel
                    .notify(Notification::PublishNamespaceDone(
                        PublishNamespaceDone::new(namespace.clone()),
                    ))
                    .await
            }
            _ => close_on_mismatched_late_response(connection, request_id, &response),
        },
        ResponseMessage::PublishOk(_) => match &action {
            LateResponseAction::PublishDone => {
                tracing::warn!(
                    request_id,
                    "PUBLISH_OK of an abandoned request; sending PUBLISH_DONE"
                );
                channel
                    .notify(Notification::PublishDone {
                        request_id,
                        code: PublishDoneCode::InternalError,
                        stream_count: 0,
                        reason: "publish request abandoned".to_string(),
                    })
                    .await
            }
            _ => close_on_mismatched_late_response(connection, request_id, &response),
        },
        ResponseMessage::FetchOk(_) => match &action {
            LateResponseAction::FetchCancel => {
                tracing::warn!(
                    request_id,
                    "FETCH_OK of an abandoned request; sending FETCH_CANCEL"
                );
                channel
                    .notify(Notification::FetchCancel(FetchCancel::new(request_id)))
                    .await
            }
            _ => close_on_mismatched_late_response(connection, request_id, &response),
        },
        ResponseMessage::TrackStatusOk(_) => match &action {
            LateResponseAction::Discard => discard_late_response(request_id, &response),
            _ => close_on_mismatched_late_response(connection, request_id, &response),
        },
        _ if matches!(action, LateResponseAction::Unsubscribed) => {
            discard_withdrawn_subscribe_answer(request_id, &response)
        }
        _ => discard_late_response(request_id, &response),
    };
    if let Err(error) = send_result {
        tracing::warn!(
            request_id,
            %error,
            "failed to withdraw an abandoned request"
        );
    }
}

fn discard_late_response(
    request_id: RequestId,
    response: &ResponseMessage,
) -> Result<(), TransportSendError> {
    tracing::warn!(
        request_id,
        ?response,
        "discarding the response of an abandoned request"
    );
    Ok(())
}

fn discard_withdrawn_subscribe_answer(
    request_id: RequestId,
    response: &ResponseMessage,
) -> Result<(), TransportSendError> {
    tracing::debug!(
        request_id,
        ?response,
        "discarding the answer to a SUBSCRIBE withdrawn for a PUBLISH"
    );
    Ok(())
}

fn close_on_mismatched_late_response(
    connection: &Connection,
    request_id: RequestId,
    response: &ResponseMessage,
) -> Result<(), TransportSendError> {
    tracing::error!(
        request_id,
        ?response,
        "Protocol violation: response type does not match the request; closing session"
    );
    connection.close_with_error(
        TerminationErrorCode::ProtocolViolation,
        "response type does not match the request",
    );
    Ok(())
}

#[cfg(test)]
mod model_based_tests;
#[cfg(test)]
mod open_request_tests;

#[cfg(test)]
mod tests {
    use crate::modules::moqt::names::{TrackName, TrackNamespace};
    use std::{
        pin::Pin,
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

    use tokio::sync::mpsc::error::TryRecvError;

    use futures::FutureExt;

    use super::{
        ControlChannel, InflightRequests, LateResponseAction, MAX_ABANDONED_REQUESTS,
        OutgoingRequest, OutgoingResponse, REQUEST_ID_WINDOW, RequestIdReservation,
        handle_late_response,
    };
    use crate::{
        RequestFailure, Session, SessionEvent, TransportSendError,
        fetch::FetchOption,
        modules::{
            moqt::{
                control_plane::{
                    control_messages::control_message_type::ControlMessageType,
                    control_messages::messages::{
                        fetch_ok::FetchOk,
                        max_request_id::MaxRequestId,
                        parameters::{content_exists::ContentExists, filter_type::FilterType},
                        publish_ok::PublishOk,
                        subscribe::Subscribe,
                        subscribe_namespace::SubscribeNamespace,
                        subscribe_ok::SubscribeOk,
                        subscribe_update::SubscribeUpdate,
                    },
                    enums::ResponseMessage,
                },
                data_plane::stream::bi_stream_sender::BiStreamSender,
                domains::{
                    connection::{Connection, IncomingObjectNotification},
                    session_events::MAX_UNREAD_EVENTS,
                },
                version::Version,
            },
            test_support::{
                DISCONNECT_TIMEOUT, HANDSHAKE_TIMEOUT, StallingSendStream, accept_publish,
                connected_sessions, next_event, notify_datagram, register_and_take_data_receiver,
                spawn_connected_native_sessions, spawn_connected_native_sessions_following_go_away,
                unread_events_at_the_limit, use_up_bidi_streams, wait_for_control_delivery, within,
            },
        },
        namespace::NamespaceInterest,
        object::{GroupOrder, Location},
        publish::{PublishDoneCode, PublishOption},
        subscribe::{SubscribeOption, TrackStatusHandler},
        wire::encode_control_message,
    };

    const REQUEST_ID: u64 = 1;
    const OTHER_REQUEST_ID: u64 = 3;
    const TRACK_ALIAS: u64 = 5;

    fn subscribe_ok() -> SubscribeOk {
        SubscribeOk {
            request_id: REQUEST_ID,
            track_alias: TRACK_ALIAS,
            expires: 0,
            group_order: GroupOrder::Ascending,
            content_exists: ContentExists::False,
            track_properties: Default::default(),
        }
    }

    fn late_subscribe_ok() -> ResponseMessage {
        ResponseMessage::SubscribeOk(subscribe_ok())
    }

    fn late_track_status_ok() -> ResponseMessage {
        ResponseMessage::TrackStatusOk(subscribe_ok())
    }

    fn late_publish_ok() -> ResponseMessage {
        ResponseMessage::PublishOk(PublishOk {
            request_id: REQUEST_ID,
            forward: true,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            filter_type: FilterType::LargestObject,
            delivery_timeout: None,
            new_group_request: None,
        })
    }

    fn late_fetch_ok() -> ResponseMessage {
        ResponseMessage::FetchOk(FetchOk {
            request_id: REQUEST_ID,
            group_order: GroupOrder::Ascending,
            end_of_track: false,
            end_location: Location {
                group_id: 0,
                object_id: 0,
            },
            track_properties: Default::default(),
        })
    }

    #[tokio::test]
    async fn late_subscribe_ok_drops_the_objects_buffered_for_its_track_alias() {
        // Arrange
        let (_client, server) = spawn_connected_native_sessions("sinks-late-subscribe-ok").await;
        let context = server.subscriber().session;
        notify_datagram(&context, TRACK_ALIAS).await;

        // Act
        handle_late_response(
            &context,
            &context.connection(),
            REQUEST_ID,
            LateResponseAction::Unsubscribe,
            late_subscribe_ok(),
        )
        .await;
        let notification = notify_datagram(&context, TRACK_ALIAS).await;

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::Discarded),
            "{notification:?}"
        );
        let mut receiver =
            register_and_take_data_receiver(&context, OTHER_REQUEST_ID, TRACK_ALIAS).await;
        let received = receiver.try_recv();
        assert!(
            matches!(&received, Err(TryRecvError::Empty)),
            "{received:?}"
        );
    }

    #[tokio::test]
    async fn late_subscribe_ok_keeps_the_receiver_of_another_subscription() {
        // Arrange
        let (_client, server) =
            spawn_connected_native_sessions("sinks-late-subscribe-ok-other").await;
        let context = server.subscriber().session;
        context
            .register_data_receiver(&context.connection(), OTHER_REQUEST_ID, TRACK_ALIAS)
            .await
            .unwrap();

        // Act
        handle_late_response(
            &context,
            &context.connection(),
            REQUEST_ID,
            LateResponseAction::Unsubscribe,
            late_subscribe_ok(),
        )
        .await;
        let notification = notify_datagram(&context, TRACK_ALIAS).await;

        // Assert
        assert!(
            matches!(notification, IncomingObjectNotification::Notified),
            "{notification:?}"
        );
    }

    #[tokio::test]
    async fn late_publish_ok_is_withdrawn_with_publish_done() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("late-publish-ok").await;
        let publisher = server.publisher();
        let context = publisher.session.clone();
        let _unanswered = tokio::spawn(async move {
            publisher
                .publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default(),
                )
                .await
        });
        let SessionEvent::Publish(_) = next_event(&client).await else {
            panic!("expected PUBLISH");
        };

        // Act
        handle_late_response(
            &context,
            &context.connection(),
            REQUEST_ID,
            LateResponseAction::PublishDone,
            late_publish_ok(),
        )
        .await;

        // Assert
        let SessionEvent::PublishDone(publish_done) = next_event(&client).await else {
            panic!("expected PUBLISH_DONE");
        };
        assert_eq!(publish_done.request_id(), REQUEST_ID);
        assert_eq!(publish_done.status_code(), PublishDoneCode::InternalError);
        assert_eq!(publish_done.stream_count(), 0);
    }

    #[tokio::test]
    async fn late_fetch_ok_is_withdrawn_with_fetch_cancel() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("late-fetch-ok").await;
        let context = server.subscriber().session;

        // Act
        handle_late_response(
            &context,
            &context.connection(),
            REQUEST_ID,
            LateResponseAction::FetchCancel,
            late_fetch_ok(),
        )
        .await;

        // Assert
        let SessionEvent::FetchCancel(fetch_cancel) = next_event(&client).await else {
            panic!("expected FETCH_CANCEL");
        };
        assert_eq!(fetch_cancel.request_id(), REQUEST_ID);
    }

    #[tokio::test]
    async fn a_dropped_fetch_is_cancelled_when_its_ok_arrives_late() {
        // Arrange: the requester gives up on the FETCH before any answer
        let (client, server) = spawn_connected_native_sessions("dropped-fetch-late-ok").await;
        let mut subscriber = client.subscriber();
        let fetch = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    Location {
                        group_id: 1,
                        object_id: 0,
                    },
                    FetchOption::default(),
                )
                .await
        });
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };
        let request_id = handler.request_id;
        fetch.abort();
        let _ = fetch.await;

        // Act: the publisher answers FETCH_OK late
        handler
            .ok(
                false,
                Location {
                    group_id: 1,
                    object_id: 0,
                },
            )
            .await
            .unwrap();

        // Assert: draft-14 §9.19, the requester cancels the FETCH it abandoned
        let SessionEvent::FetchCancel(cancel) = next_event(&server).await else {
            panic!("expected FETCH_CANCEL");
        };
        assert_eq!(cancel.request_id(), request_id);
    }

    #[tokio::test]
    async fn late_subscribe_namespace_ok_is_withdrawn_with_unsubscribe_namespace() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("late-subscribe-namespace-ok").await;
        let context = server.subscriber().session;

        // Act
        handle_late_response(
            &context,
            &context.connection(),
            REQUEST_ID,
            LateResponseAction::UnsubscribeNamespace {
                namespace: TrackNamespace::from(["room", "a"]),
            },
            ResponseMessage::SubscribeNameSpaceOk,
        )
        .await;

        // Assert
        let SessionEvent::UnsubscribeNamespace(unsubscribe) = next_event(&client).await else {
            panic!("expected UNSUBSCRIBE_NAMESPACE");
        };
        assert_eq!(
            unsubscribe.track_namespace_prefix,
            TrackNamespace::from(["room", "a"])
        );
        assert_eq!(unsubscribe.request_id, None);
    }

    #[tokio::test]
    async fn late_publish_namespace_ok_is_withdrawn_with_publish_namespace_done() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("late-publish-namespace-ok").await;
        let context = server.publisher().session;

        // Act
        handle_late_response(
            &context,
            &context.connection(),
            REQUEST_ID,
            LateResponseAction::PublishNamespaceDone {
                namespace: TrackNamespace::from(["room", "a"]),
            },
            ResponseMessage::PublishNamespaceOk,
        )
        .await;

        // Assert
        let SessionEvent::PublishNamespaceDone(done) = next_event(&client).await else {
            panic!("expected PUBLISH_NAMESPACE_DONE");
        };
        assert_eq!(done.track_namespace, TrackNamespace::from(["room", "a"]));
    }

    #[tokio::test]
    async fn late_track_status_ok_for_another_request_kind_closes_the_session() {
        // Arrange
        let (_client, server) = spawn_connected_native_sessions("late-track-status-ok").await;
        let context = server.subscriber().session;

        // Act
        handle_late_response(
            &context,
            &context.connection(),
            REQUEST_ID,
            LateResponseAction::Unsubscribe,
            late_track_status_ok(),
        )
        .await;

        // Assert
        let event = within(server.receive_event()).await.unwrap();
        assert!(
            matches!(event, SessionEvent::ProtocolViolation()),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn a_draft14_subscribe_ok_for_a_subscribe_withdrawn_for_a_publish_is_discarded() {
        // Arrange: the peer's PUBLISH of the track crosses this side's pending
        // SUBSCRIBE, which this side withdraws for the PUBLISH
        let (client, server) =
            connected_sessions("draft14-crossed-subscribe-answered", Version::Draft14).await;
        let mut subscriber = client.subscriber();
        let subscribing = tokio::spawn(async move {
            subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(unanswered) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };
        server
            .context()
            .connection()
            .control
            .forget_track_subscriptions();
        let publisher = server.publisher();
        let (published, _accepted) = within(async {
            tokio::join!(
                publisher.publish(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    PublishOption::default()
                ),
                accept_publish(&client)
            )
        })
        .await;
        let withdrawn = within(subscribing).await.unwrap();
        assert!(published.is_ok(), "{published:?}");
        assert!(
            matches!(withdrawn, Err(RequestFailure::Withdrawn)),
            "{withdrawn:?}"
        );

        // Act: the peer answers the SUBSCRIBE that its PUBLISH withdrew
        let answered_alias = unanswered.ok(0, ContentExists::False).await.unwrap();

        // Assert: the answer frees its alias and leaves the session open
        let context = client.subscriber().session;
        let released = within(async {
            loop {
                let notification = notify_datagram(&context, answered_alias).await;
                if matches!(notification, IncomingObjectNotification::Discarded) {
                    break true;
                }
                if client.closed().now_or_never().is_some() {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(released, "the session closed instead of freeing the alias");
        assert!(
            client.closed().now_or_never().is_none(),
            "the session closed"
        );
    }

    #[tokio::test]
    async fn a_draft14_publish_needs_no_stream_so_it_is_never_blocked() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("draft14-publish-not-blocked").await;
        let subscriber = client.subscriber();
        let (subscribed, ()) = tokio::join!(
            subscriber
                .subscribe_namespace(TrackNamespace::from(["live"]), NamespaceInterest::Tracks),
            async {
                let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
                    panic!("expected SUBSCRIBE_NAMESPACE");
                };
                handler.ok().await.unwrap();
            }
        );
        subscribed.unwrap();
        let _streams = use_up_bidi_streams(&server).await;

        // Act
        let publisher = server.publisher();
        let (published, _accepted) = within(async {
            tokio::join!(
                publisher.publish(
                    TrackNamespace::from(["live", "room"]),
                    "video".into(),
                    PublishOption::default()
                ),
                accept_publish(&client)
            )
        })
        .await;

        // Assert: draft-14 §9.13 sends PUBLISH on the control stream and has no PUBLISH_BLOCKED
        assert!(published.is_ok(), "{published:?}");
    }

    pub(super) fn track_status(request_id: u64) -> Subscribe {
        Subscribe {
            request_id,
            track_namespace: TrackNamespace::from(["ns"]),
            track_name: TrackName::from("track"),
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: false,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
        }
    }

    async fn send_track_status(session: &Session, request_id: u64) {
        let connection = session.publisher().session.connection();
        ControlChannel::of(&connection)
            .send_stream
            .send(
                ControlMessageType::TrackStatus,
                track_status(request_id).encode().unwrap(),
            )
            .await
            .unwrap();
    }

    async fn assert_closed_with(session: &Session, code: u32, reason: &str) {
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, session.closed())
            .await
            .unwrap();
        assert_eq!(close.code, Some(code));
        assert_eq!(close.reason, reason);
    }

    async fn assert_closed_with_invalid_request_id(session: &Session, reason: &str) {
        assert_closed_with(session, 0x4, reason).await;
    }

    fn connection_of(session: &Session) -> Arc<Connection> {
        session.publisher().session.connection()
    }

    async fn blocked_reservation(
        channel: &ControlChannel,
    ) -> Pin<Box<impl Future<Output = Result<RequestIdReservation<'_>, RequestFailure>>>> {
        channel.peer_request_id_limit.send_replace(0);
        let mut reservation = Box::pin(channel.reserve_request_id());
        let blocked = tokio::time::timeout(Duration::from_millis(100), &mut reservation).await;
        assert!(blocked.is_err(), "reserved past the peer's limit");
        reservation
    }

    #[tokio::test]
    async fn request_id_reservation_times_out_when_peer_does_not_raise_limit() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("request-id-timeout").await;
        let connection = connection_of(&client);
        let channel = ControlChannel::of(&connection);
        channel.peer_request_id_limit.send_replace(0);
        tokio::time::pause();

        // Act
        let result = channel.reserve_request_id().await;

        // Assert
        assert!(matches!(result, Err(RequestFailure::Timeout)));
    }

    async fn receive_track_status(session: &Session) -> TrackStatusHandler {
        let event = next_event(session).await;
        let SessionEvent::TrackStatus(handler) = event else {
            panic!("expected TRACK_STATUS, got {event:?}");
        };
        handler
    }

    async fn abandon_requests(session: &Session, count: usize) {
        let connection = connection_of(session);
        let channel = ControlChannel::of(&connection);
        for _ in 0..count {
            let reservation = channel.reserve_request_id().await.unwrap();
            let request = OutgoingRequest::TrackStatus(track_status(reservation.request_id()));
            drop(
                channel
                    .send_request(&connection, reservation, request)
                    .await
                    .unwrap(),
            );
        }
    }

    #[tokio::test]
    async fn abandoned_requests_up_to_the_limit_keep_the_session_open() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("abandoned-within-limit").await;

        // Act
        abandon_requests(&client, MAX_ABANDONED_REQUESTS).await;
        let closed = tokio::time::timeout(Duration::from_millis(200), client.closed()).await;

        // Assert
        assert!(closed.is_err(), "the session closed: {closed:?}");
    }

    #[tokio::test]
    async fn a_late_response_frees_its_place_under_the_limit() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("abandoned-answered").await;
        abandon_requests(&client, MAX_ABANDONED_REQUESTS).await;
        let connection = connection_of(&client);
        let inflight_requests = ControlChannel::of(&connection).inflight_requests.clone();

        // Act: dropping the handler answers the first request late
        drop(receive_track_status(&server).await);
        within(async {
            while matches!(
                &*inflight_requests.lock().unwrap(),
                InflightRequests::Open(requests) if requests.len() == MAX_ABANDONED_REQUESTS
            ) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        abandon_requests(&client, 1).await;
        let closed = tokio::time::timeout(Duration::from_millis(200), client.closed()).await;

        // Assert
        assert!(closed.is_err(), "the session closed: {closed:?}");
    }

    #[tokio::test]
    async fn a_request_abandoned_past_the_limit_closes_the_session() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("abandoned-past-limit").await;
        abandon_requests(&client, MAX_ABANDONED_REQUESTS).await;

        // Act
        abandon_requests(&client, 1).await;

        // Assert: 0x11 is CONTROL_MESSAGE_TIMEOUT (§13.1.1)
        assert_closed_with(&server, 0x11, "too many requests unanswered").await;
    }

    #[tokio::test]
    async fn request_dropped_before_it_is_written_leaves_its_request_id_unused() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("request-id-dropped-send").await;
        let connection = connection_of(&client);
        let channel = ControlChannel::of(&connection);
        let _held_stream = channel.send_stream.hold().await;
        let reservation = channel.reserve_request_id().await.unwrap();
        let request = OutgoingRequest::TrackStatus(track_status(reservation.request_id()));

        // Act
        let send = channel
            .send_request(&connection, reservation, request)
            .now_or_never();

        // Assert
        assert!(send.is_none(), "wrote past the held control stream");
        let next = channel.reserve_request_id().await.unwrap();
        assert_eq!(next.request_id(), 0);
    }

    #[tokio::test]
    async fn a_subscribed_namespace_goes_as_publish_namespace() {
        // Arrange
        let (client, server) =
            connected_sessions("draft14-subscribed-namespace", Version::Draft14).await;

        // Act
        let sent = server
            .publisher()
            .begin_publish_subscribed_namespace(TrackNamespace::from(["live", "room"]))
            .await;
        let announced = next_event(&client).await;

        // Assert: draft-14 has no NAMESPACE on a subscription
        assert!(sent.is_ok());
        let SessionEvent::PublishNamespace(announced) = announced else {
            panic!("expected PUBLISH_NAMESPACE, got {announced:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["live", "room"])
        );
    }

    #[tokio::test]
    async fn request_dropped_before_it_is_written_is_not_counted_as_abandoned() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("request-unsent-dropped").await;
        let connection = connection_of(&client);
        let channel = ControlChannel::of(&connection);
        let held_stream = channel.send_stream.hold().await;
        let reservation = channel.reserve_request_id().await.unwrap();
        let request = OutgoingRequest::TrackStatus(track_status(reservation.request_id()));

        // Act
        let send = channel
            .send_request(&connection, reservation, request)
            .now_or_never();
        drop(held_stream);

        // Assert
        assert!(send.is_none(), "wrote past the held control stream");
        let inflight = channel.inflight_requests.lock().unwrap();
        assert!(
            matches!(&*inflight, InflightRequests::Open(requests) if requests.is_empty()),
            "an unsent request stayed registered"
        );
    }

    #[tokio::test]
    async fn a_request_cancelled_mid_write_is_written_whole_and_uses_its_request_id() {
        // Arrange
        let stream = StallingSendStream::default();
        let channel = ControlChannel::new(
            BiStreamSender::new(Box::new(stream.clone())),
            0,
            REQUEST_ID_WINDOW,
            false,
            REQUEST_ID_WINDOW,
        );
        let reservation = channel.reserve_request_id().await.unwrap();
        let update = SubscribeUpdate {
            request_id: reservation.request_id(),
            subscription_request_id: REQUEST_ID,
            start_location: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group: 0,
            subscriber_priority: 128,
            forward: true,
            authorization_tokens: vec![],
            delivery_timeout: None,
            new_group_request: None,
        };
        let message = encode_control_message(
            ControlMessageType::SubscribeUpdate,
            update.encode().unwrap(),
        )
        .unwrap();
        let mut send = Box::pin(channel.send_subscribe_update(reservation, update));
        tokio::select! {
            _ = &mut send => panic!("wrote past the stalled stream"),
            () = stream.half_written.notified() => {}
        }

        // Act
        drop(send);
        stream.release.notify_one();

        // Assert
        let next = within(channel.reserve_request_id()).await.unwrap();
        assert_eq!(next.request_id(), 2);
        drop(within(channel.send_stream.hold()).await);
        assert_eq!(*stream.written.lock().unwrap(), message[..]);
    }

    #[tokio::test]
    async fn a_request_with_a_namespace_of_no_fields_fails_and_leaves_its_request_id_unused() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("namespace-of-no-fields").await;
        let connection = connection_of(&client);
        let channel = ControlChannel::of(&connection);
        let reservation = channel.reserve_request_id().await.unwrap();
        let request = OutgoingRequest::SubscribeNamespace(SubscribeNamespace {
            request_id: reservation.request_id(),
            track_namespace_prefix: TrackNamespace::default(),
            authorization_token: vec![],
            trace_context: None,
        });

        // Act
        let refused = channel
            .send_request(&connection, reservation, request)
            .await;

        // Assert
        assert!(
            matches!(refused, Err(RequestFailure::ProtocolViolation(_))),
            "{:?}",
            refused.err()
        );
        let next = channel.reserve_request_id().await.unwrap();
        assert_eq!(next.request_id(), 0);
    }

    #[tokio::test]
    async fn a_subscribe_namespace_to_the_empty_prefix_fails() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("empty-namespace-prefix").await;

        // Act
        let refused = client
            .subscriber()
            .subscribe_namespace(TrackNamespace::default(), NamespaceInterest::Namespaces)
            .await;

        // Assert: draft-14 §2.4.1 has 1 to 32 fields
        assert!(
            matches!(refused, Err(RequestFailure::ProtocolViolation(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_request_with_a_full_track_name_of_4097_bytes_fails_and_leaves_its_request_id_unused()
    {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("full-track-name-4097").await;
        let connection = connection_of(&client);
        let channel = ControlChannel::of(&connection);
        let reservation = channel.reserve_request_id().await.unwrap();
        let request = OutgoingRequest::Subscribe(Subscribe {
            track_namespace: TrackNamespace::from(["n".repeat(4000)]),
            track_name: TrackName::from("t".repeat(97)),
            ..track_status(reservation.request_id())
        });

        // Act
        let refused = channel
            .send_request(&connection, reservation, request)
            .await;

        // Assert
        assert!(
            matches!(refused, Err(RequestFailure::ProtocolViolation(_))),
            "{:?}",
            refused.err()
        );
        let next = channel.reserve_request_id().await.unwrap();
        assert_eq!(next.request_id(), 0);
    }

    #[tokio::test]
    async fn a_request_with_a_value_of_2_62_fails_and_leaves_its_request_id_unused() {
        // Arrange: a draft-18 vi64 no draft-14 varint carries
        let (client, _server) = spawn_connected_native_sessions("request-value-of-2-62").await;
        let connection = connection_of(&client);
        let channel = ControlChannel::of(&connection);
        let reservation = channel.reserve_request_id().await.unwrap();
        let request = OutgoingRequest::Subscribe(Subscribe {
            delivery_timeout: Some(1 << 62),
            ..track_status(reservation.request_id())
        });

        // Act
        let refused = channel
            .send_request(&connection, reservation, request)
            .await;

        // Assert
        assert!(
            matches!(refused, Err(RequestFailure::ProtocolViolation(_))),
            "{:?}",
            refused.err()
        );
        let next = channel.reserve_request_id().await.unwrap();
        assert_eq!(next.request_id(), 0);
    }

    #[tokio::test]
    async fn a_response_with_a_value_of_2_62_is_a_send_error_and_the_next_one_is_sent() {
        // Arrange: a draft-18 vi64 no draft-14 varint carries
        let (client, _server) = spawn_connected_native_sessions("response-value-of-2-62").await;
        let connection = connection_of(&client);
        let channel = ControlChannel::of(&connection);
        let response = OutgoingResponse::SubscribeOk(SubscribeOk {
            expires: 1 << 62,
            ..subscribe_ok()
        });

        // Act
        let refused = channel.respond(response).await;
        let next = channel
            .respond(OutgoingResponse::SubscribeOk(subscribe_ok()))
            .await;

        // Assert
        assert!(
            matches!(refused, Err(TransportSendError::Unencodable { .. })),
            "{refused:?}"
        );
        assert!(next.is_ok(), "{next:?}");
    }

    #[tokio::test]
    async fn request_id_with_the_receivers_parity_closes_the_session() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("request-id-wrong-parity").await;

        // Act
        send_track_status(&client, 1).await;

        // Assert: the server closes the session
        assert_closed_with_invalid_request_id(
            &client,
            "Request ID has the parity of the other endpoint",
        )
        .await;
    }

    #[tokio::test]
    async fn reused_request_id_closes_the_session() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("request-id-reused").await;
        send_track_status(&client, 0).await;
        let first = receive_track_status(&server).await;
        assert_eq!(first.request_id(), 0);

        // Act
        send_track_status(&client, 0).await;

        // Assert: the server closes the session
        assert_closed_with_invalid_request_id(&client, "Request ID is not the next expected one")
            .await;
    }

    #[tokio::test]
    async fn request_id_skipping_the_next_one_closes_the_session() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("request-id-gap").await;
        send_track_status(&client, 0).await;
        let first = receive_track_status(&server).await;
        assert_eq!(first.request_id(), 0);

        // Act
        send_track_status(&client, 6).await;

        // Assert
        assert_closed_with_invalid_request_id(&client, "Request ID is not the next expected one")
            .await;
    }

    #[tokio::test]
    async fn request_id_check_applies_to_requests_from_the_server() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("request-id-server-parity").await;

        // Act
        send_track_status(&server, 0).await;

        // Assert: the client closes the session
        assert_closed_with_invalid_request_id(
            &server,
            "Request ID has the parity of the other endpoint",
        )
        .await;
        drop(client);
    }

    #[tokio::test]
    async fn request_id_at_the_maximum_request_id_closes_the_session() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("request-id-too-many").await;

        // Act
        send_track_status(&client, REQUEST_ID_WINDOW).await;

        // Assert: the server closes the session with TOO_MANY_REQUESTS
        assert_closed_with(&client, 0x7, "Request ID reaches the Maximum Request ID").await;
    }

    #[tokio::test]
    async fn peer_past_half_the_window_gets_a_raised_maximum_request_id() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("request-id-raised").await;
        let mut client_limit = ControlChannel::of(&connection_of(&client))
            .peer_request_id_limit
            .subscribe();
        let server_connection = connection_of(&server);
        let next_client_request_id = &ControlChannel::of(&server_connection).next_peer_request_id;
        next_client_request_id.store(REQUEST_ID_WINDOW / 2, Ordering::Relaxed);

        // Act
        send_track_status(&client, REQUEST_ID_WINDOW / 2).await;
        let _first = receive_track_status(&server).await;

        // Assert: the limit moves a window past the client's next Request ID
        let raised = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            client_limit.wait_for(|limit| *limit != REQUEST_ID_WINDOW),
        )
        .await
        .unwrap()
        .map(|limit| *limit)
        .unwrap();
        assert_eq!(raised, REQUEST_ID_WINDOW / 2 + 2 + REQUEST_ID_WINDOW);
        next_client_request_id.store(REQUEST_ID_WINDOW, Ordering::Relaxed);
        send_track_status(&client, REQUEST_ID_WINDOW).await;
        assert_eq!(
            receive_track_status(&server).await.request_id(),
            REQUEST_ID_WINDOW
        );
    }

    #[tokio::test]
    async fn peer_within_half_the_window_gets_no_raised_maximum_request_id() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("request-id-not-raised").await;
        let client_limit = ControlChannel::of(&connection_of(&client))
            .peer_request_id_limit
            .subscribe();

        // Act: a control message the server sends after it accepted the client's first request
        send_track_status(&client, 0).await;
        let _first = receive_track_status(&server).await;
        wait_for_control_delivery(&server, &client).await;

        // Assert
        assert_eq!(*client_limit.borrow(), REQUEST_ID_WINDOW);
    }

    #[tokio::test]
    async fn max_request_id_that_does_not_increase_closes_the_session() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("max-request-id-not-raised").await;

        // Act
        ControlChannel::of(&connection_of(&client))
            .send_stream
            .send(
                ControlMessageType::MaxRequestId,
                MaxRequestId::new(REQUEST_ID_WINDOW).encode().unwrap(),
            )
            .await
            .unwrap();

        // Assert: the server closes the session with PROTOCOL_VIOLATION
        assert_closed_with(
            &client,
            0x3,
            "MAX_REQUEST_ID does not increase the Maximum Request ID",
        )
        .await;
    }

    #[tokio::test]
    async fn request_at_the_peers_limit_waits_for_max_request_id() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("request-id-blocked").await;
        let client_connection = connection_of(&client);
        let client_channel = ControlChannel::of(&client_connection);
        let reservation = blocked_reservation(client_channel).await;

        // Act
        ControlChannel::of(&connection_of(&server))
            .send_stream
            .send(
                ControlMessageType::MaxRequestId,
                MaxRequestId::new(2).encode().unwrap(),
            )
            .await
            .unwrap();

        // Assert
        let reservation = within(reservation).await.unwrap();
        assert_eq!(reservation.request_id(), 0);
        drop(reservation);
        assert_eq!(client_channel.request_ids.lock().await.blocked, Some(0));
    }

    #[tokio::test]
    async fn closed_control_stream_releases_a_blocked_request() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("request-id-blocked-closed").await;
        let client_connection = connection_of(&client);
        let client_channel = ControlChannel::of(&client_connection);
        let reservation = blocked_reservation(client_channel).await;

        // Act
        drop(server);

        // Assert
        let reservation = tokio::time::timeout(DISCONNECT_TIMEOUT, reservation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reservation.request_id(), 0);
    }

    #[tokio::test]
    async fn control_messages_wait_for_the_application_to_read_its_events() {
        // Arrange: nothing reads the server's events
        const MESSAGES: usize = 2 * MAX_UNREAD_EVENTS;
        let (client, server) = spawn_connected_native_sessions("unread-events-draft14").await;
        let publisher = client.publisher();

        // Act: PUBLISH_NAMESPACE_DONE takes no Request ID, so the Maximum
        // Request ID does not limit it
        for _ in 0..MESSAGES {
            publisher
                .publish_namespace_done(TrackNamespace::from(["ns"]))
                .await
                .unwrap();
        }
        let unread = unread_events_at_the_limit(&server).await;
        let mut read = 0;
        within(async {
            while read < MESSAGES {
                if let SessionEvent::PublishNamespaceDone(_) = next_event(&server).await {
                    read += 1;
                }
            }
        })
        .await;

        // Assert: the rest arrives once the application reads
        assert_eq!((unread, read), (MAX_UNREAD_EVENTS, MESSAGES));
    }

    #[tokio::test]
    async fn control_messages_wait_for_an_application_that_follows_go_away() {
        // Arrange: nothing reads the client's events, which reach it through
        // the queue of its connection
        const MESSAGES: usize = 4 * MAX_UNREAD_EVENTS;
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("unread-events-following").await;
        let publisher = server.publisher();

        // Act
        for _ in 0..MESSAGES {
            publisher
                .publish_namespace_done(TrackNamespace::from(["ns"]))
                .await
                .unwrap();
        }
        let unread = unread_events_at_the_limit(&client).await;
        let mut read = 0;
        within(async {
            while read < MESSAGES {
                if let SessionEvent::PublishNamespaceDone(_) = next_event(&client).await {
                    read += 1;
                }
            }
        })
        .await;

        // Assert: the client's queue also takes what its connection's queue
        // held, so twice the limit at most
        assert!(unread <= 2 * MAX_UNREAD_EVENTS, "{unread} events unread");
        assert_eq!(read, MESSAGES);
    }

    mod properties {
        use std::collections::HashMap;

        use proptest::{collection::vec, prelude::*};

        use super::super::{
            Entry, InflightRequests, LateResponseAction, MAX_ABANDONED_REQUESTS, OutgoingRequestIds,
        };
        use crate::modules::moqt::control_plane::enums::RequestId;

        #[derive(Debug, Clone)]
        enum Op {
            Register(RequestId),
            Take(RequestId),
            Abandon(RequestId),
            Close,
        }

        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Kind {
            Waiting,
            Abandoned,
        }

        fn kind(entry: &Entry) -> Kind {
            match entry {
                Entry::Waiting { .. } => Kind::Waiting,
                Entry::Abandoned(_) => Kind::Abandoned,
            }
        }

        fn waiting() -> Entry {
            let (sender, _) = tokio::sync::oneshot::channel();
            Entry::Waiting {
                sender,
                on_late_response: LateResponseAction::Discard,
            }
        }

        fn registry_ops() -> impl Strategy<Value = (RequestId, Vec<Op>)> {
            let max = MAX_ABANDONED_REQUESTS as RequestId;
            prop_oneof![Just(0), Just(max - 1), Just(max), Just(max + 1)].prop_flat_map(
                |prefilled| {
                    let id = prefilled.saturating_sub(3)..prefilled + 3;
                    let op = prop_oneof![
                        4 => id.clone().prop_map(Op::Register),
                        2 => id.clone().prop_map(Op::Take),
                        4 => id.prop_map(Op::Abandon),
                        1 => Just(Op::Close),
                    ];
                    (Just(prefilled), vec(op, 0..32))
                },
            )
        }

        proptest! {
            #[test]
            fn inflight_requests_match_the_model((prefilled, ops) in registry_ops()) {
                // Arrange
                let mut registry = InflightRequests::default();
                let mut model: Option<HashMap<RequestId, Kind>> = Some(HashMap::new());
                let abandoned = |model: &HashMap<RequestId, Kind>| {
                    model.values().filter(|kind| **kind == Kind::Abandoned).count()
                };
                for id in 0..prefilled {
                    registry.register(id, waiting());
                    registry.abandon(id);
                    model.as_mut().unwrap().insert(id, Kind::Abandoned);
                }

                for op in ops {
                    match op {
                        Op::Register(id) => {
                            // Act
                            registry.register(id, waiting());

                            // Assert
                            if let Some(model) = &mut model {
                                model.insert(id, Kind::Waiting);
                            }
                        }
                        Op::Take(id) => {
                            // Act
                            let taken = registry.take(id);

                            // Assert
                            let expected = model.as_mut().and_then(|model| model.remove(&id));
                            prop_assert_eq!(taken.as_ref().map(kind), expected);
                        }
                        Op::Abandon(id) => {
                            // Act
                            let too_many = registry.abandon(id);

                            // Assert
                            let expected = match &mut model {
                                Some(model) if model.get(&id) == Some(&Kind::Waiting) => {
                                    model.insert(id, Kind::Abandoned);
                                    Some(abandoned(model) > MAX_ABANDONED_REQUESTS)
                                }
                                _ => None,
                            };
                            prop_assert_eq!(too_many, expected);
                        }
                        Op::Close => {
                            // Act
                            registry.close();

                            // Assert
                            model = None;
                        }
                    }
                    let entries = match &registry {
                        InflightRequests::Open(requests) => Some(
                            requests.iter().map(|(id, entry)| (*id, kind(entry))).collect(),
                        ),
                        InflightRequests::Closed => None,
                    };
                    prop_assert_eq!(entries, model.clone());
                }
            }

            #[test]
            fn requests_blocked_is_sent_once_per_limit(
                mut limits in vec(0..6 as RequestId, 0..16),
            ) {
                // Arrange
                limits.sort_unstable();
                let mut request_ids = OutgoingRequestIds {
                    next: 0,
                    blocked: None,
                };

                // Act
                let sent: Vec<bool> = limits
                    .iter()
                    .map(|limit| request_ids.block_on(*limit))
                    .collect();

                // Assert
                let first_of_each: Vec<bool> = limits
                    .iter()
                    .enumerate()
                    .map(|(i, limit)| i == 0 || limits[i - 1] != *limit)
                    .collect();
                prop_assert_eq!(sent, first_of_each);
            }
        }
    }
}
