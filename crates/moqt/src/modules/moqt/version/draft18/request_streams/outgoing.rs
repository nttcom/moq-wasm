use std::sync::Weak;

use futures::FutureExt;
use tokio::sync::{Notify, watch};
use tracing::Instrument;

use super::{
    super::{RequestTerms, Revision, codec::CloseCode},
    CloseUpdates, TOO_MANY_FILTER_RANGES, accept_request_error, accept_request_go_away,
    accept_request_id, accept_request_ok, close_on_bad_message, close_on_violation, emit,
    receive_unless_cancelled, refuse_update, refused_track, room_for_event,
    updates::{
        DueUpdate, UpdateAnswers, apply_range_filters, apply_update, due_refusal, emit_update,
        send_update_answer, subscription_answer, update_baseline,
    },
};
use crate::modules::moqt::names::TrackNamespace;
use crate::{
    SessionEvent,
    modules::{
        executor,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::{group_order::GroupOrder, range_filter::FilterKind},
                    publish_namespace::PublishNamespace,
                    publish_namespace_done::PublishNamespaceDone,
                },
                enums::{RequestId, ResponseMessage},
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
            data_plane::stream::stream_receiver::StreamReceiveError,
            domains::connection::Connection,
            version::draft18::{
                AnnouncedNamespaces, RequestEnd, RequestStream, RequestStreamKind, Scope, abandon,
                cancelled, error_codes,
                message_stream::MessageReceiver,
                messages::{self, Message},
                sent_requests::{abandon_track_alias, is_success},
                served_fill::FillDefaults,
            },
        },
        transport::read_error::ReadError,
    },
};

#[derive(PartialEq)]
enum PeerEnd {
    Closed,
    GoAway,
    PublishDone,
}

enum FirstMessage {
    Cancelled,
    Received(Box<Message>),
    Finished,
    Reset(u64),
    Closed,
    Malformed(String),
}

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
    fn of(received: Option<Result<Option<Message>, StreamReceiveError>>) -> Self {
        match received {
            None => Self::Cancelled,
            Some(Ok(Some(message))) => Self::Received(Box::new(message)),
            Some(Ok(None)) => Self::Finished,
            Some(Err(StreamReceiveError::Closed(ReadError::Reset(code)))) => Self::Reset(code),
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

/// The REQUEST_ERROR standing for a request stream the peer reset: the reset
/// code's namesake among the request error codes, else INTERNAL_ERROR.
fn reset_rejection(revision: Revision, wire_code: u64) -> messages::RequestErrorMessage {
    let reset_code = error_codes::stream_reset_code_from_wire(revision, wire_code);
    let code = match reset_code {
        DataStreamResetCode::GoingAway => RequestErrorCode::GoingAway,
        DataStreamResetCode::ExpiredAuthToken => RequestErrorCode::ExpiredAuthToken,
        DataStreamResetCode::ExcessiveLoad => RequestErrorCode::ExcessiveLoad,
        DataStreamResetCode::MalformedTrack => RequestErrorCode::MalformedTrack,
        _ => RequestErrorCode::InternalError,
    };
    messages::RequestErrorMessage {
        code,
        ..internal_rejection(format!("request stream reset with code {wire_code:#x}"))
    }
}

fn internal_rejection(reason: String) -> messages::RequestErrorMessage {
    messages::RequestErrorMessage {
        code: RequestErrorCode::InternalError,
        reason,
        redirect: None,
    }
}

pub(crate) struct OutgoingRequestTask {
    pub(crate) connection: Weak<Connection>,
    pub(crate) request_id: RequestId,
    pub(crate) stream: RequestStream,
    pub(crate) receiver: MessageReceiver,
    pub(crate) response: tokio::sync::oneshot::Sender<Option<ResponseMessage>>,
    pub(crate) released: tokio::sync::oneshot::Receiver<()>,
    pub(crate) group_order: GroupOrder,
}

impl OutgoingRequestTask {
    pub(crate) async fn abandoned(scope: &Scope, response: ResponseMessage) {
        if let ResponseMessage::SubscribeOk(subscribe_ok) = response {
            abandon_track_alias(scope, subscribe_ok.request_id, subscribe_ok.track_alias).await;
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
            terms,
            kind,
            sender,
            reader_stop,
            drain,
            peer_ended,
            announced,
            update_waiters,
            ..
        } = stream;
        let _updates = CloseUpdates(update_waiters.clone());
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
        let revision = context.revision();
        let (message, reset) = match first {
            FirstMessage::Cancelled => return,
            FirstMessage::Received(message) => (*message, false),
            FirstMessage::Reset(code) => {
                (Message::RequestError(reset_rejection(revision, code)), true)
            }
            // draft-23 §6.4.2.2 fails the request; draft-18 closes the session.
            FirstMessage::Finished if revision == Revision::Draft23 => (
                Message::RequestError(internal_rejection(
                    "request stream ended before its response".to_string(),
                )),
                true,
            ),
            FirstMessage::Closed => {
                Self::end_unanswered(&context, request_id).await;
                return;
            }
            FirstMessage::Finished => {
                close_on_violation(&context, None, "request stream ended before its response");
                return;
            }
            FirstMessage::Malformed(reason) => {
                close_on_bad_message(&context, &receiver, &reason);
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
        let Some(first_response) =
            Self::first_response(revision, terms, request_id, &kind, message, group_order)
        else {
            close_on_violation(
                &context,
                CloseCode::UnexpectedMessage,
                "the first response does not match the request",
            );
            return;
        };
        let succeeded = is_success(&first_response);
        let subscribed = matches!(first_response, ResponseMessage::SubscribeOk(_));
        let mut baseline = match &first_response {
            ResponseMessage::PublishOk(ok) => Some((
                update_baseline(
                    request_id,
                    ok.subscriber_priority,
                    ok.forward,
                    ok.filter_type,
                    ok.delivery_timeout,
                ),
                FillDefaults {
                    filter: ok.filter_type,
                    group_order: ok.group_order,
                },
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
        if reset {
            Self::end_unanswered(&context, request_id).await;
        }
        if let Err(Some(abandoned)) = response.send(Some(first_response)) {
            Self::abandoned(&context, abandoned).await;
            return;
        }
        if !succeeded {
            return;
        }
        drop(context);
        let mut range_filters = stream.tracks.range_filters.clone();
        if subscribed {
            let _ = released.await;
        }
        let mut update_answers = UpdateAnswers::<DueUpdate>::default();
        // A draft-23 subscriber's FIN ends only its messages (§6.4.2.2): the
        // PUBLISH stays Established until PUBLISH_DONE, and after the FIN its
        // STOP_SENDING is what cancels it (§3.1.2).
        let fin_leaves_publish_open =
            kind == RequestStreamKind::Publish && revision == Revision::Draft23;
        let mut watching_stop = fin_leaves_publish_open;
        let mut reading = true;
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
                received = receive_unless_cancelled(
                    &mut receiver,
                    &reader_stop,
                    room_for_event(&connection),
                ), if reading => received,
                () = reader_stop.notified(), if !reading => return,
                stopped = sender.stopped(), if watching_stop => {
                    // `None`: this side ended its half itself.
                    watching_stop = false;
                    if stopped.is_some() && let Some(context) = Scope::of(&connection) {
                        Self::peer_ended(&context, request_id, kind, PeerEnd::Closed).await;
                        return;
                    }
                    if !reading {
                        return;
                    }
                    continue;
                }
                answer = update_answers.next() => {
                    match answer {
                        DueUpdate::Subscription(answer) => {
                            send_update_answer(revision, &sender, answer).await;
                            continue;
                        }
                        DueUpdate::Refusal(code, reason) => {
                            if let Some(context) = Scope::of(&connection) {
                                // Claimed first, as aborting the fills wakes
                                // a waiting PUBLISH_DONE.
                                if !context.channel().claim_publish_done(request_id) {
                                    return;
                                }
                                context.channel().abort_fills(request_id).await;
                            }
                            refuse_update(revision, &sender, true, code, reason).await;
                            if let Some(context) = Scope::of(&connection) {
                                Self::peer_ended(&context, request_id, kind, PeerEnd::PublishDone)
                                    .await;
                            }
                            return;
                        }
                        DueUpdate::NamespacePrefix { .. } | DueUpdate::Silent => {
                            unreachable!("a PUBLISH stream takes no prefix and gates no answer")
                        }
                    }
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
                    context.channel().mark_delivered(update.request_id);
                    let Some((baseline, defaults)) = &mut baseline else {
                        unreachable!("an accepted PUBLISH keeps its baseline")
                    };
                    if update
                        .range_filters
                        .kinds()
                        .contains(&FilterKind::TrackProperty)
                    {
                        close_on_violation(
                            &context,
                            CloseCode::InvalidParameter,
                            "a range filter the updated request does not take",
                        );
                        return;
                    }
                    if !apply_range_filters(
                        &mut range_filters,
                        &update.range_filters,
                        context.channel().max_filter_ranges(),
                    ) {
                        update_answers.push(due_refusal(
                            RequestErrorCode::InvalidFilter,
                            TOO_MANY_FILTER_RANGES,
                        ));
                        reading = false;
                        watching_stop = true;
                        update_waiters.close();
                        continue;
                    }
                    let (mut applied, filter) =
                        apply_update(baseline, update.request_id, update.parameters);
                    applied.range_filters = update.range_filters;
                    let admitted = context.channel().admit_update_fill(
                        defaults,
                        &applied,
                        filter,
                        update.fill,
                        &range_filters,
                    );
                    match admitted {
                        Ok(fill) => update_answers.push(Box::pin(
                            subscription_answer(emit_update(&context, applied, filter, fill))
                                .map(DueUpdate::Subscription),
                        )),
                        Err((code, reason)) => {
                            update_answers.push(due_refusal(code, reason));
                            reading = false;
                            watching_stop = true;
                            update_waiters.close();
                        }
                    }
                }
                Ok(Some(Message::RefusedUpdate {
                    request_id: update_id,
                    code,
                    reason,
                })) if kind == RequestStreamKind::Publish => {
                    if !accept_request_id(&context, update_id) {
                        return;
                    }
                    update_answers.push(due_refusal(code, reason));
                    reading = false;
                    watching_stop = true;
                    update_waiters.close();
                }
                Ok(Some(Message::PublishStateNotify)) if kind == RequestStreamKind::Subscribe => {}
                Ok(Some(Message::PublishStateNotify)) if kind == RequestStreamKind::Publish => {
                    close_on_violation(
                        &context,
                        CloseCode::RoleViolation,
                        "a publisher received PUBLISH_STATE_NOTIFY",
                    );
                    return;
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
                        close_on_violation(
                            &context,
                            CloseCode::UnexpectedMessage,
                            "PUBLISH_BLOCKED outside SUBSCRIBE_TRACKS",
                        );
                        return;
                    };
                    tracing::info!(request_id, "PUBLISH_BLOCKED on a SUBSCRIBE_TRACKS stream");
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
                        close_on_violation(
                            &context,
                            CloseCode::UnexpectedMessage,
                            "NAMESPACE outside SUBSCRIBE_NAMESPACE",
                        );
                        return;
                    };
                    let namespace = prefix.concat(&suffix);
                    announced.announce(namespace.clone(), || {
                        Self::namespace_announced(&context, namespace)
                    });
                }
                Ok(Some(Message::NamespaceDone(suffix))) => {
                    let RequestStreamKind::SubscribeNamespace(prefix) = &kind else {
                        close_on_violation(
                            &context,
                            CloseCode::UnexpectedMessage,
                            "NAMESPACE_DONE outside SUBSCRIBE_NAMESPACE",
                        );
                        return;
                    };
                    let namespace = prefix.concat(&suffix);
                    let withdrawn = announced.withdraw(&namespace, |request_id| {
                        Self::namespace_withdrawn(&context, namespace.clone(), request_id)
                    });
                    if withdrawn == Some(false) {
                        close_on_violation(&context, None, "NAMESPACE_DONE before its NAMESPACE");
                        return;
                    }
                }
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
                    close_on_violation(
                        &context,
                        CloseCode::UnexpectedMessage,
                        "unexpected message on a request stream",
                    );
                    return;
                }
                Err(
                    StreamReceiveError::Decode(reason)
                    | StreamReceiveError::ProtocolViolation(reason),
                ) => {
                    close_on_bad_message(&context, &receiver, &reason);
                    return;
                }
                Err(StreamReceiveError::MalformedTrack(_)) => {
                    unreachable!("only object streams report a malformed track")
                }
                Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => return,
                Ok(None) if fin_leaves_publish_open => {
                    tracing::debug!(request_id, "subscriber finished its PUBLISH stream");
                    reading = false;
                    update_waiters.close();
                    if !watching_stop {
                        return;
                    }
                }
                Ok(None) | Err(StreamReceiveError::Closed(_)) => {
                    Self::withdraw_namespaces(&context, &announced);
                    Self::peer_ended(&context, request_id, kind, PeerEnd::Closed).await;
                    return;
                }
            }
        }
    }

    async fn end_unanswered(scope: &Scope, request_id: RequestId) {
        if let Some(stream) = scope
            .channel()
            .take_outgoing(request_id, RequestEnd::Closed)
            && let Err(error) = abandon(scope.revision(), &stream.sender).await
        {
            tracing::debug!(%error, "could not end the stream of an unanswered request");
        }
    }

    fn namespace_announced(scope: &Scope, namespace: TrackNamespace) -> RequestId {
        let request_id = scope.channel().synthetic_request_id();
        emit(
            scope,
            SessionEvent::PublishNamespace(PublishNamespaceHandler::without_response(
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

    fn withdraw_namespaces(scope: &Scope, announced: &AnnouncedNamespaces) {
        announced.withdraw_all(|namespace, request_id| {
            Self::namespace_withdrawn(scope, namespace, request_id)
        });
    }

    fn namespace_withdrawn(scope: &Scope, namespace: TrackNamespace, request_id: RequestId) {
        emit(
            scope,
            SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler::new(
                PublishNamespaceDone::new(namespace),
                Some(request_id),
            )),
        );
    }

    fn first_response(
        revision: Revision,
        terms: RequestTerms,
        request_id: RequestId,
        kind: &RequestStreamKind,
        message: Message,
        group_order: GroupOrder,
    ) -> Option<ResponseMessage> {
        Some(match (kind, message) {
            (RequestStreamKind::Subscribe, Message::SubscribeOk(ok)) => {
                match refused_track(revision, request_id, &ok.track_properties) {
                    Some(rejection) => ResponseMessage::SubscribeError(rejection),
                    None => ResponseMessage::SubscribeOk(ok.into_subscribe_ok(request_id)),
                }
            }
            (RequestStreamKind::Subscribe, Message::RequestError(error)) => {
                ResponseMessage::SubscribeError(error.into_rejection(request_id))
            }
            (RequestStreamKind::TrackStatus, Message::RequestOk(ok)) => {
                ResponseMessage::TrackStatusOk(ok.into_track_status_ok(request_id))
            }
            (RequestStreamKind::TrackStatus, Message::RequestError(error)) => {
                ResponseMessage::TrackStatusError(error.into_rejection(request_id))
            }
            (RequestStreamKind::Fetch, Message::FetchOk(ok)) => {
                match refused_track(revision, request_id, &ok.track_properties) {
                    Some(rejection) => ResponseMessage::FetchError(rejection),
                    None => {
                        ResponseMessage::FetchOk(ok.into_fetch_ok(request_id, group_order), None)
                    }
                }
            }
            (RequestStreamKind::Fetch, Message::RequestError(error)) => {
                ResponseMessage::FetchError(error.into_rejection(request_id))
            }
            (RequestStreamKind::Fetch, Message::RequestOk(ok)) if revision == Revision::Draft23 => {
                match refused_track(revision, request_id, &ok.track_properties) {
                    Some(rejection) => ResponseMessage::FetchError(rejection),
                    None => {
                        let largest = ok.largest_object();
                        let fetch_ok = ok.into_fetch_ok(request_id, group_order, terms.fetch_end?);
                        ResponseMessage::FetchOk(fetch_ok, largest)
                    }
                }
            }
            (RequestStreamKind::Publish, Message::RequestOk(ok)) => {
                let mut publish_ok = ok.into_publish_ok(request_id);
                if revision == Revision::Draft23 {
                    publish_ok.forward = terms.publish_forward;
                    terms.publish_settings.apply_to(&mut publish_ok);
                }
                ResponseMessage::PublishOk(publish_ok)
            }
            (RequestStreamKind::Publish, Message::RequestError(error)) => {
                ResponseMessage::PublishError(error.into_rejection(request_id))
            }
            (RequestStreamKind::PublishNamespace(_), Message::RequestOk(_)) => {
                ResponseMessage::PublishNamespaceOk
            }
            (RequestStreamKind::PublishNamespace(_), Message::RequestError(error)) => {
                ResponseMessage::PublishNamespaceError(error.into_rejection(request_id))
            }
            (
                RequestStreamKind::SubscribeNamespace(_) | RequestStreamKind::SubscribeTracks(_),
                Message::RequestOk(_),
            ) => ResponseMessage::SubscribeNameSpaceOk,
            (
                RequestStreamKind::SubscribeNamespace(_) | RequestStreamKind::SubscribeTracks(_),
                Message::RequestError(error),
            ) => ResponseMessage::SubscribeNameSpaceError(error.into_rejection(request_id)),
            _ => return None,
        })
    }

    async fn peer_ended(
        scope: &Scope,
        request_id: RequestId,
        kind: RequestStreamKind,
        end: PeerEnd,
    ) {
        let Some(stream) = scope
            .channel()
            .take_outgoing(request_id, RequestEnd::PeerWithdrawal)
        else {
            return;
        };
        let going_away = end == PeerEnd::GoAway;
        // The publisher ended a subscription without PUBLISH_DONE, or the
        // subscriber cancelled one: neither side's FIN may follow.
        let without_publish_done = end == PeerEnd::Closed
            && matches!(
                kind,
                RequestStreamKind::Subscribe | RequestStreamKind::Publish
            );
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
                request_id,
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
        // The application ended an `ending` subscription itself.
        if let Some(event) = event.filter(|_| !stream.ending) {
            emit(scope, event);
        }
        let ended = if going_away {
            stream
                .sender
                .reset(error_codes::stream_reset_code_to_wire(
                    scope.revision(),
                    DataStreamResetCode::GoingAway,
                ))
                .await
        } else if without_publish_done {
            abandon(scope.revision(), &stream.sender).await
        } else {
            stream.sender.close().await
        };
        if let Err(error) = ended {
            tracing::debug!(%error, "could not end the stream of a request the peer ended");
        }
    }
}

#[cfg(test)]
mod model_based_tests;
