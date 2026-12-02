//! The task serving a request stream the peer opened.

use std::sync::{Arc, Weak};

use futures::FutureExt;
use tracing::Instrument;

use super::{
    accept_request_go_away, accept_request_id, close_on_violation, emit, refused_track,
    room_for_event,
    updates::{
        DueUpdate, UpdateAnswers, apply_update, emit_update, namespace_prefix_answer,
        send_update_answer, subscription_answer, update_baseline,
    },
};
use crate::{
    SessionEvent,
    modules::{
        executor,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    fetch::FetchParams, fetch_cancel::FetchCancel,
                    publish_namespace_done::PublishNamespaceDone,
                    subscribe_namespace::SubscribeNamespace, subscribe_update::SubscribeUpdate,
                    unsubscribe::Unsubscribe, unsubscribe_namespace::UnsubscribeNamespace,
                },
                enums::RequestId,
                error_codes::{PublishDoneCode, RequestErrorCode},
                handler::{
                    fetch_cancel_handler::FetchCancelHandler,
                    fetch_handler::FetchHandler,
                    publish_done_handler::PublishDoneHandler,
                    publish_handler::PublishHandler,
                    publish_namespace_done_handler::PublishNamespaceDoneHandler,
                    publish_namespace_handler::PublishNamespaceHandler,
                    subscribe_handler::SubscribeHandler,
                    subscribe_namespace_handler::SubscribeNamespaceHandler,
                    subscribe_namespace_update_handler::{
                        NamespaceUpdateAnswerReceiver, SubscribeNamespaceUpdateHandler,
                    },
                    subscribe_update_handler::UpdateAnswerReceiver,
                    track_status_handler::TrackStatusHandler,
                    unsubscribe_handler::UnsubscribeHandler,
                    unsubscribe_namespace_handler::UnsubscribeNamespaceHandler,
                },
                namespace_interest::NamespaceInterest,
            },
            data_plane::stream::{
                stream_receiver::StreamReceiveError, stream_sender::StreamSender,
            },
            domains::connection::Connection,
            version::{
                draft18::{
                    RequestStream, RequestStreamKind, Scope, cancelled,
                    message_stream::MessageReceiver,
                    messages::{self, Message},
                    parameters::Parameter,
                },
                track_subscriptions::{Admission, SubscriptionRequest, refuse_duplicate},
            },
        },
        transport::read_error::ReadError,
    },
};

pub(super) struct IncomingRequestTask;

impl IncomingRequestTask {
    pub(super) fn run(
        connection: Weak<Connection>,
        sender: Arc<StreamSender>,
        receiver: MessageReceiver,
    ) {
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
                        receiver.stop(cancelled());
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
pub(crate) async fn fetch_cancelled(scope: &Scope, request_id: RequestId) {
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
