//! The tasks that read draft-18 streams: the peer's control stream, the
//! request streams the peer opens, and the responses on the request
//! streams this endpoint opened. Draft-18 messages become the same session
//! events and responses draft-14 produces; the end of a request stream
//! becomes the cancellation message draft-14 would have sent.

use crate::modules::moqt::domains::join_namespace;
use std::sync::{Arc, Weak};

use futures::{FutureExt, StreamExt, future::select, stream::FuturesOrdered};
use tokio::sync::oneshot;
use tracing::{Instrument, Span};

use super::{
    AnnouncedNamespaces, ControlChannel, RequestStream, RequestStreamKind, Scope, is_success,
    message_stream::{MessageDecoder, MessageReceiver},
    messages::{self, Message, has_mandatory_track_property},
    parameters::Parameter,
};
use crate::{
    SessionEvent,
    modules::{
        executor::{self, BoxFuture, JoinHandle},
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::{
                    fetch::FetchParams,
                    fetch_cancel::FetchCancel,
                    go_away::GoAway,
                    parameters::{
                        filter_type::FilterType, group_order::GroupOrder, location::Location,
                        track_properties::TrackProperties,
                    },
                    publish_namespace::PublishNamespace,
                    publish_namespace_done::PublishNamespaceDone,
                    subscribe_namespace::SubscribeNamespace,
                    subscribe_update::SubscribeUpdate,
                    unsubscribe::Unsubscribe,
                    unsubscribe_namespace::UnsubscribeNamespace,
                },
                enums::{RequestId, ResponseMessage},
                error_codes::{DataStreamResetCode, PublishDoneCode, RequestErrorCode},
                handler::{
                    fetch_cancel_handler::FetchCancelHandler,
                    fetch_handler::FetchHandler,
                    go_away_handler::GoAwayHandler,
                    publish_blocked_handler::PublishBlockedHandler,
                    publish_done_handler::PublishDoneHandler,
                    publish_handler::PublishHandler,
                    publish_namespace_cancel_handler::PublishNamespaceCancelHandler,
                    publish_namespace_done_handler::PublishNamespaceDoneHandler,
                    publish_namespace_handler::PublishNamespaceHandler,
                    subscribe_handler::SubscribeHandler,
                    subscribe_namespace_handler::SubscribeNamespaceHandler,
                    subscribe_namespace_update_handler::{
                        NamespaceUpdateAnswerReceiver, PrefixUpdateDecision,
                        SubscribeNamespaceUpdateHandler,
                    },
                    subscribe_update_handler::{SubscribeUpdateHandler, UpdateAnswerReceiver},
                    track_status_handler::TrackStatusHandler,
                    unsubscribe_handler::UnsubscribeHandler,
                    unsubscribe_namespace_handler::UnsubscribeNamespaceHandler,
                    update_answer::DueAnswer,
                },
                namespace_interest::NamespaceInterest,
            },
            data_plane::stream::{
                stream_receiver::StreamReceiveError, stream_sender::StreamSender,
            },
            domains::{connection::Connection, session_context::SessionContext},
            version::{
                self,
                track_subscriptions::{Admission, SubscriptionRequest, refuse_duplicate},
            },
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

/// How the peer ended a request this endpoint opened.
#[derive(PartialEq)]
enum PeerEnd {
    /// It closed or reset its half.
    Closed,
    /// It sent GOAWAY on the request stream (§10.4).
    GoAway,
    /// It sent PUBLISH_DONE, which the application has already heard.
    PublishDone,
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
    tokio::select! {
        received = async {
            room.await;
            receiver.receive().await
        } => Some(received),
        () = reader_stop.notified() => {
            receiver.stop(super::cancelled());
            None
        }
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

struct IncomingRequestTask;

impl IncomingRequestTask {
    fn run(connection: Weak<Connection>, sender: Arc<StreamSender>, receiver: MessageReceiver) {
        executor::spawn(
            "draft-18 incoming request",
            Self::serve(connection, sender, receiver).in_current_span(),
        );
    }

    async fn serve(
        connection: Weak<Connection>,
        sender: Arc<StreamSender>,
        mut receiver: MessageReceiver,
    ) {
        let first = receiver.receive().await;
        let Some(context) = Scope::of(&connection) else {
            return;
        };
        context.session.room_for_event(&context.connection).await;
        let message = match first {
            Ok(Some(message)) => message,
            Err(
                StreamReceiveError::Decode(reason) | StreamReceiveError::ProtocolViolation(reason),
            ) => {
                close_on_violation(&context, &reason);
                return;
            }
            Err(StreamReceiveError::MalformedTrack(_)) => {
                unreachable!("only object streams report a malformed track")
            }
            Ok(None) | Err(StreamReceiveError::Closed(_)) => return,
        };
        let Some((request_id, stream, mut baseline)) =
            Self::accept_request(&context, &sender, message).await
        else {
            return;
        };
        let mut kind = stream.kind;
        // The kind once every update awaiting its answer is applied: a later
        // update of a namespace prefix moves on from the prefix an earlier
        // one asks for.
        let mut updated_kind = kind.clone();
        drop(context);
        let mut go_away_received = false;
        // A FIN on a FETCH ends only the reading (§3.3.2).
        let mut reading = true;
        // §5.2: a FETCH requester cancels with STOP_SENDING on this side's half.
        let mut watching_stop = kind == RequestStreamKind::Fetch;
        let mut update_answers = UpdateAnswers::<DueUpdate>::default();
        loop {
            let next = tokio::select! {
                received = async {
                    room_for_event(&connection).await;
                    receiver.receive().await
                }, if reading => Next::Received(received),
                stopped = sender.stopped(), if watching_stop => Next::Stopped(stopped),
                () = stream.reader_stop.notified() => Next::Cancelled,
                answer = update_answers.next() => Next::UpdateAnswer(answer),
            };
            let Some(context) = Scope::of(&connection) else {
                return;
            };
            let received = match next {
                Next::Received(received) => received,
                Next::UpdateAnswer(DueUpdate::Subscription(answer)) => {
                    send_update_answer(&sender, answer).await;
                    continue;
                }
                Next::UpdateAnswer(DueUpdate::NamespacePrefix {
                    prefix,
                    decision,
                    moved_sender,
                }) => {
                    let Err((code, reason)) = decision else {
                        kind = context
                            .channel()
                            .move_namespace_subscription(request_id, &kind, prefix, &sender)
                            .await;
                        if let Some(moved_sender) = moved_sender {
                            let _ = moved_sender.send(());
                        }
                        continue;
                    };
                    // §10.9.1: a failed update closes the stream, which ends
                    // the subscription as the peer's withdrawal would.
                    Self::reject(&sender, code, &reason).await;
                    Self::peer_ended(&context, request_id, kind).await;
                    return;
                }
                Next::Stopped(stopped) => {
                    watching_stop = false;
                    if stopped.is_some() {
                        // Cancelling notifies `reader_stop`, which ends this task.
                        fetch_cancelled(&context, request_id).await;
                    }
                    if !reading {
                        return;
                    }
                    continue;
                }
                Next::Cancelled => {
                    if reading {
                        receiver.stop(super::cancelled());
                    }
                    return;
                }
            };
            match received {
                Ok(Some(Message::GoAway(go_away))) => {
                    if !accept_request_go_away(&context, go_away_received, &go_away.new_session_uri)
                    {
                        return;
                    }
                    go_away_received = true;
                    tracing::debug!(request_id, "per-request GOAWAY ignored");
                }
                Ok(Some(message)) => {
                    match Self::follow_up(
                        &context,
                        request_id,
                        &updated_kind,
                        &mut baseline,
                        message,
                    ) {
                        FollowUp::Continue => {}
                        FollowUp::AcceptUpdate => {
                            update_answers.push(Box::pin(std::future::ready(
                                DueUpdate::Subscription(Some(None)),
                            )));
                        }
                        FollowUp::AnswerUpdate(answer_receiver) => {
                            update_answers.push(Box::pin(
                                subscription_answer(answer_receiver).map(DueUpdate::Subscription),
                            ));
                        }
                        FollowUp::AnswerNamespaceUpdate(answer_receiver, prefix) => {
                            updated_kind = updated_kind.with_namespace_prefix(prefix.clone());
                            update_answers
                                .push(Box::pin(namespace_prefix_answer(answer_receiver, prefix)));
                        }
                        FollowUp::Done => return,
                        FollowUp::Finish => {
                            finish_incoming(&context, request_id).await;
                            return;
                        }
                    }
                }
                Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => return,
                // §3.3.2: a FIN does not cancel a FETCH; its stream ends once
                // the response is done (§5.2).
                Ok(None) if kind == RequestStreamKind::Fetch => {
                    tracing::debug!(request_id, "FETCH requester finished its request stream");
                    reading = false;
                    if !watching_stop {
                        return;
                    }
                }
                Ok(None) | Err(StreamReceiveError::Closed(_)) => {
                    Self::peer_ended(&context, request_id, kind).await;
                    return;
                }
                Err(
                    StreamReceiveError::Decode(reason)
                    | StreamReceiveError::ProtocolViolation(reason),
                ) => {
                    close_on_violation(&context, &reason);
                    return;
                }
                Err(StreamReceiveError::MalformedTrack(_)) => {
                    unreachable!("only object streams report a malformed track")
                }
            }
        }
    }

    /// Registers the peer's request and hands it to the application as the
    /// event draft-14 would raise. `None` when the stream is done.
    async fn accept_request(
        scope: &Scope,
        sender: &Arc<StreamSender>,
        message: Message,
    ) -> Option<(RequestId, RequestStream, Option<SubscribeUpdate>)> {
        let channel = scope.channel();
        let request_id = match &message {
            Message::Subscribe(m) | Message::TrackStatus(m) => m.request_id,
            Message::Fetch(m) => m.request_id,
            Message::Publish { publish, .. } => publish.request_id,
            Message::PublishNamespace(m) => m.request_id,
            Message::SubscribeNamespace(m) => m.request_id,
            Message::SubscribeTracks(m) => m.request_id,
            _ => {
                close_on_violation(scope, "a request stream does not begin with a request");
                return None;
            }
        };
        if !accept_request_id(scope, request_id) {
            return None;
        }
        let subscription = match &message {
            Message::Subscribe(subscribe) => Some((
                SubscriptionRequest::Subscribe,
                (
                    subscribe.track_namespace.clone(),
                    subscribe.track_name.clone(),
                ),
            )),
            Message::Publish { publish } => Some((
                SubscriptionRequest::Publish,
                (
                    publish.track_namespace_tuple.clone(),
                    publish.track_name.clone(),
                ),
            )),
            _ => None,
        };
        let mut baseline = None;
        let mut default_publisher_priority = messages::DEFAULT_PUBLISHER_PRIORITY;
        let (kind, event) = match message {
            Message::Subscribe(subscribe) => {
                baseline = Some(update_baseline(
                    subscribe.request_id,
                    subscribe.subscriber_priority,
                    subscribe.forward,
                    subscribe.filter_type,
                    subscribe.delivery_timeout,
                ));
                (
                    RequestStreamKind::Subscribe,
                    SessionEvent::Subscribe(SubscribeHandler::new(
                        scope.session.clone(),
                        scope.connection.clone(),
                        subscribe,
                    )),
                )
            }
            Message::TrackStatus(track_status) => (
                RequestStreamKind::TrackStatus,
                SessionEvent::TrackStatus(TrackStatusHandler::new(
                    scope.connection.clone(),
                    track_status,
                )),
            ),
            Message::Fetch(fetch) => {
                if let FetchParams::RelativeJoining {
                    joining_request_id, ..
                }
                | FetchParams::AbsoluteJoining {
                    joining_request_id, ..
                } = fetch.fetch_params
                {
                    channel.wait_delivered(joining_request_id).await;
                }
                (
                    RequestStreamKind::Fetch,
                    SessionEvent::Fetch(FetchHandler::new(
                        scope.session.clone(),
                        scope.connection.clone(),
                        fetch,
                    )),
                )
            }
            Message::Publish { publish } => {
                if let Some((code, reason)) = refused_track(&publish.track_properties) {
                    Self::reject(sender, code, reason).await;
                    return None;
                }
                default_publisher_priority =
                    messages::default_publisher_priority(&publish.track_properties);
                (
                    RequestStreamKind::Publish,
                    SessionEvent::Publish(PublishHandler::new(
                        scope.session.clone(),
                        scope.connection.clone(),
                        publish,
                    )),
                )
            }
            Message::PublishNamespace(publish_namespace) => (
                RequestStreamKind::PublishNamespace(publish_namespace.track_namespace.clone()),
                SessionEvent::PublishNamespace(PublishNamespaceHandler::new(
                    scope.connection.clone(),
                    publish_namespace,
                )),
            ),
            Message::SubscribeNamespace(subscribe_namespace) => (
                RequestStreamKind::SubscribeNamespace(
                    subscribe_namespace.track_namespace_prefix.clone(),
                ),
                SessionEvent::SubscribeNameSpace(SubscribeNamespaceHandler::with_interest(
                    scope.connection.clone(),
                    subscribe_namespace,
                    NamespaceInterest::Namespaces,
                    true,
                )),
            ),
            // §6.1: SUBSCRIBE_TRACKS excludes the tracks the subscriber
            // publishes itself.
            Message::SubscribeTracks(subscribe_tracks) => (
                RequestStreamKind::SubscribeTracks(subscribe_tracks.track_namespace_prefix.clone()),
                SessionEvent::SubscribeNameSpace(SubscribeNamespaceHandler::with_interest(
                    scope.connection.clone(),
                    SubscribeNamespace {
                        request_id: subscribe_tracks.request_id,
                        track_namespace_prefix: subscribe_tracks.track_namespace_prefix,
                        authorization_token: subscribe_tracks.authorization_tokens,
                        trace_context: subscribe_tracks.trace_context,
                    },
                    NamespaceInterest::Tracks,
                    subscribe_tracks.forward,
                )),
            ),
            _ => unreachable!("non-request messages returned above"),
        };
        let stream = RequestStream {
            default_publisher_priority,
            ..RequestStream::new(kind, sender.clone())
        };
        if let Some((request, track)) = subscription {
            let admission =
                channel
                    .requests()
                    .subscriptions
                    .received(request, request_id, track.clone());
            match admission {
                Admission::Admitted => {}
                Admission::Duplicate => {
                    // Registered so that the handler's REQUEST_ERROR finds its stream.
                    channel.deliver_request(request_id, stream, || {});
                    refuse_duplicate(event).await;
                    return None;
                }
                Admission::Replaces(replaced) => {
                    for subscribe_id in replaced {
                        channel
                            .withdraw_replaced_subscribe(subscribe_id, &track)
                            .await;
                    }
                }
            }
        }
        // Registered before the event, so a handler can answer at once.
        channel.deliver_request(request_id, stream.clone(), || emit(scope, event));
        Some((request_id, stream, baseline))
    }

    async fn reject(sender: &StreamSender, code: RequestErrorCode, reason: &str) {
        let Ok(message) = messages::encode_request_error(code, reason) else {
            return;
        };
        if sender.send(&message).await.is_ok() {
            let _ = sender.close().await;
        }
    }

    fn follow_up(
        scope: &Scope,
        request_id: RequestId,
        kind: &RequestStreamKind,
        baseline: &mut Option<SubscribeUpdate>,
        message: Message,
    ) -> FollowUp {
        if let Message::RequestUpdate(update) = &message
            && !accept_request_id(scope, update.request_id)
        {
            return FollowUp::Done;
        }
        match (kind, message) {
            (RequestStreamKind::Subscribe, Message::RequestUpdate(update)) => {
                let Some(baseline) = baseline else {
                    unreachable!("a SUBSCRIBE stream keeps its baseline")
                };
                let (update, filter) = apply_update(baseline, update.request_id, update.parameters);
                FollowUp::AnswerUpdate(emit_update(scope, update, filter))
            }
            (
                RequestStreamKind::SubscribeNamespace(prefix)
                | RequestStreamKind::SubscribeTracks(prefix),
                Message::RequestUpdate(update),
            ) => {
                let new_prefix = update
                    .parameters
                    .into_iter()
                    .filter_map(|parameter| match parameter {
                        Parameter::TrackNamespacePrefix(prefix) => Some(prefix),
                        _ => None,
                    })
                    .last();
                let Some(new_prefix) = new_prefix else {
                    return FollowUp::AcceptUpdate;
                };
                let interest = match kind {
                    RequestStreamKind::SubscribeNamespace(_) => NamespaceInterest::Namespaces,
                    _ => NamespaceInterest::Tracks,
                };
                let (handler, answer_receiver) =
                    SubscribeNamespaceUpdateHandler::new(prefix, &new_prefix, interest);
                emit(scope, SessionEvent::SubscribeNamespaceUpdate(handler));
                FollowUp::AnswerNamespaceUpdate(answer_receiver, new_prefix)
            }
            // §10.14: the subscriber cannot update a TRACK_STATUS.
            (RequestStreamKind::TrackStatus, Message::RequestUpdate(_)) => {
                close_on_violation(scope, "REQUEST_UPDATE on a TRACK_STATUS stream");
                FollowUp::Done
            }
            // Only a subscription has a Largest Object.
            (_, Message::RequestUpdate(_)) => FollowUp::AcceptUpdate,
            // Answers to our REQUEST_UPDATE of the subscription the PUBLISH
            // started (§10.9); a failed one is followed by PUBLISH_DONE.
            (RequestStreamKind::Publish, Message::RequestOk(_)) => {
                scope.channel().answer_update(request_id, Ok(()));
                FollowUp::Continue
            }
            (RequestStreamKind::Publish, Message::RequestError(error)) => {
                scope
                    .channel()
                    .answer_update(request_id, Err((error.code, error.reason)));
                FollowUp::Continue
            }
            (RequestStreamKind::Publish, Message::PublishDone(done)) => {
                emit(
                    scope,
                    SessionEvent::PublishDone(PublishDoneHandler::new(
                        request_id,
                        done.code,
                        done.stream_count,
                        done.reason,
                    )),
                );
                FollowUp::Finish
            }
            _ => {
                close_on_violation(scope, "unexpected message on a request stream");
                FollowUp::Done
            }
        }
    }

    /// The peer closed or reset its half: for an open request, that
    /// withdraws it (§3.3.2), as draft-14's UNSUBSCRIBE / FETCH_CANCEL /
    /// PUBLISH_NAMESPACE_DONE / UNSUBSCRIBE_NAMESPACE would.
    async fn peer_ended(scope: &Scope, request_id: RequestId, kind: RequestStreamKind) {
        if kind == RequestStreamKind::Fetch {
            fetch_cancelled(scope, request_id).await;
            return;
        }
        if !finish_incoming(scope, request_id).await {
            return;
        }
        let event = match kind {
            RequestStreamKind::Subscribe => SessionEvent::Unsubscribe(UnsubscribeHandler::new(
                scope.session.clone(),
                &scope.connection,
                Unsubscribe { request_id },
            )),
            RequestStreamKind::Fetch => unreachable!("a FETCH returned above"),
            RequestStreamKind::PublishNamespace(namespace) => {
                SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler::new(
                    PublishNamespaceDone::new(namespace),
                    Some(request_id),
                ))
            }
            RequestStreamKind::SubscribeNamespace(prefix) => {
                scope.channel().forget_advertised(request_id);
                SessionEvent::UnsubscribeNamespace(UnsubscribeNamespaceHandler::new(
                    UnsubscribeNamespace::new(prefix),
                    NamespaceInterest::Namespaces,
                ))
            }
            RequestStreamKind::SubscribeTracks(prefix) => {
                SessionEvent::UnsubscribeNamespace(UnsubscribeNamespaceHandler::new(
                    UnsubscribeNamespace::new(prefix),
                    NamespaceInterest::Tracks,
                ))
            }
            RequestStreamKind::Publish => SessionEvent::PublishDone(PublishDoneHandler::new(
                request_id,
                PublishDoneCode::InternalError,
                0,
                "publish request stream ended".to_string(),
            )),
            RequestStreamKind::TrackStatus => return,
        };
        emit(scope, event);
    }
}

/// §5.2: the peer cancelled the FETCH it sent as `request_id`, by
/// STOP_SENDING on either of its streams or by resetting its half of the
/// request stream. Its request and response streams are reset and the
/// application hears `FetchCancel`, unless the FETCH had ended already.
pub(super) async fn fetch_cancelled(scope: &Scope, request_id: RequestId) {
    if !scope.channel().reset_cancelled_fetch(request_id).await {
        return;
    }
    emit(
        scope,
        SessionEvent::FetchCancel(FetchCancelHandler::new(
            scope.session.clone(),
            &scope.connection,
            FetchCancel::new(request_id),
        )),
    );
}

/// What a peer's request stream yields next.
enum Next {
    Received(Result<Option<Message>, StreamReceiveError>),
    /// The peer's STOP_SENDING code on this side's half, `None` once it can
    /// no longer send one.
    Stopped(Option<u64>),
    /// This side cancelled the request.
    Cancelled,
    /// The next answer to a REQUEST_UPDATE is due (see `UpdateAnswers`).
    UpdateAnswer(DueUpdate),
}

/// What reading the next message of a peer's request stream leads to.
enum FollowUp {
    Continue,
    /// Answer the REQUEST_UPDATE with REQUEST_OK, in its turn.
    AcceptUpdate,
    /// Answer the REQUEST_UPDATE once its handler is answered or dropped,
    /// while the stream goes on being read.
    AnswerUpdate(UpdateAnswerReceiver),
    /// Move the namespace subscription to the prefix once the handler
    /// accepts, or end it when the handler refuses, is dropped or does not
    /// answer in time (§10.9.1), while the stream goes on being read.
    AnswerNamespaceUpdate(NamespaceUpdateAnswerReceiver, Vec<String>),
    Done,
    /// The peer ended the request: this side's half ends with FIN.
    Finish,
}

/// Ends this side's half of the peer's request `request_id` with FIN;
/// `false` when the request was no longer open.
async fn finish_incoming(scope: &Scope, request_id: RequestId) -> bool {
    let Some(stream) = scope.channel().take_ended_incoming(request_id) else {
        return false;
    };
    if let Err(error) = stream.sender.close().await {
        tracing::debug!(%error, "could not end the stream of a request the peer ended");
    }
    true
}

fn emit_update(
    scope: &Scope,
    update: SubscribeUpdate,
    filter: Option<FilterType>,
) -> UpdateAnswerReceiver {
    let (handler, answer_receiver) =
        SubscribeUpdateHandler::answered(scope.session.clone(), &scope.connection, update, filter);
    emit(scope, SessionEvent::SubscribeUpdate(handler));
    answer_receiver
}

/// The pending answers to one request stream's REQUEST_UPDATEs, yielded in
/// arrival order (§10.9: exactly one REQUEST_OK or REQUEST_ERROR each). Each
/// waits for its handler at most the control message timeout, counted from
/// its arrival.
struct UpdateAnswers<T>(FuturesOrdered<BoxFuture<T>>);

impl<T> Default for UpdateAnswers<T> {
    fn default() -> Self {
        Self(FuturesOrdered::new())
    }
}

impl<T> UpdateAnswers<T> {
    fn push(&mut self, answer: BoxFuture<T>) {
        self.0.push_back(answer);
    }

    /// The next answer to write; pending while no update awaits one.
    async fn next(&mut self) -> T {
        match self.0.next().await {
            Some(answer) => answer,
            None => std::future::pending().await,
        }
    }
}

/// An answer due on a peer's request stream.
enum DueUpdate {
    /// See `subscription_answer`.
    Subscription(Option<Option<Location>>),
    /// Move the namespace subscription to `prefix` and signal `moved_sender`,
    /// or refuse the update and end the subscription.
    NamespacePrefix {
        prefix: Vec<String>,
        decision: PrefixUpdateDecision,
        moved_sender: Option<oneshot::Sender<()>>,
    },
}

/// The LARGEST_OBJECT to answer a subscription update with, `None` inside
/// when every handler clone was dropped unanswered; `None` for REQUEST_ERROR
/// TIMEOUT.
async fn subscription_answer(answer_receiver: UpdateAnswerReceiver) -> Option<Option<Location>> {
    match answer_receiver
        .within(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT)
        .await
    {
        DueAnswer::Answered(largest) => Some(largest),
        DueAnswer::Dropped => Some(None),
        DueAnswer::TimedOut => None,
    }
}

async fn namespace_prefix_answer(
    answer_receiver: NamespaceUpdateAnswerReceiver,
    prefix: Vec<String>,
) -> DueUpdate {
    let (decision, moved_sender) = match answer_receiver
        .within(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT)
        .await
    {
        DueAnswer::Answered((decision, moved_sender)) => (decision, Some(moved_sender)),
        DueAnswer::Dropped => (
            Err((
                RequestErrorCode::NotSupported,
                "namespace prefix update not handled".to_string(),
            )),
            None,
        ),
        DueAnswer::TimedOut => {
            tracing::warn!("namespace prefix update not answered in time; answering REQUEST_ERROR");
            (
                Err((
                    RequestErrorCode::Timeout,
                    "update not answered in time".to_string(),
                )),
                None,
            )
        }
    };
    DueUpdate::NamespacePrefix {
        prefix,
        decision,
        moved_sender,
    }
}

/// REQUEST_OK with the LARGEST_OBJECT `answer` carries, or REQUEST_ERROR
/// TIMEOUT for an update the application did not answer in time (§10.6:
/// "could not be completed before an implementation specific timeout").
async fn send_update_answer(sender: &StreamSender, answer: Option<Option<Location>>) {
    let message = match answer {
        Some(largest) => messages::encode_request_update_ok(largest),
        None => {
            tracing::warn!("REQUEST_UPDATE not answered in time; answering REQUEST_ERROR");
            messages::encode_request_error(RequestErrorCode::Timeout, "update not answered in time")
        }
    };
    if let Ok(message) = message
        && let Err(error) = sender.send(&message).await
    {
        tracing::debug!(%error, "could not answer REQUEST_UPDATE");
    }
}

/// The subscription state a REQUEST_UPDATE applies to, in draft-14's
/// SUBSCRIBE_UPDATE form: the end group is the last group plus 1, 0 for none.
/// A relative filter has no absolute start, so it starts at {0, 0}.
fn update_baseline(
    subscription_request_id: RequestId,
    subscriber_priority: u8,
    forward: bool,
    filter: FilterType,
    delivery_timeout: Option<u64>,
) -> SubscribeUpdate {
    let (start_location, end_group) = filter_range(filter);
    SubscribeUpdate {
        request_id: subscription_request_id,
        subscription_request_id,
        start_location,
        end_group,
        subscriber_priority,
        forward,
        authorization_tokens: vec![],
        delivery_timeout,
        new_group_request: None,
    }
}

fn filter_range(filter: FilterType) -> (Location, u64) {
    let start = filter
        .start_location(None)
        .expect("a filter without a Largest Object has a Start Location");
    (start, filter.update_end_group())
}

/// §10.9: a REQUEST_UPDATE carries only the parameters that change, while
/// draft-14's SUBSCRIBE_UPDATE carries the whole state, so the update is
/// applied to `baseline`. Also returns the SUBSCRIPTION_FILTER the update
/// carries: the baseline cannot hold a relative filter's Start Location.
fn apply_update(
    baseline: &mut SubscribeUpdate,
    request_id: RequestId,
    parameters: Vec<Parameter>,
) -> (SubscribeUpdate, Option<FilterType>) {
    baseline.request_id = request_id;
    baseline.authorization_tokens.clear();
    // A request of this update only, not state the next one starts from.
    baseline.new_group_request = None;
    let mut updated_filter = None;
    for parameter in parameters {
        match parameter {
            Parameter::SubscriberPriority(priority) => baseline.subscriber_priority = priority,
            Parameter::Forward(forward) => baseline.forward = forward,
            Parameter::AuthorizationToken(token) => baseline.authorization_tokens.push(token),
            Parameter::ObjectDeliveryTimeout(timeout) => baseline.delivery_timeout = Some(timeout),
            Parameter::SubscriptionFilter(filter) => {
                (baseline.start_location, baseline.end_group) = filter_range(filter);
                updated_filter = Some(filter);
            }
            Parameter::NewGroupRequest(group) => baseline.new_group_request = Some(group),
            _ => {}
        }
    }
    (baseline.clone(), updated_filter)
}

/// How the stream of a request this side sent began.
enum FirstMessage {
    /// This side cancelled the request (`reader_stop`) before reading it.
    Cancelled,
    Received(Message),
    /// The peer ended its half with FIN before a message.
    Finished,
    /// The peer reset its half before a message.
    Reset,
    /// The connection was lost before a message.
    Closed,
    /// The first bytes do not decode as a message of the stream.
    Malformed(String),
}

impl FirstMessage {
    fn of(received: Option<Result<Option<Message>, StreamReceiveError>>) -> Self {
        match received {
            None => Self::Cancelled,
            Some(Ok(Some(message))) => Self::Received(message),
            Some(Ok(None)) => Self::Finished,
            Some(Err(StreamReceiveError::Closed(ReadError::Reset(_)))) => Self::Reset,
            Some(Err(StreamReceiveError::Closed(_))) => Self::Closed,
            Some(Err(
                StreamReceiveError::Decode(reason) | StreamReceiveError::ProtocolViolation(reason),
            )) => Self::Malformed(reason),
            Some(Err(StreamReceiveError::MalformedTrack(_))) => {
                unreachable!("only object streams report a malformed track")
            }
        }
    }
}

pub(crate) struct OutgoingRequestTask {
    pub(super) connection: Weak<Connection>,
    pub(super) request_id: RequestId,
    pub(super) stream: RequestStream,
    pub(super) receiver: MessageReceiver,
    /// `None` once this side withdrew the request unanswered.
    pub(super) response: tokio::sync::oneshot::Sender<Option<ResponseMessage>>,
    /// Resolves once the caller accepted or dropped the response.
    pub(super) released: tokio::sync::oneshot::Receiver<()>,
    pub(super) group_order: GroupOrder,
}

impl OutgoingRequestTask {
    /// Withdraws the alias of a SUBSCRIBE_OK whose caller stopped waiting;
    /// the stream reset already withdrew the request (§3.3.2).
    pub(super) async fn abandoned(scope: &Scope, response: ResponseMessage) {
        if let ResponseMessage::SubscribeOk(subscribe_ok) = response {
            super::abandon_track_alias(scope, subscribe_ok.request_id, subscribe_ok.track_alias)
                .await;
        }
    }

    pub(super) fn run(self) {
        executor::spawn("draft-18 outgoing request", self.read().in_current_span());
    }

    async fn read(self) {
        let Self {
            connection,
            request_id,
            stream,
            mut receiver,
            response,
            released,
            group_order,
        } = self;
        let RequestStream {
            kind,
            sender,
            reader_stop,
            announced,
            ..
        } = stream;
        // The first message answers this side's request and raises no event.
        let no_wait = std::future::ready(());
        let first =
            FirstMessage::of(receive_unless_cancelled(&mut receiver, &reader_stop, no_wait).await);
        if let FirstMessage::Cancelled = first {
            let _ = response.send(None);
            return;
        }
        let Some(context) = Scope::of(&connection) else {
            return;
        };
        let message = match first {
            FirstMessage::Cancelled => return,
            FirstMessage::Received(message) => message,
            // §3.3.2: the peer cancelled the request instead of answering it.
            FirstMessage::Reset => {
                Self::end_unanswered(&context, request_id).await;
                Message::RequestError(messages::RequestErrorMessage {
                    code: RequestErrorCode::InternalError,
                    reason: "request stream reset".to_string(),
                })
            }
            FirstMessage::Closed => {
                Self::end_unanswered(&context, request_id).await;
                return;
            }
            // §5.1: every request is answered before its stream ends.
            FirstMessage::Finished => {
                close_on_violation(&context, "request stream ended before its response");
                return;
            }
            FirstMessage::Malformed(reason) => {
                close_on_violation(&context, &reason);
                return;
            }
        };
        if let Message::SubscribeOk(ok) = &message {
            context.channel().set_default_publisher_priority(
                request_id,
                messages::default_publisher_priority(&ok.track_properties),
            );
        }
        let Some(first_response) = Self::first_response(request_id, &kind, message, group_order)
        else {
            close_on_violation(&context, "the first response does not match the request");
            return;
        };
        let succeeded = is_success(&first_response);
        let subscribed = matches!(first_response, ResponseMessage::SubscribeOk(_));
        // The subscriber's PUBLISH_OK is where its updates start from.
        let mut baseline = match &first_response {
            ResponseMessage::PublishOk(ok) => Some(update_baseline(
                request_id,
                ok.subscriber_priority,
                ok.forward,
                ok.filter_type,
                ok.delivery_timeout,
            )),
            _ => None,
        };
        if subscribed && !context.channel().subscribe_answered(request_id) {
            // The peer's PUBLISH of the track replaced this SUBSCRIBE, whose
            // stream `withdraw_replaced_subscribe` reset (§5.1).
            let _ = response.send(None);
            Self::abandoned(&context, first_response).await;
            return;
        }
        if let Err(Some(abandoned)) = response.send(Some(first_response)) {
            Self::abandoned(&context, abandoned).await;
            return;
        }
        if !succeeded {
            return;
        }
        drop(context);
        if subscribed {
            // A PUBLISH_DONE right behind waits until the caller registered
            // the receiver and accepted.
            let _ = released.await;
        }
        let mut update_answers = UpdateAnswers::default();
        loop {
            let received = tokio::select! {
                received = receive_unless_cancelled(
                    &mut receiver,
                    &reader_stop,
                    room_for_event(&connection),
                ) => received,
                answer = update_answers.next() => {
                    send_update_answer(&sender, answer).await;
                    continue;
                }
            };
            let Some(context) = Scope::of(&connection) else {
                return;
            };
            let Some(received) = received else {
                Self::withdraw_namespaces(&context, &announced);
                return;
            };
            match received {
                // §10.11: PUBLISH_DONE is the publisher's final message.
                Ok(Some(Message::PublishDone(done))) if kind == RequestStreamKind::Subscribe => {
                    emit(
                        &context,
                        SessionEvent::PublishDone(PublishDoneHandler::new(
                            request_id,
                            done.code,
                            done.stream_count,
                            done.reason,
                        )),
                    );
                    Self::peer_ended(&context, request_id, kind, PeerEnd::PublishDone).await;
                    return;
                }
                Ok(Some(Message::RequestUpdate(update))) if kind == RequestStreamKind::Publish => {
                    if !accept_request_id(&context, update.request_id) {
                        return;
                    }
                    let Some(baseline) = &mut baseline else {
                        unreachable!("an accepted PUBLISH keeps its baseline")
                    };
                    let (update, filter) =
                        apply_update(baseline, update.request_id, update.parameters);
                    update_answers.push(Box::pin(subscription_answer(emit_update(
                        &context, update, filter,
                    ))));
                }
                // Answers to our REQUEST_UPDATE.
                Ok(Some(Message::RequestOk(_))) => {
                    context.channel().answer_update(request_id, Ok(()));
                }
                Ok(Some(Message::RequestError(error))) => {
                    context
                        .channel()
                        .answer_update(request_id, Err((error.code, error.reason)));
                }
                // §6.1: the peer could not open the stream of a PUBLISH; this
                // side can still SUBSCRIBE to the track.
                Ok(Some(Message::PublishBlocked(blocked))) => {
                    let RequestStreamKind::SubscribeTracks(prefix) = &kind else {
                        close_on_violation(&context, "PUBLISH_BLOCKED outside SUBSCRIBE_TRACKS");
                        return;
                    };
                    tracing::info!(request_id, "PUBLISH_BLOCKED on a SUBSCRIBE_TRACKS stream");
                    emit(
                        &context,
                        SessionEvent::PublishBlocked(PublishBlockedHandler::new(
                            prefix,
                            &blocked.track_namespace_suffix,
                            blocked.track_name,
                        )),
                    );
                }
                Ok(Some(Message::Namespace(suffix))) => {
                    let RequestStreamKind::SubscribeNamespace(prefix) = &kind else {
                        close_on_violation(&context, "NAMESPACE outside SUBSCRIBE_NAMESPACE");
                        return;
                    };
                    let namespace = [prefix.as_slice(), suffix.as_slice()].concat();
                    // Raises no event once this side ended the request.
                    announced.announce(namespace.clone(), || {
                        Self::namespace_announced(&context, namespace)
                    });
                }
                Ok(Some(Message::NamespaceDone(suffix))) => {
                    let RequestStreamKind::SubscribeNamespace(prefix) = &kind else {
                        close_on_violation(&context, "NAMESPACE_DONE outside SUBSCRIBE_NAMESPACE");
                        return;
                    };
                    let namespace = [prefix.as_slice(), suffix.as_slice()].concat();
                    let withdrawn = announced.withdraw(&namespace, |request_id| {
                        Self::namespace_withdrawn(&context, namespace.clone(), request_id)
                    });
                    // §10.18: NAMESPACE_DONE must follow its NAMESPACE.
                    if withdrawn == Some(false) {
                        close_on_violation(&context, "NAMESPACE_DONE before its NAMESPACE");
                        return;
                    }
                }
                // The request ends at its first GOAWAY; a second is never read.
                Ok(Some(Message::GoAway(go_away))) => {
                    if !accept_request_go_away(&context, false, &go_away.new_session_uri) {
                        return;
                    }
                    tracing::info!(
                        request_id,
                        new_session_uri = go_away.new_session_uri,
                        "GOAWAY on a request stream; ending the request"
                    );
                    Self::withdraw_namespaces(&context, &announced);
                    Self::peer_ended(&context, request_id, kind, PeerEnd::GoAway).await;
                    return;
                }
                Ok(Some(_)) => {
                    close_on_violation(&context, "unexpected message on a request stream");
                    return;
                }
                Err(
                    StreamReceiveError::Decode(reason)
                    | StreamReceiveError::ProtocolViolation(reason),
                ) => {
                    close_on_violation(&context, &reason);
                    return;
                }
                Err(StreamReceiveError::MalformedTrack(_)) => {
                    unreachable!("only object streams report a malformed track")
                }
                Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => return,
                Ok(None) | Err(StreamReceiveError::Closed(_)) => {
                    Self::withdraw_namespaces(&context, &announced);
                    Self::peer_ended(&context, request_id, kind, PeerEnd::Closed).await;
                    return;
                }
            }
        }
    }

    async fn end_unanswered(scope: &Scope, request_id: RequestId) {
        if let Some(stream) = scope.channel().take_outgoing(request_id)
            && let Err(error) = stream.sender.close().await
        {
            tracing::debug!(%error, "could not end the stream of an unanswered request");
        }
    }

    /// A NAMESPACE reaches the application as draft-14's PUBLISH_NAMESPACE,
    /// under a Request ID made up for it: NAMESPACE takes no response, so
    /// the handler's answer goes nowhere.
    fn namespace_announced(scope: &Scope, namespace: Vec<String>) -> RequestId {
        let request_id = scope.channel().synthetic_request_id();
        emit(
            scope,
            SessionEvent::PublishNamespace(PublishNamespaceHandler::new(
                scope.connection.clone(),
                PublishNamespace {
                    request_id,
                    track_namespace: namespace,
                    authorization_token: vec![],
                    trace_context: None,
                },
            )),
        );
        request_id
    }

    /// §10.18: the end of a SUBSCRIBE_NAMESPACE request withdraws every
    /// namespace it announced.
    fn withdraw_namespaces(scope: &Scope, announced: &AnnouncedNamespaces) {
        announced.withdraw_all(|namespace, request_id| {
            Self::namespace_withdrawn(scope, namespace, request_id)
        });
    }

    fn namespace_withdrawn(scope: &Scope, namespace: Vec<String>, request_id: RequestId) {
        emit(
            scope,
            SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler::new(
                PublishNamespaceDone::new(namespace),
                Some(request_id),
            )),
        );
    }

    fn first_response(
        request_id: RequestId,
        kind: &RequestStreamKind,
        message: Message,
        group_order: GroupOrder,
    ) -> Option<ResponseMessage> {
        Some(match (kind, message) {
            (RequestStreamKind::Subscribe, Message::SubscribeOk(ok)) => {
                match refused_track(&ok.track_properties) {
                    Some((code, reason)) => {
                        ResponseMessage::SubscribeError(request_id, code, reason.to_string())
                    }
                    None => ResponseMessage::SubscribeOk(ok.into_subscribe_ok(request_id)),
                }
            }
            (RequestStreamKind::Subscribe, Message::RequestError(error)) => {
                ResponseMessage::SubscribeError(request_id, error.code, error.reason)
            }
            (RequestStreamKind::TrackStatus, Message::RequestOk(ok)) => {
                ResponseMessage::TrackStatusOk(ok.into_track_status_ok(request_id))
            }
            (RequestStreamKind::TrackStatus, Message::RequestError(error)) => {
                ResponseMessage::TrackStatusError(request_id, error.code, error.reason)
            }
            (RequestStreamKind::Fetch, Message::FetchOk(ok)) => {
                match refused_track(&ok.track_properties) {
                    Some((code, reason)) => {
                        ResponseMessage::FetchError(request_id, code, reason.to_string())
                    }
                    None => ResponseMessage::FetchOk(ok.into_fetch_ok(request_id, group_order)),
                }
            }
            (RequestStreamKind::Fetch, Message::RequestError(error)) => {
                ResponseMessage::FetchError(request_id, error.code, error.reason)
            }
            (RequestStreamKind::Publish, Message::RequestOk(ok)) => {
                ResponseMessage::PublishOk(ok.into_publish_ok(request_id))
            }
            (RequestStreamKind::Publish, Message::RequestError(error)) => {
                ResponseMessage::PublishError(request_id, error.code, error.reason)
            }
            (RequestStreamKind::PublishNamespace(_), Message::RequestOk(_)) => {
                ResponseMessage::PublishNamespaceOk(request_id)
            }
            (RequestStreamKind::PublishNamespace(_), Message::RequestError(error)) => {
                ResponseMessage::PublishNamespaceError(request_id, error.code, error.reason)
            }
            (
                RequestStreamKind::SubscribeNamespace(_) | RequestStreamKind::SubscribeTracks(_),
                Message::RequestOk(_),
            ) => ResponseMessage::SubscribeNameSpaceOk(request_id),
            (
                RequestStreamKind::SubscribeNamespace(_) | RequestStreamKind::SubscribeTracks(_),
                Message::RequestError(error),
            ) => ResponseMessage::SubscribeNameSpaceError(request_id, error.code, error.reason),
            _ => return None,
        })
    }

    /// The peer ended a request this endpoint still had open: raises the
    /// withdrawal draft-14 would have sent as a message, then ends this side's
    /// half with FIN. After a GOAWAY on the request stream (§10.4) the request
    /// ends with GOING_AWAY and its stream is reset, as draft-14 events have
    /// no per-request migration.
    async fn peer_ended(
        scope: &Scope,
        request_id: RequestId,
        kind: RequestStreamKind,
        end: PeerEnd,
    ) {
        let Some(stream) = scope.channel().take_ended_outgoing(request_id) else {
            return;
        };
        let going_away = end == PeerEnd::GoAway;
        let (publish_done_code, request_error_code, reason) = if going_away {
            (
                PublishDoneCode::GoingAway,
                RequestErrorCode::GoingAway,
                "request moved by GOAWAY",
            )
        } else {
            (
                PublishDoneCode::InternalError,
                RequestErrorCode::InternalError,
                "request stream ended",
            )
        };
        let event = match kind {
            RequestStreamKind::Subscribe if end != PeerEnd::PublishDone => {
                Some(SessionEvent::PublishDone(PublishDoneHandler::new(
                    request_id,
                    publish_done_code,
                    0,
                    reason.to_string(),
                )))
            }
            RequestStreamKind::Publish => Some(SessionEvent::Unsubscribe(UnsubscribeHandler::new(
                scope.session.clone(),
                &scope.connection,
                Unsubscribe { request_id },
            ))),
            RequestStreamKind::PublishNamespace(namespace) => {
                let namespace = join_namespace(&namespace);
                // After a GOAWAY, a migration announces the namespace again.
                if !going_away {
                    scope
                        .session
                        .forget_cancelled_namespace(scope.connection.generation, namespace.clone());
                }
                Some(SessionEvent::PublishNamespaceCancel(
                    PublishNamespaceCancelHandler::new(
                        namespace,
                        request_error_code,
                        reason.to_string(),
                    ),
                ))
            }
            _ => None,
        };
        if let Some(event) = event {
            emit(scope, event);
        }
        let ended = if going_away {
            stream
                .sender
                .reset(super::error_codes::stream_reset_code_to_wire(
                    DataStreamResetCode::GoingAway,
                ))
                .await
        } else {
            stream.sender.close().await
        };
        if let Err(error) = ended {
            tracing::debug!(%error, "could not end the stream of a request the peer ended");
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::{Parameter, apply_update, update_baseline};
    use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
        authorization_token::AuthorizationToken, filter_type::FilterType, location::Location,
    };

    #[test]
    fn an_update_applies_only_the_parameters_it_carries() {
        // Arrange
        let mut baseline = update_baseline(2, 10, true, FilterType::LargestObject, Some(500));
        let token = AuthorizationToken::UseValue {
            token_type: 1,
            token_value: Bytes::from_static(b"token"),
        };
        let filter = FilterType::AbsoluteStart {
            location: Location {
                group_id: 4,
                object_id: 1,
            },
        };
        let parameters = vec![
            Parameter::AuthorizationToken(token.clone()),
            Parameter::ObjectDeliveryTimeout(900),
            Parameter::SubscriptionFilter(filter),
        ];

        // Act
        let (update, updated_filter) = apply_update(&mut baseline, 6, parameters);

        // Assert: the priority and forward state are kept from the baseline
        assert_eq!(update.request_id, 6);
        assert_eq!(update.subscription_request_id, 2);
        assert_eq!(update.subscriber_priority, 10);
        assert!(update.forward);
        assert_eq!(update.authorization_tokens, vec![token]);
        assert_eq!(update.delivery_timeout, Some(900));
        assert_eq!(
            update.start_location,
            Location {
                group_id: 4,
                object_id: 1
            }
        );
        assert_eq!(update.end_group, 0);
        assert_eq!(updated_filter, Some(filter));
    }

    #[test]
    fn an_absolute_range_update_ends_one_group_past_its_last() {
        // Arrange
        let mut baseline = update_baseline(2, 10, true, FilterType::LargestObject, None);
        let parameters = vec![Parameter::SubscriptionFilter(FilterType::AbsoluteRange {
            location: Location {
                group_id: 4,
                object_id: 1,
            },
            end_group: 7,
        })];

        // Act
        let (update, _) = apply_update(&mut baseline, 6, parameters);

        // Assert: as in draft-14's SUBSCRIBE_UPDATE
        assert_eq!(
            update.start_location,
            Location {
                group_id: 4,
                object_id: 1
            }
        );
        assert_eq!(update.end_group, 8);
    }

    #[test]
    fn a_range_to_the_largest_group_id_applies_as_an_open_end() {
        // Arrange
        let mut baseline = update_baseline(2, 10, true, FilterType::LargestObject, None);
        let start = Location {
            group_id: 4,
            object_id: 1,
        };
        let parameters = vec![Parameter::SubscriptionFilter(FilterType::AbsoluteRange {
            location: start,
            end_group: u64::MAX,
        })];

        // Act
        let (update, _) = apply_update(&mut baseline, 6, parameters);

        // Assert: the last group plus 1 does not fit in a u64, and an open end holds the same groups
        assert_eq!(update.start_location, start);
        assert_eq!(update.end_group, 0);
    }

    mod properties {
        use bytes::BytesMut;
        use proptest::{collection::vec, prelude::*};

        use super::super::{apply_update, update_baseline};
        use crate::modules::moqt::control_plane::control_messages::messages::{
            parameters::{authorization_token::AuthorizationToken, filter_type::FilterType},
            subscribe_update::SubscribeUpdate,
        };
        use crate::modules::moqt::version::draft18::{
            messages::{Message, decode_message, encode_request_update, take_message},
            parameters::Parameter,
        };
        use crate::modules::test_support::control_message_strategies::{
            draft18_filter_type, draft18_subscribe_update,
        };
        use crate::modules::test_support::object_strategies::vi64;

        fn decode_parameters(mut framed: BytesMut) -> (u64, Vec<Parameter>) {
            let (message_type, payload) = take_message(&mut framed).unwrap();
            match decode_message(message_type, payload) {
                Ok(Message::RequestUpdate(update)) => (update.request_id, update.parameters),
                decoded => panic!("decoded {decoded:?}"),
            }
        }

        /// Why draft-18 cannot send an update of the model: a DELETE token
        /// has no alias in the model (§10.2.2), and an `end_group` equal to
        /// the start group, a range of no group, has no End Group Delta
        /// (§5.1.2).
        fn unsendable(update: &SubscribeUpdate) -> bool {
            update
                .authorization_tokens
                .contains(&AuthorizationToken::Delete)
                || (update.end_group != 0 && update.end_group - 1 < update.start_location.group_id)
        }

        /// Whether a filter holds `group`, as §5.1.2 states it.
        fn filter_holds(filter: &FilterType, group: u64) -> bool {
            match filter {
                FilterType::AbsoluteStart { location } => group >= location.group_id,
                FilterType::AbsoluteRange {
                    location,
                    end_group,
                } => (location.group_id..=*end_group).contains(&group),
                FilterType::LargestObject | FilterType::NextGroupStart => true,
            }
        }

        /// Whether the model's range holds `group`: `end_group` is the last
        /// group plus 1, or 0 for an open end.
        fn update_holds(update: &SubscribeUpdate, group: u64) -> bool {
            group >= update.start_location.group_id
                && (update.end_group == 0 || group < update.end_group)
        }

        proptest! {
            #[test]
            fn request_updates_carry_the_model_updates_but_cannot_unset_a_delivery_timeout(
                delivery_timeout in proptest::option::of(vi64()),
                updates in vec(draft18_subscribe_update(), 1..8),
            ) {
                // Arrange
                let mut baseline =
                    update_baseline(2, 128, true, FilterType::LargestObject, delivery_timeout);
                let mut expected = baseline.clone();

                for update in updates {
                    // Act
                    let encoded = encode_request_update(update.request_id, &update);

                    // Assert: a parameter a REQUEST_UPDATE omits keeps its value (§10.9), and NEW_GROUP_REQUEST goes in its own update
                    prop_assert_eq!(encoded.is_err(), unsendable(&update));
                    let Ok(framed) = encoded else { continue };
                    let (request_id, parameters) = decode_parameters(framed);
                    let (applied, _) = apply_update(&mut baseline, request_id, parameters);
                    expected = SubscribeUpdate {
                        subscription_request_id: expected.subscription_request_id,
                        delivery_timeout: update.delivery_timeout.or(expected.delivery_timeout),
                        new_group_request: None,
                        ..update
                    };
                    prop_assert_eq!(&applied, &expected);
                    prop_assert_eq!(&baseline, &expected);
                }
            }

            #[test]
            fn a_received_filter_holds_the_same_groups_once_applied(
                filter in draft18_filter_type(),
                group in vi64(),
            ) {
                // Arrange: a received range never ends before its start, as End Group Delta is unsigned
                prop_assume!(!matches!(
                    filter,
                    FilterType::AbsoluteRange { location, end_group } if end_group < location.group_id
                ));
                let mut baseline = update_baseline(2, 128, true, FilterType::LargestObject, None);
                let start = match filter {
                    FilterType::AbsoluteStart { location } | FilterType::AbsoluteRange { location, .. } => location.group_id,
                    FilterType::LargestObject | FilterType::NextGroupStart => 0,
                };
                let end = match filter {
                    FilterType::AbsoluteRange { end_group, .. } => end_group,
                    _ => u64::MAX,
                };

                // Act
                let (applied, carried) =
                    apply_update(&mut baseline, 4, vec![Parameter::SubscriptionFilter(filter)]);

                // Assert: a relative filter's groups are decided by the publisher, so its range is every group
                prop_assert_eq!(carried, Some(filter));
                for group in [group, start.wrapping_sub(1), start, end, end.wrapping_add(1)] {
                    prop_assert_eq!(update_holds(&applied, group), filter_holds(&filter, group), "group {}", group);
                }
            }
        }
    }
}
