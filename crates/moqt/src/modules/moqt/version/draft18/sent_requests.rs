use std::{mem, sync::Weak};

use super::{ControlChannel, RequestEnd, Scope, cancel};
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

pub(super) fn end_outgoing(connection: &Weak<Connection>, request_id: RequestId, finished: bool) {
    let Some(connection) = connection.upgrade() else {
        return;
    };
    let Some(stream) =
        ControlChannel::of(&connection).take_outgoing(request_id, RequestEnd::Closed)
    else {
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
    pub(super) handed_over: Option<tokio::sync::oneshot::Sender<()>>,
    pub(super) cancel: RequestCancel,
}

pub(super) struct SentRequest {
    pub(super) connection: Weak<Connection>,
    pub(super) request_id: RequestId,
}

impl SentRequest {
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

pub(super) enum CallerState {
    AwaitingResponse(SentRequest),
    Delivered(SentRequest, Option<u64>),
    Ended,
}

pub(super) struct RequestCancel(pub(super) CallerState);

impl RequestCancel {
    fn take(&mut self) -> CallerState {
        mem::replace(&mut self.0, CallerState::Ended)
    }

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

impl Drop for PendingResponse {
    fn drop(&mut self) {
        if let Ok(Some(response)) = self.receiver.try_recv() {
            drop(self.cancel.deliver(&response));
        }
    }
}

impl PendingResponse {
    pub(super) fn resolved(response: ResponseMessage) -> Self {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let _ = sender.send(Some(response));
        Self {
            receiver,
            handed_over: None,
            cancel: RequestCancel(CallerState::Ended),
        }
    }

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

pub(crate) struct ReceivedResponse {
    message: ResponseMessage,
    cancel: RequestCancel,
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
