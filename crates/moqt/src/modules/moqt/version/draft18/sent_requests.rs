//! The caller's side of a request this endpoint sent: waiting for its
//! response, and ending its stream once the caller lets go of it.

use std::{mem, sync::Weak};

use super::{ControlChannel, Scope, cancel};
use crate::{
    RequestFailure,
    modules::{
        executor,
        moqt::{
            control_plane::enums::{RequestId, ResponseMessage},
            domains::connection::Connection,
            version,
        },
    },
};

/// §5.2: a subscriber keeps the state of a FETCH until its response stream
/// ends with FIN or a reset. Ends the request stream of a FETCH this side
/// sent with FIN then, or cancels it (`cancel`) when the reader of the
/// response stream is dropped first.
#[derive(Debug)]
pub(crate) struct FetchRequestEnd {
    connection: Weak<Connection>,
    request_id: RequestId,
    response_ended: bool,
}

impl FetchRequestEnd {
    pub(crate) fn new(connection: Weak<Connection>, request_id: RequestId) -> Self {
        Self {
            connection,
            request_id,
            response_ended: false,
        }
    }

    pub(crate) fn response_ended(mut self) {
        self.response_ended = true;
    }
}

impl Drop for FetchRequestEnd {
    fn drop(&mut self) {
        end_outgoing(&self.connection, self.request_id, self.response_ended);
    }
}

/// Ends the stream of the request this side sent as `request_id`, if it is
/// still open: with FIN when `finished`, otherwise with a reset that cancels
/// the request (§3.3.2). Called from `Drop`, so it does not wait and, outside
/// a runtime, leaves the stream to its own drop.
pub(super) fn end_outgoing(connection: &Weak<Connection>, request_id: RequestId, finished: bool) {
    let Some(connection) = connection.upgrade() else {
        return;
    };
    let Some(stream) = ControlChannel::of(&connection).take_outgoing(request_id) else {
        return;
    };
    executor::try_spawn("end draft-18 request", async move {
        let ended = if finished {
            stream.sender.close().await
        } else {
            cancel(Some(stream)).await
        };
        if let Err(error) = ended {
            tracing::debug!(%error, "could not end a request stream");
        }
    });
}

pub(crate) struct PendingResponse {
    pub(super) receiver: tokio::sync::oneshot::Receiver<Option<ResponseMessage>>,
    /// Moves into the `ReceivedResponse`; see `ReceivedResponse::_handed_over`.
    pub(super) handed_over: Option<tokio::sync::oneshot::Sender<()>>,
    pub(super) cancel: RequestCancel,
}

/// A request this side sent on its own stream.
pub(super) struct SentRequest {
    pub(super) connection: Weak<Connection>,
    pub(super) request_id: RequestId,
}

impl SentRequest {
    /// Withdraws the request; `track_alias`, of a SUBSCRIBE_OK the caller
    /// got, goes with it.
    fn cancel(self, track_alias: Option<u64>) {
        end_outgoing(&self.connection, self.request_id, false);
        if let Some(track_alias) = track_alias
            && let Some(scope) = Scope::of(&self.connection)
        {
            executor::try_spawn("abandon draft-18 track alias", async move {
                abandon_track_alias(&scope, self.request_id, track_alias).await;
            });
        }
    }
}

/// Withdraws the Track Alias of a SUBSCRIBE_OK the caller dropped before
/// `accept`, as draft-14's `handle_late_response` does: later objects on it
/// are discarded, and a receiver the caller registered is removed.
pub(super) async fn abandon_track_alias(scope: &Scope, request_id: RequestId, track_alias: u64) {
    scope
        .session
        .cancel_unclaimed_track_alias(&scope.connection, track_alias)
        .await;
    scope
        .session
        .cancel_subscription(&scope.connection, request_id)
        .await;
}

/// Where the caller of a request this side sent is.
pub(super) enum CallerState {
    /// `PendingResponse` waits for the response.
    AwaitingResponse(SentRequest),
    /// `ReceivedResponse` holds a success response not yet accepted, with
    /// the Track Alias of a SUBSCRIBE_OK.
    Delivered(SentRequest, Option<u64>),
    /// Answered without asking the peer, rejected, or accepted.
    Ended,
}

/// Resets the request stream when dropped `AwaitingResponse` or
/// `Delivered`; that withdraws the request (§3.3.2).
pub(super) struct RequestCancel(pub(super) CallerState);

impl RequestCancel {
    fn take(&mut self) -> CallerState {
        mem::replace(&mut self.0, CallerState::Ended)
    }

    /// The caller took a response: a success one is `Delivered` until
    /// `accept`, an error one cancels the request.
    pub(super) fn deliver(&mut self, response: &ResponseMessage) -> Self {
        match self.take() {
            CallerState::AwaitingResponse(request) if is_success(response) => {
                let track_alias = match response {
                    ResponseMessage::SubscribeOk(ok) => Some(ok.track_alias),
                    _ => None,
                };
                Self(CallerState::Delivered(request, track_alias))
            }
            CallerState::AwaitingResponse(request) => {
                request.cancel(None);
                Self(CallerState::Ended)
            }
            state => Self(state),
        }
    }

    pub(super) fn accept(&mut self) {
        self.take();
    }
}

impl Drop for RequestCancel {
    fn drop(&mut self) {
        match self.take() {
            CallerState::AwaitingResponse(request) => request.cancel(None),
            CallerState::Delivered(request, track_alias) => request.cancel(track_alias),
            CallerState::Ended => {}
        }
    }
}

/// A response the caller never took is withdrawn as one it took and dropped.
impl Drop for PendingResponse {
    fn drop(&mut self) {
        if let Ok(Some(response)) = self.receiver.try_recv() {
            drop(self.cancel.deliver(&response));
        }
    }
}

impl PendingResponse {
    /// A response known without asking the peer.
    pub(super) fn resolved(response: ResponseMessage) -> Self {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let _ = sender.send(Some(response));
        Self {
            receiver,
            handed_over: None,
            cancel: RequestCancel(CallerState::Ended),
        }
    }

    /// Waits at most `CONTROL_MESSAGE_RESPONSE_TIMEOUT`; a timeout or an
    /// error response resets the request stream.
    pub(crate) async fn response(mut self) -> Result<ReceivedResponse, RequestFailure> {
        match executor::timeout(
            version::CONTROL_MESSAGE_RESPONSE_TIMEOUT,
            &mut self.receiver,
        )
        .await
        {
            Ok(Ok(Some(message))) => {
                let cancel = self.cancel.deliver(&message);
                Ok(ReceivedResponse {
                    message,
                    cancel,
                    _handed_over: self.handed_over.take(),
                })
            }
            Ok(Ok(None)) => Err(RequestFailure::Withdrawn),
            Ok(Err(_)) => Err(RequestFailure::SessionClosed(None)),
            Err(_) => Err(RequestFailure::Timeout),
        }
    }
}

/// A response whose request stream is reset when this is dropped before
/// `accept`, as for one the caller stopped waiting for.
pub(crate) struct ReceivedResponse {
    message: ResponseMessage,
    cancel: RequestCancel,
    /// Dropped with the response; never sent. After a SUBSCRIBE_OK, the
    /// request stream's task reads the next message only then, so a
    /// PUBLISH_DONE right behind it finds the receiver the caller registers
    /// before `accept`.
    _handed_over: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ReceivedResponse {
    pub(crate) fn message(&self) -> &ResponseMessage {
        &self.message
    }

    pub(crate) fn accept(mut self) -> ResponseMessage {
        self.cancel.accept();
        self.message
    }
}

pub(super) fn is_success(response: &ResponseMessage) -> bool {
    !matches!(
        response,
        ResponseMessage::SubscribeError(..)
            | ResponseMessage::PublishError(..)
            | ResponseMessage::FetchError(..)
            | ResponseMessage::TrackStatusError(..)
            | ResponseMessage::PublishNamespaceError(..)
            | ResponseMessage::SubscribeNameSpaceError(..)
    )
}
