//! The task reading the response on a request stream this endpoint opened.

use crate::modules::moqt::domains::join_namespace;
use std::sync::Weak;

use tracing::Instrument;

use super::{
    accept_request_go_away, accept_request_id, close_on_violation, emit, receive_unless_cancelled,
    refused_track, room_for_event,
    updates::{
        UpdateAnswers, apply_update, emit_update, send_update_answer, subscription_answer,
        update_baseline,
    },
};
use crate::{
    SessionEvent,
    modules::{
        executor,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::group_order::GroupOrder, publish_namespace::PublishNamespace,
                    publish_namespace_done::PublishNamespaceDone, unsubscribe::Unsubscribe,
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
                AnnouncedNamespaces, RequestStream, RequestStreamKind, Scope, error_codes,
                message_stream::MessageReceiver,
                messages::{self, Message},
                sent_requests::{abandon_track_alias, is_success},
            },
        },
        transport::read_error::ReadError,
    },
};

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
    pub(crate) connection: Weak<Connection>,
    pub(crate) request_id: RequestId,
    pub(crate) stream: RequestStream,
    pub(crate) receiver: MessageReceiver,
    /// `None` once this side withdrew the request unanswered.
    pub(crate) response: tokio::sync::oneshot::Sender<Option<ResponseMessage>>,
    /// Resolves once the caller accepted or dropped the response.
    pub(crate) released: tokio::sync::oneshot::Receiver<()>,
    pub(crate) group_order: GroupOrder,
}

impl OutgoingRequestTask {
    /// Withdraws the alias of a SUBSCRIBE_OK whose caller stopped waiting;
    /// the stream reset already withdrew the request (§3.3.2).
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
        let (message, reset) = match first {
            FirstMessage::Cancelled => return,
            FirstMessage::Received(message) => (message, false),
            // §3.3.2: the peer cancelled the request instead of answering it.
            FirstMessage::Reset => (
                Message::RequestError(messages::RequestErrorMessage {
                    code: RequestErrorCode::InternalError,
                    reason: "request stream reset".to_string(),
                }),
                true,
            ),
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
        if kind == RequestStreamKind::Subscribe
            && !context.channel().subscribe_answered(request_id, subscribed)
        {
            // The peer's PUBLISH of the track replaced this SUBSCRIBE, whose
            // stream `withdraw_replaced_subscribe` reset (§5.1), before its
            // answer, an OK, an error or a reset, was read.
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
}
