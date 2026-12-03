//! The tasks that read draft-18 streams: the peer's control stream, the
//! request streams the peer opens, and the responses on the request
//! streams this endpoint opened. Draft-18 messages become the same session
//! events and responses draft-14 produces; the end of a request stream
//! becomes the cancellation message draft-14 would have sent.

pub(super) mod incoming;
pub(super) mod outgoing;
mod updates;

use std::sync::{Arc, Weak};

use futures::future::select;
use tracing::{Instrument, Span};

use incoming::IncomingRequestTask;

use super::{
    ControlChannel, Scope,
    message_stream::{MessageDecoder, MessageReceiver},
    messages::{self, Message, has_mandatory_track_property},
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
                enums::RequestId,
                error_codes::RequestErrorCode,
                handler::{
                    go_away_handler::GoAwayHandler, publish_done_handler::PublishDoneHandler,
                },
            },
            data_plane::stream::{
                stream_receiver::StreamReceiveError, stream_sender::StreamSender,
            },
            domains::{connection::Connection, session_context::SessionContext},
        },
        transport::read_error::ReadError,
    },
};

fn emit(scope: &Scope, event: SessionEvent) {
    if let SessionEvent::PublishDone(handler) = &event {
        scope.connection.end_subscription(handler.request_id());
        if let Some(publish_done_sender) = scope.channel().publish_done_sender() {
            let _ = publish_done_sender.send(handler.clone());
        }
    }
    if let Err(error) = scope.connection.event_sender.send(event) {
        tracing::debug!(?error, "session event dropped: the session is gone");
    }
}

fn close_on_violation(scope: &Scope, reason: &str) {
    tracing::error!(
        reason,
        "Protocol violation on a draft-18 stream; closing session"
    );
    scope
        .connection
        .close_with_error(TerminationErrorCode::ProtocolViolation, reason);
}

/// §10.1: every request, REQUEST_UPDATE included, takes a new Request ID of
/// the peer's parity; `false` after closing the session when it does not.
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

/// Why the track of a message carrying `properties` is not processed.
fn refused_track(properties: &TrackProperties) -> Option<(RequestErrorCode, &'static str)> {
    if messages::has_malformed_immutable_properties(properties.iter()) {
        Some((
            RequestErrorCode::MalformedTrack,
            "malformed Immutable Properties",
        ))
    } else if has_mandatory_track_property(properties) {
        Some((
            RequestErrorCode::UnsupportedExtension,
            "mandatory track property not understood",
        ))
    } else {
        None
    }
}

/// §10.4: a request stream carries at most one GOAWAY, and one sent to a
/// server carries no New Session URI. `false` after closing the session when
/// this GOAWAY breaks either rule.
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

/// A request stream awaits this only where it reads, so it still sends this
/// side's answers and cancels while it waits.
async fn room_for_event(connection: &Weak<Connection>) {
    if let Some(scope) = Scope::of(connection) {
        scope.session.room_for_event(&scope.connection).await;
    }
}

/// The next message on a request stream, read once `room` resolves, or
/// `None` once this side cancelled the request; the peer's half is then
/// stopped with STOP_SENDING (§3.3.2).
async fn receive_unless_cancelled(
    receiver: &mut MessageReceiver,
    reader_stop: &tokio::sync::Notify,
    room: impl Future<Output = ()>,
) -> Option<Result<Option<Message>, StreamReceiveError>> {
    // The cancellation goes first: what the peer's half shows by then, such
    // as the FIN that answers this side's reset, belongs to the withdrawn
    // request.
    tokio::select! {
        biased;
        () = reader_stop.notified() => {
            receiver.stop(super::cancelled());
            None
        }
        received = async {
            room.await;
            receiver.receive().await
        } => Some(received),
    }
}

/// Reads the peer's control stream and accepts the request streams the
/// peer opens, until the connection ends. Every PUBLISH_DONE also goes to
/// `publish_done_sender`.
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

/// §3.3: after SETUP the control stream carries only GOAWAY, and it must
/// stay open for the whole session.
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
                close_on_violation(&scope, &reason);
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
        let accepted = match connection.upgrade() {
            Some(connection) => connection.transport.accept_bi().await,
            None => return,
        };
        match accepted {
            Ok((send_stream, receive_stream)) => {
                IncomingRequestTask::run(
                    connection.clone(),
                    Arc::new(StreamSender::new(send_stream)),
                    MessageReceiver::new(receive_stream, MessageDecoder),
                );
            }
            Err(error) => {
                tracing::debug!(%error, "stopped accepting request streams: the session ended");
                return;
            }
        }
    }
}
