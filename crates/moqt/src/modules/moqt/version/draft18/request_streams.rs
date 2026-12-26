pub(super) mod incoming;
pub(super) mod outgoing;
mod updates;

use std::sync::{Arc, Weak};

use futures::{FutureExt, future::select};
use tracing::{Instrument, Span};

use incoming::IncomingRequestTask;

use super::{
    ControlChannel, RequestStreamKind, Scope,
    message_stream::{MessageDecoder, MessageReceiver},
    messages::{
        self, Message, RequestErrorMessage, RequestOkMessage, has_mandatory_track_property,
    },
    parameters::Parameter,
};
use crate::{
    SessionEvent,
    modules::{
        executor::{self, JoinHandle},
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::{
                    go_away::GoAway, parameters::track_properties::TrackProperties,
                },
                enums::{RequestId, RequestRejection},
                error_codes::RequestErrorCode,
                handler::{
                    go_away_handler::GoAwayHandler, publish_done_handler::PublishDoneHandler,
                },
            },
            data_plane::stream::{
                stream_receiver::StreamReceiveError, stream_sender::StreamSender,
            },
            domains::{connection::Connection, session_context::SessionContext},
            version::update_answer::UpdateWaiters,
        },
        transport::read_error::ReadError,
    },
};

/// Fails the updates still waiting once the task reading their stream ends.
struct CloseUpdates(Arc<UpdateWaiters>);

impl Drop for CloseUpdates {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn emit(scope: &Scope, event: SessionEvent) {
    if let SessionEvent::PublishDone(handler) = &event {
        scope.connection.end_subscription(handler.request_id());
        if let Some(publish_done_sender) = scope.channel().publish_done_sender() {
            let _ = publish_done_sender.send(handler.clone());
        }
    }
    scope.connection.note_namespace_event(&event);
    if let Err(error) = scope.connection.event_sender.send(event) {
        tracing::debug!(?error, "session event dropped: the session is gone");
    }
}

fn close_on_violation(scope: &Scope, reason: &str) {
    close_on_violation_with(scope, TerminationErrorCode::ProtocolViolation, reason);
}

/// Closes over a message that did not decode, with the code its decoder
/// names, as KEY_VALUE_FORMATTING_ERROR for a Token (§10.2.2).
fn close_on_bad_message(scope: &Scope, receiver: &MessageReceiver, reason: &str) {
    let code = receiver
        .violation_code()
        .unwrap_or(TerminationErrorCode::ProtocolViolation);
    close_on_violation_with(scope, code, reason);
}

fn close_on_violation_with(scope: &Scope, code: TerminationErrorCode, reason: &str) {
    tracing::error!(
        error_reason = reason,
        "Protocol violation on a draft-18 stream; closing session"
    );
    scope.connection.close_with_error(code, reason);
}

fn accept_request_id(scope: &Scope, request_id: RequestId) -> bool {
    if scope.channel().accept_peer_request_id(request_id) {
        return true;
    }
    tracing::error!(
        request_id,
        "invalid or repeated Request ID; closing session"
    );
    scope
        .connection
        .close_with_error(TerminationErrorCode::InvalidRequestId, "invalid request id");
    false
}

fn refused_track(request_id: RequestId, properties: &TrackProperties) -> Option<RequestRejection> {
    let (code, reason) = if messages::has_malformed_immutable_properties(properties.iter()) {
        (
            RequestErrorCode::MalformedTrack,
            "malformed Immutable Properties",
        )
    } else if has_mandatory_track_property(properties) {
        (
            RequestErrorCode::UnsupportedExtension,
            "mandatory track property not understood",
        )
    } else {
        return None;
    };
    Some(RequestRejection {
        request_id,
        code,
        reason: reason.to_string(),
        redirect: None,
    })
}

fn accept_request_go_away(scope: &Scope, received_before: bool, new_session_uri: &str) -> bool {
    let checked = if received_before {
        Err("received a second GOAWAY on a request stream")
    } else {
        scope.connection.check_go_away_uri(new_session_uri)
    };
    match checked {
        Ok(()) => true,
        Err(reason) => {
            close_on_violation(scope, reason);
            false
        }
    }
}

/// §10.2.1: whether the REQUEST_OK answering `request` takes `parameter`;
/// `request` is `None` for a REQUEST_UPDATE_OK. The decoder has already
/// refused what no REQUEST_OK takes.
fn request_ok_takes(request: Option<&RequestStreamKind>, parameter: &Parameter) -> bool {
    match request {
        // §10.14: TRACK_STATUS_OK holds what SUBSCRIBE_OK would.
        None | Some(RequestStreamKind::TrackStatus) => {
            matches!(
                parameter,
                Parameter::Expires(_) | Parameter::LargestObject(_)
            )
        }
        Some(RequestStreamKind::Publish) => !matches!(parameter, Parameter::LargestObject(_)),
        Some(_) => false,
    }
}

/// §10.5: the parameters and Track Properties of a REQUEST_OK depend on the
/// request it answers; `request` is `None` for a REQUEST_UPDATE_OK. `false`
/// after closing the session on one that does not belong.
fn accept_request_ok(
    scope: &Scope,
    request: Option<&RequestStreamKind>,
    ok: &RequestOkMessage,
) -> bool {
    let violation = if request != Some(&RequestStreamKind::TrackStatus)
        && ok.track_properties.iter().next().is_some()
    {
        "Track Properties in a REQUEST_OK"
    } else if ok
        .parameters
        .iter()
        .any(|parameter| !request_ok_takes(request, parameter))
    {
        "message parameter not allowed in this REQUEST_OK"
    } else {
        return true;
    };
    close_on_violation(scope, violation);
    false
}

/// §10.6.1: a Redirect a server receives names no Connect URI, and one
/// answering PUBLISH_NAMESPACE or SUBSCRIBE_NAMESPACE names no Track Name.
/// `false` after closing the session when `error` carries a Redirect that
/// breaks either rule.
fn accept_request_error(
    scope: &Scope,
    kind: &RequestStreamKind,
    error: &RequestErrorMessage,
) -> bool {
    let namespace_scoped = matches!(
        kind,
        RequestStreamKind::PublishNamespace(_) | RequestStreamKind::SubscribeNamespace(_)
    );
    let violation = error
        .redirect
        .as_ref()
        .and_then(|redirect| redirect.violation(scope.connection.is_server(), namespace_scoped));
    match violation {
        Some(reason) => {
            close_on_violation(scope, reason);
            false
        }
        None => true,
    }
}

async fn room_for_event(connection: &Weak<Connection>) {
    if let Some(scope) = Scope::of(connection) {
        scope.session.room_for_event(&scope.connection).await;
    }
}

async fn receive_unless_cancelled(
    receiver: &mut MessageReceiver,
    reader_stop: &tokio::sync::Notify,
    room: impl Future<Output = ()>,
) -> Option<Result<Option<Message>, StreamReceiveError>> {
    let stopped = reader_stop.notified();
    tokio::pin!(stopped);
    let received = tokio::select! {
        biased;
        () = &mut stopped => {
            receiver.stop(super::cancelled());
            return None;
        }
        received = async {
            room.await;
            receiver.receive().await
        } => received,
    };
    // A cancel can land after `stopped` was polled and before the receive
    // completes in the same poll; the end read then answers its reset.
    let ended = matches!(received, Ok(None) | Err(StreamReceiveError::Closed(_)));
    if ended && stopped.now_or_never().is_some() {
        return None;
    }
    Some(received)
}

pub(crate) fn run_control_receiver(
    control_stream: MessageReceiver,
    session: Weak<SessionContext>,
    connection: Weak<Connection>,
    publish_done_sender: tokio::sync::mpsc::UnboundedSender<PublishDoneHandler>,
    span: Span,
) -> JoinHandle {
    if let Some(connection) = connection.upgrade() {
        ControlChannel::of(&connection).bind(session, publish_done_sender);
    }
    executor::spawn(
        "draft-18 control receiver",
        async move {
            let control = Box::pin(read_control_stream(control_stream, connection.clone()));
            let requests = Box::pin(accept_request_streams(connection));
            select(control, requests).await;
        }
        .instrument(span),
    )
}

async fn read_control_stream(mut control_stream: MessageReceiver, connection: Weak<Connection>) {
    loop {
        let received = control_stream.receive().await;
        let Some(scope) = Scope::of(&connection) else {
            return;
        };
        match received {
            Ok(Some(Message::GoAway(go_away))) => {
                if let Err(reason) = scope
                    .connection
                    .note_go_away_received(&go_away.new_session_uri)
                {
                    close_on_violation(&scope, reason);
                    return;
                }
                emit(
                    &scope,
                    SessionEvent::GoAway(GoAwayHandler::new(GoAway::new(go_away.new_session_uri))),
                );
            }
            Ok(Some(_)) => {
                close_on_violation(&scope, "unexpected message on the control stream");
                return;
            }
            Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => {
                tracing::debug!("control stream ended with the session");
                return;
            }
            Ok(None) | Err(StreamReceiveError::Closed(_)) => {
                close_on_violation(&scope, "the control stream closed");
                return;
            }
            Err(
                StreamReceiveError::Decode(reason) | StreamReceiveError::ProtocolViolation(reason),
            ) => {
                close_on_bad_message(&scope, &control_stream, &reason);
                return;
            }
            Err(StreamReceiveError::MalformedTrack(_)) => {
                unreachable!("only object streams report a malformed track")
            }
        }
    }
}

// On wasm32 the browser transport is !Send, but the context is shared with
// the native build, where the tasks run on a multi-threaded executor.
#[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
async fn accept_request_streams(connection: Weak<Connection>) {
    loop {
        let (revision, accepted) = match connection.upgrade() {
            Some(connection) => (
                ControlChannel::of(&connection).revision(),
                connection.transport.accept_bi().await,
            ),
            None => return,
        };
        match accepted {
            Ok((send_stream, receive_stream)) => {
                IncomingRequestTask::run(
                    connection.clone(),
                    Arc::new(StreamSender::new(send_stream)),
                    MessageReceiver::new(receive_stream, MessageDecoder(revision)),
                );
            }
            Err(error) => {
                tracing::debug!(%error, "stopped accepting request streams: the session ended");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, task::Poll};

    use super::receive_unless_cancelled;
    use crate::modules::{
        moqt::version::draft18::{
            Revision,
            message_stream::{MessageDecoder, MessageReceiver},
        },
        transport::transport_receive_stream::MockTransportReceiveStream,
    };

    #[tokio::test]
    async fn a_stream_end_read_after_a_cancel_lands_mid_poll_reads_as_cancelled() {
        // Arrange: the cancel lands after `reader_stop` was polled, and the peer's half ends in the same poll, as its FIN answering the cancel's reset
        let reader_stop = Arc::new(tokio::sync::Notify::new());
        let cancel = reader_stop.clone();
        let mut receive_stream = MockTransportReceiveStream::new();
        receive_stream.expect_poll_read().returning(move |_, _| {
            cancel.notify_one();
            Poll::Ready(Ok(()))
        });
        let mut receiver =
            MessageReceiver::new(Box::new(receive_stream), MessageDecoder(Revision::Draft18));

        // Act
        let received =
            receive_unless_cancelled(&mut receiver, &reader_stop, std::future::ready(())).await;

        // Assert
        assert!(received.is_none(), "{received:?}");
    }
}
