use std::sync::Weak;

use futures::FutureExt;
use tokio::sync::{Notify, watch};
use tracing::Instrument;

use super::{
    accept_request_error, accept_request_go_away, accept_request_id, accept_request_ok,
    close_on_bad_message, close_on_violation, emit, receive_unless_cancelled, refused_track,
    room_for_event,
    updates::{
        UpdateAnswers, apply_update, emit_update, send_update_answer, subscription_answer,
        update_baseline,
    },
};
use crate::modules::moqt::names::TrackNamespace;
use crate::{
    SessionEvent,
    modules::{
        executor,
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::{
                    parameters::group_order::GroupOrder, publish_namespace::PublishNamespace,
                    publish_namespace_done::PublishNamespaceDone,
                },
                enums::ResponseMessage,
                error_codes::{DataStreamResetCode, PublishDoneCode, RequestErrorCode},
                handler::{
                    publish_blocked_handler::PublishBlockedHandler,
                    publish_done_handler::PublishDoneHandler,
                    publish_namespace_cancel_handler::PublishNamespaceCancelHandler,
                    publish_namespace_done_handler::PublishNamespaceDoneHandler,
                    publish_namespace_handler::PublishNamespaceHandler,
                    unsubscribe_handler::UnsubscribeHandler,
                },
            },
            data_plane::stream::stream_receiver::FrameReceiveError,
            domains::connection::{Connection, RequestRef, WireRequestId, WireTrackAlias},
            version::draft18::{
                AnnouncedNamespaces, RequestEnd, RequestStream, RequestStreamKind, Scope,
                cancelled, error_codes,
                message_stream::MessageReceiver,
                messages::{self, Message},
                sent_requests::{abandon_track_alias, is_success},
            },
        },
        transport::read_error::ReadError,
    },
};

#[derive(PartialEq)]
enum PeerEnd {
    Closed,
    Reset,
    GoAway,
    PublishDone,
}

enum FirstMessage {
    Cancelled,
    Received(Message),
    Finished,
    Reset(u64),
    Closed,
    Malformed(Option<TerminationErrorCode>, String),
}

const MOVED_BY_GOAWAY: &str = "request moved by GOAWAY";

struct SignalPeerEnded(watch::Sender<bool>);

impl Drop for SignalPeerEnded {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

async fn wait_for_drain(drain: &mut watch::Receiver<bool>) {
    let _ = drain.wait_for(|draining| *draining).await;
}

async fn drain_until_peer_ends(receiver: &mut MessageReceiver, reader_stop: &Notify) {
    loop {
        tokio::select! {
            biased;
            () = reader_stop.notified() => {
                receiver.stop(cancelled());
                return;
            }
            received = receiver.receive() => {
                if !matches!(received, Ok(Some(_))) {
                    return;
                }
            }
        }
    }
}

impl FirstMessage {
    fn of(received: Option<Result<Option<Message>, FrameReceiveError>>) -> Self {
        match received {
            None => Self::Cancelled,
            Some(Ok(Some(message))) => Self::Received(message),
            Some(Ok(None)) => Self::Finished,
            Some(Err(FrameReceiveError::Closed(ReadError::Reset(code)))) => Self::Reset(code),
            Some(Err(FrameReceiveError::Closed(_))) => Self::Closed,
            Some(Err(FrameReceiveError::Decode { code, reason })) => Self::Malformed(code, reason),
        }
    }
}

/// The REQUEST_ERROR standing for a request stream the peer reset: the reset
/// code's namesake among the request error codes, else INTERNAL_ERROR.
fn reset_rejection(wire_code: u64) -> messages::RequestErrorMessage {
    let reset_code = error_codes::stream_reset_code_from_wire(wire_code);
    let code = match reset_code {
        DataStreamResetCode::GoingAway => RequestErrorCode::GoingAway,
        DataStreamResetCode::ExpiredAuthToken => RequestErrorCode::ExpiredAuthToken,
        DataStreamResetCode::ExcessiveLoad => RequestErrorCode::ExcessiveLoad,
        DataStreamResetCode::MalformedTrack => RequestErrorCode::MalformedTrack,
        _ => RequestErrorCode::InternalError,
    };
    messages::RequestErrorMessage {
        code,
        reason: format!("request stream reset with code {wire_code:#x}"),
        redirect: None,
    }
}

pub(crate) struct OutgoingRequestTask {
    pub(crate) connection: Weak<Connection>,
    pub(crate) request_id: WireRequestId,
    pub(crate) stream: RequestStream,
    pub(crate) receiver: MessageReceiver,
    pub(crate) response: tokio::sync::oneshot::Sender<Option<ResponseMessage>>,
    pub(crate) released: tokio::sync::oneshot::Receiver<()>,
    pub(crate) group_order: GroupOrder,
}

impl OutgoingRequestTask {
    pub(crate) async fn abandoned(scope: &Scope, response: ResponseMessage) {
        if let ResponseMessage::SubscribeOk(subscribe_ok) = response {
            abandon_track_alias(
                scope,
                WireRequestId::new(subscribe_ok.request_id),
                WireTrackAlias::new(subscribe_ok.track_alias),
            )
            .await;
        }
    }

    pub(crate) fn run(self) {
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
            reader_ending,
            answering,
            drain,
            peer_ended,
            announced,
            ..
        } = stream;
        let _peer_ended = SignalPeerEnded(peer_ended);
        let mut draining = drain.subscribe();
        let no_wait = std::future::ready(());
        let first = tokio::select! {
            biased;
            () = wait_for_drain(&mut draining) => {
                if let Some(context) = Scope::of(&connection) {
                    Self::withdraw_namespaces(&context, &announced);
                }
                let _ = response.send(None);
                drain_until_peer_ends(&mut receiver, &reader_stop).await;
                return;
            }
            received = receive_unless_cancelled(&mut receiver, &reader_stop, no_wait) => {
                FirstMessage::of(received)
            }
        };
        if let FirstMessage::Cancelled = first {
            let _ = response.send(None);
            return;
        }
        let Some(context) = Scope::of(&connection) else {
            return;
        };
        let (message, unanswered_end) = match first {
            FirstMessage::Cancelled => return,
            FirstMessage::Received(Message::GoAway(go_away)) => {
                if !accept_request_go_away(&context, false, &go_away.new_session_uri) {
                    return;
                }
                tracing::info!(
                    request_id = request_id.get(),
                    new_session_uri = go_away.new_session_uri,
                    "GOAWAY on a request stream; ending the request"
                );
                let rejection = messages::RequestErrorMessage {
                    code: RequestErrorCode::GoingAway,
                    reason: MOVED_BY_GOAWAY.to_string(),
                    redirect: None,
                };
                (Message::RequestError(rejection), Some(PeerEnd::GoAway))
            }
            FirstMessage::Received(message) => (message, None),
            FirstMessage::Reset(code) => (
                Message::RequestError(reset_rejection(code)),
                Some(PeerEnd::Closed),
            ),
            FirstMessage::Closed => {
                Self::end_unanswered(&context, request_id, PeerEnd::Closed).await;
                return;
            }
            FirstMessage::Finished => {
                close_on_violation(&context, "request stream ended before its response");
                return;
            }
            FirstMessage::Malformed(code, reason) => {
                close_on_bad_message(&context, code, &reason);
                return;
            }
        };
        if let Message::RequestError(error) = &message
            && !accept_request_error(&context, &kind, error)
        {
            return;
        }
        if let Message::RequestOk(ok) = &message
            && !accept_request_ok(&context, Some(&kind), ok)
        {
            return;
        }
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
        if kind == RequestStreamKind::Subscribe
            && !context
                .channel()
                .requests()
                .subscriptions
                .subscribe_answered(request_id, subscribed)
        {
            let _ = response.send(None);
            Self::abandoned(&context, first_response).await;
            return;
        }
        if let Some(end) = unanswered_end {
            Self::end_unanswered(&context, request_id, end).await;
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
            let _ = released.await;
        }
        let answering = answering.subscribe();
        let mut update_answers = UpdateAnswers::default();
        loop {
            let received = tokio::select! {
                biased;
                () = wait_for_drain(&mut draining) => {
                    if let Some(context) = Scope::of(&connection) {
                        Self::withdraw_namespaces(&context, &announced);
                    }
                    drain_until_peer_ends(&mut receiver, &reader_stop).await;
                    return;
                }
                () = reader_ending.notified() => {
                    while let Some(answer) = update_answers.next().now_or_never() {
                        send_update_answer(&sender, answer).await;
                    }
                    drop(answering);
                    reader_stop.notified().await;
                    receiver.stop(cancelled());
                    return;
                }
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
                Ok(Some(Message::PublishDone(done))) if kind == RequestStreamKind::Subscribe => {
                    emit(
                        &context,
                        SessionEvent::PublishDone(PublishDoneHandler::new(
                            RequestRef::Wire(request_id),
                            done.code,
                            done.stream_count,
                            done.reason,
                        )),
                    );
                    Self::peer_ended(&context, request_id, kind, PeerEnd::PublishDone).await;
                    return;
                }
                Ok(Some(Message::RequestUpdate(update))) if kind == RequestStreamKind::Publish => {
                    if !accept_request_id(&context, WireRequestId::new(update.request_id)) {
                        return;
                    }
                    context
                        .channel()
                        .mark_delivered(WireRequestId::new(update.request_id));
                    let Some(baseline) = &mut baseline else {
                        unreachable!("an accepted PUBLISH keeps its baseline")
                    };
                    let (update, filter) = apply_update(
                        baseline,
                        WireRequestId::new(update.request_id),
                        update.parameters,
                    );
                    update_answers.push(Box::pin(subscription_answer(emit_update(
                        &context, update, filter,
                    ))));
                }
                Ok(Some(Message::RequestOk(ok))) => {
                    if !accept_request_ok(&context, None, &ok) {
                        return;
                    }
                    context
                        .channel()
                        .answer_update(request_id, Ok(ok.largest_object()));
                }
                Ok(Some(Message::RequestError(error))) => {
                    if !accept_request_error(&context, &kind, &error) {
                        return;
                    }
                    context
                        .channel()
                        .answer_update(request_id, Err((error.code, error.reason)));
                }
                Ok(Some(Message::PublishBlocked(blocked))) => {
                    let RequestStreamKind::SubscribeTracks(prefix) = &kind else {
                        close_on_violation(&context, "PUBLISH_BLOCKED outside SUBSCRIBE_TRACKS");
                        return;
                    };
                    tracing::info!(
                        request_id = request_id.get(),
                        "PUBLISH_BLOCKED on a SUBSCRIBE_TRACKS stream"
                    );
                    emit(
                        &context,
                        SessionEvent::PublishBlocked(PublishBlockedHandler::new(
                            prefix,
                            &blocked.track_namespace_suffix,
                            &blocked.track_name,
                        )),
                    );
                }
                Ok(Some(Message::Namespace(suffix))) => {
                    let RequestStreamKind::SubscribeNamespace(prefix) = &kind else {
                        close_on_violation(&context, "NAMESPACE outside SUBSCRIBE_NAMESPACE");
                        return;
                    };
                    let namespace = prefix.concat(&suffix);
                    announced.announce(namespace.clone(), || {
                        Self::namespace_announced(&context, namespace)
                    });
                }
                Ok(Some(Message::NamespaceDone(suffix))) => {
                    let RequestStreamKind::SubscribeNamespace(prefix) = &kind else {
                        close_on_violation(&context, "NAMESPACE_DONE outside SUBSCRIBE_NAMESPACE");
                        return;
                    };
                    let namespace = prefix.concat(&suffix);
                    let withdrawn = announced.withdraw(&namespace, |request_id| {
                        Self::namespace_withdrawn(&context, namespace.clone(), request_id)
                    });
                    if withdrawn == Some(false) {
                        close_on_violation(&context, "NAMESPACE_DONE before its NAMESPACE");
                        return;
                    }
                }
                Ok(Some(Message::GoAway(go_away))) => {
                    if !accept_request_go_away(&context, false, &go_away.new_session_uri) {
                        return;
                    }
                    tracing::info!(
                        request_id = request_id.get(),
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
                Err(FrameReceiveError::Decode { code, reason }) => {
                    close_on_bad_message(&context, code, &reason);
                    return;
                }
                Err(FrameReceiveError::Closed(ReadError::ConnectionLost)) => return,
                Err(FrameReceiveError::Closed(ReadError::Reset(_))) => {
                    Self::withdraw_namespaces(&context, &announced);
                    Self::peer_ended(&context, request_id, kind, PeerEnd::Reset).await;
                    return;
                }
                Ok(None) | Err(FrameReceiveError::Closed(_)) => {
                    Self::withdraw_namespaces(&context, &announced);
                    Self::peer_ended(&context, request_id, kind, PeerEnd::Closed).await;
                    return;
                }
            }
        }
    }

    async fn end_unanswered(scope: &Scope, request_id: WireRequestId, end: PeerEnd) {
        if let Some(stream) = scope
            .channel()
            .take_outgoing(request_id, RequestEnd::Closed)
        {
            Self::end_half(stream, end).await;
        }
    }

    /// Ends this side's half of a request stream the peer ended.
    async fn end_half(stream: RequestStream, end: PeerEnd) {
        let ended = if end == PeerEnd::GoAway {
            stream
                .sender
                .reset(error_codes::stream_reset_code_to_wire(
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

    fn namespace_announced(scope: &Scope, namespace: TrackNamespace) -> WireRequestId {
        let request_id = scope.channel().synthetic_request_id();
        emit(
            scope,
            SessionEvent::PublishNamespace(PublishNamespaceHandler::without_response(
                scope.connection.clone(),
                PublishNamespace {
                    request_id: request_id.get(),
                    track_namespace: namespace,
                    authorization_token: vec![],
                    trace_context: None,
                },
            )),
        );
        request_id
    }

    fn withdraw_namespaces(scope: &Scope, announced: &AnnouncedNamespaces) {
        announced.withdraw_all(|namespace, request_id| {
            Self::namespace_withdrawn(scope, namespace, request_id)
        });
    }

    fn namespace_withdrawn(scope: &Scope, namespace: TrackNamespace, request_id: WireRequestId) {
        emit(
            scope,
            SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler::new(
                PublishNamespaceDone::new(namespace),
                Some(request_id.get()),
            )),
        );
    }

    fn first_response(
        request_id: WireRequestId,
        kind: &RequestStreamKind,
        message: Message,
        group_order: GroupOrder,
    ) -> Option<ResponseMessage> {
        Some(match (kind, message) {
            (RequestStreamKind::Subscribe, Message::SubscribeOk(ok)) => {
                match refused_track(request_id, &ok.track_properties) {
                    Some(rejection) => ResponseMessage::SubscribeError(rejection),
                    None => ResponseMessage::SubscribeOk(ok.into_subscribe_ok(request_id.get())),
                }
            }
            (RequestStreamKind::Subscribe, Message::RequestError(error)) => {
                ResponseMessage::SubscribeError(error.into_rejection(request_id.get()))
            }
            (RequestStreamKind::TrackStatus, Message::RequestOk(ok)) => {
                ResponseMessage::TrackStatusOk(ok.into_track_status_ok(request_id.get()))
            }
            (RequestStreamKind::TrackStatus, Message::RequestError(error)) => {
                ResponseMessage::TrackStatusError(error.into_rejection(request_id.get()))
            }
            (RequestStreamKind::Fetch, Message::FetchOk(ok)) => {
                match refused_track(request_id, &ok.track_properties) {
                    Some(rejection) => ResponseMessage::FetchError(rejection),
                    None => {
                        ResponseMessage::FetchOk(ok.into_fetch_ok(request_id.get(), group_order))
                    }
                }
            }
            (RequestStreamKind::Fetch, Message::RequestError(error)) => {
                ResponseMessage::FetchError(error.into_rejection(request_id.get()))
            }
            (RequestStreamKind::Publish, Message::RequestOk(ok)) => {
                ResponseMessage::PublishOk(ok.into_publish_ok(request_id.get()))
            }
            (RequestStreamKind::Publish, Message::RequestError(error)) => {
                ResponseMessage::PublishError(error.into_rejection(request_id.get()))
            }
            (RequestStreamKind::PublishNamespace(_), Message::RequestOk(_)) => {
                ResponseMessage::PublishNamespaceOk
            }
            (RequestStreamKind::PublishNamespace(_), Message::RequestError(error)) => {
                ResponseMessage::PublishNamespaceError(error.into_rejection(request_id.get()))
            }
            (
                RequestStreamKind::SubscribeNamespace(_) | RequestStreamKind::SubscribeTracks(_),
                Message::RequestOk(_),
            ) => ResponseMessage::SubscribeNameSpaceOk,
            (
                RequestStreamKind::SubscribeNamespace(_) | RequestStreamKind::SubscribeTracks(_),
                Message::RequestError(error),
            ) => ResponseMessage::SubscribeNameSpaceError(error.into_rejection(request_id.get())),
            _ => return None,
        })
    }

    async fn peer_ended(
        scope: &Scope,
        request_id: WireRequestId,
        kind: RequestStreamKind,
        end: PeerEnd,
    ) {
        let Some(stream) = scope
            .channel()
            .take_outgoing(request_id, RequestEnd::PeerWithdrawal)
        else {
            return;
        };
        // After a FIN the response stream may still be on its way.
        if kind == RequestStreamKind::Fetch && matches!(end, PeerEnd::Reset | PeerEnd::GoAway) {
            scope.connection.end_pending_fetch(request_id);
        }
        let going_away = end == PeerEnd::GoAway;
        let (publish_done_code, request_error_code, reason) = if going_away {
            (
                PublishDoneCode::GoingAway,
                RequestErrorCode::GoingAway,
                MOVED_BY_GOAWAY,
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
                    RequestRef::Wire(request_id),
                    publish_done_code,
                    0,
                    reason.to_string(),
                )))
            }
            RequestStreamKind::Publish => Some(SessionEvent::Unsubscribe(UnsubscribeHandler::new(
                scope.session.clone(),
                RequestRef::Wire(request_id),
            ))),
            RequestStreamKind::PublishNamespace(namespace) => {
                // A session that follows GOAWAY keeps the record for its next connection.
                if !(going_away && scope.session.follows_go_away()) {
                    scope.session.forget_ended_namespace_request(
                        scope.connection.generation,
                        scope.connection.logical_request_id(request_id),
                    );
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
        Self::end_half(stream, end).await;
    }
}

#[cfg(test)]
mod model_based_tests;
