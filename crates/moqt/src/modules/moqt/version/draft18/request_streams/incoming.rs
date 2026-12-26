use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::Duration,
};

use tracing::Instrument;

use super::{
    super::{RequestTerms, Revision, codec::CloseCode},
    CloseUpdates, accept_request_error, accept_request_go_away, accept_request_id,
    accept_request_ok, accept_update_parameters, close_on_bad_message, close_on_violation, emit,
    refuse_update, refused_track, room_for_event,
    updates::{
        DueUpdate, UpdateAnswers, UpdateReply, after_answer, apply_update, due_refusal,
        emit_update, namespace_prefix_answer, send_update_answer, subscription_answer,
        update_baseline,
    },
};
use crate::modules::moqt::names::{FullTrackName, TrackNamespace};
#[cfg(test)]
use crate::modules::moqt::version::draft18::served_fetch::fetch_steps::FetchStep;
use crate::{
    SessionEvent,
    modules::{
        executor,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    fetch::FetchParams, fetch_cancel::FetchCancel,
                    publish_namespace_done::PublishNamespaceDone,
                    subscribe_update::SubscribeUpdate, unsubscribe_namespace::UnsubscribeNamespace,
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
                    RequestEnd, RequestStream, RequestStreamKind, Scope, abandon, cancelled,
                    message_stream::MessageReceiver,
                    messages::{self, Message, RequestUpdateMessage},
                    parameters::Parameter,
                },
                track_subscriptions::{Admission, SameKind, SubscriptionRequest, refuse_duplicate},
            },
        },
        transport::read_error::ReadError,
    },
};

/// A received second request of a kind that holds its role waits for the
/// predecessor to end, because a re-SUBSCRIBE can arrive before the reset of
/// the old request stream. The limit bounds the wait when both stay open.
const DUPLICATE_SUBSCRIPTION_WAIT: Duration = Duration::from_secs(1);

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
                close_on_bad_message(&context, &receiver, &reason);
                return;
            }
            Err(StreamReceiveError::MalformedTrack(_)) => {
                unreachable!("only object streams report a malformed track")
            }
            Ok(None) | Err(StreamReceiveError::Closed(_)) => return,
        };
        let mut prefetched = VecDeque::new();
        let Some((request_id, stream, mut baseline)) =
            Self::accept_request(&context, &sender, message, &mut receiver, &mut prefetched).await
        else {
            return;
        };
        let update_waiters = stream.update_waiters.clone();
        let _updates = CloseUpdates(update_waiters.clone());
        let reader_stop = stream.reader_stop.clone();
        let answer_written = stream.answer_written.subscribe();
        let mut kind = stream.kind.clone();
        let mut updated_kind = kind.clone();
        let revision = context.revision();
        drop(stream);
        drop(context);
        let mut go_away_received = false;
        let mut reading = true;
        // After the requester's FIN, STOP_SENDING is its only way to cancel.
        let mut watching_stop = kind.outlives_requester_fin(revision);
        let mut update_answers = UpdateAnswers::<DueUpdate>::default();
        loop {
            let next = tokio::select! {
                received = async {
                    room_for_event(&connection).await;
                    match prefetched.pop_front() {
                        Some(message) => Ok(message),
                        None => receiver.receive().await,
                    }
                }, if reading => Next::Received(received),
                stopped = sender.stopped(), if watching_stop => Next::Stopped(stopped),
                () = reader_stop.notified() => Next::Cancelled,
                answer = update_answers.next() => Next::UpdateAnswer(answer),
            };
            let Some(context) = Scope::of(&connection) else {
                return;
            };
            let received = match next {
                Next::Received(received) => received,
                Next::UpdateAnswer(DueUpdate::Subscription(answer)) => {
                    send_update_answer(context.revision(), &sender, answer).await;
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
                    Self::reject(context.revision(), &sender, code, &reason).await;
                    Self::peer_ended(&context, request_id, kind, StreamEnd::Complete).await;
                    return;
                }
                Next::UpdateAnswer(DueUpdate::Refusal(code, reason)) => {
                    let serves = kind == RequestStreamKind::Subscribe;
                    refuse_update(context.revision(), &sender, serves, code, reason).await;
                    Self::peer_ended(&context, request_id, kind, StreamEnd::Complete).await;
                    return;
                }
                // Not reading, only the gone request could still end this task.
                Next::UpdateAnswer(DueUpdate::Silent) => {
                    if reading {
                        continue;
                    }
                    return;
                }
                Next::Stopped(stopped) => {
                    watching_stop = false;
                    if stopped.is_some() {
                        if kind != RequestStreamKind::Fetch {
                            if reading {
                                receiver.stop(cancelled());
                            }
                            Self::peer_ended(&context, request_id, kind, StreamEnd::Abandoned)
                                .await;
                            return;
                        }
                        #[cfg(test)]
                        context
                            .channel()
                            .fetch_steps
                            .before(FetchStep::NoticeStop)
                            .await;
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
                // draft-23 §9.2: only the receiver of a request sends GOAWAY on its stream.
                Ok(Some(Message::GoAway(_))) if revision == Revision::Draft23 => {
                    close_on_violation(&context, None, "GOAWAY from the sender of a request");
                    return;
                }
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
                            update_answers
                                .push(Box::pin(after_answer(answer_written.clone(), async {
                                    DueUpdate::Subscription(UpdateReply::Answered(None))
                                })));
                        }
                        FollowUp::AnswerUpdate(answer_receiver) => {
                            update_answers.push(Box::pin(after_answer(
                                answer_written.clone(),
                                async {
                                    DueUpdate::Subscription(
                                        subscription_answer(answer_receiver).await,
                                    )
                                },
                            )));
                        }
                        FollowUp::AnswerNamespaceUpdate(answer_receiver, prefix) => {
                            updated_kind = updated_kind.with_namespace_prefix(prefix.clone());
                            update_answers.push(Box::pin(after_answer(
                                answer_written.clone(),
                                namespace_prefix_answer(answer_receiver, prefix),
                            )));
                        }
                        // Nothing more is read; the refusal waits its
                        // turn behind the unanswered updates.
                        FollowUp::RefuseUpdate(code, reason) => {
                            update_answers.push(Box::pin(after_answer(
                                answer_written.clone(),
                                due_refusal(code, reason),
                            )));
                            reading = false;
                            watching_stop = true;
                            update_waiters.close();
                        }
                        FollowUp::Done => return,
                        FollowUp::Finish => {
                            finish_incoming(&context, request_id, StreamEnd::Complete).await;
                            return;
                        }
                    }
                }
                Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => return,
                Ok(None) if kind.outlives_requester_fin(revision) => {
                    tracing::debug!(request_id, "requester finished its request stream");
                    reading = false;
                    if !watching_stop {
                        return;
                    }
                }
                Ok(None) | Err(StreamReceiveError::Closed(_)) => {
                    Self::peer_ended(&context, request_id, kind, StreamEnd::Abandoned).await;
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
            }
        }
    }

    async fn accept_request(
        scope: &Scope,
        sender: &Arc<StreamSender>,
        message: Message,
        receiver: &mut MessageReceiver,
        prefetched: &mut VecDeque<Option<Message>>,
    ) -> Option<(RequestId, RequestStream, Option<SubscribeUpdate>)> {
        let channel = scope.channel();
        let request_id = match &message {
            Message::Subscribe(m) | Message::TrackStatus(m) => m.request_id,
            Message::Fetch(m) => m.request_id,
            Message::Publish { publish, .. } => publish.request_id,
            Message::PublishNamespace(m) => m.request_id,
            Message::SubscribeNamespace(m) => m.request_id,
            Message::SubscribeTracks { request, .. } => request.request_id,
            Message::Refused { request_id, .. } => *request_id,
            _ => {
                close_on_violation(
                    scope,
                    CloseCode::UnexpectedMessage,
                    "a request stream does not begin with a request",
                );
                return None;
            }
        };
        if !accept_request_id(scope, request_id) {
            return None;
        }
        if let Message::Refused { code, reason, .. } = &message {
            Self::reject(scope.revision(), sender, *code, reason).await;
            return None;
        }
        let subscription = match &message {
            Message::Subscribe(subscribe) => {
                Some((SubscriptionRequest::Subscribe, subscribe.full_track_name()))
            }
            Message::Publish { publish, .. } => {
                Some((SubscriptionRequest::Publish, publish.full_track_name()))
            }
            _ => None,
        };
        let mut default_publisher_priority = messages::DEFAULT_PUBLISHER_PRIORITY;
        if let Message::Publish { publish, .. } = &message {
            if let Some(rejection) =
                refused_track(scope.revision(), request_id, &publish.track_properties)
            {
                let property = messages::mandatory_track_property(
                    scope.revision().version(),
                    &publish.track_properties,
                )
                .filter(|_| rejection.code == RequestErrorCode::UnsupportedExtension);
                match property {
                    Some(property) => {
                        Self::reject_property(
                            scope.revision(),
                            sender,
                            &rejection.reason,
                            property,
                        )
                        .await;
                    }
                    None => {
                        Self::reject(scope.revision(), sender, rejection.code, &rejection.reason)
                            .await;
                    }
                }
                return None;
            }
            default_publisher_priority =
                messages::default_publisher_priority(&publish.track_properties);
        }
        let mut duplicate = false;
        if let Some((request, track)) = subscription {
            let admission = match executor::timeout(
                DUPLICATE_SUBSCRIPTION_WAIT,
                wait_for_subscription(
                    scope, request, request_id, &track, sender, receiver, prefetched,
                ),
            )
            .await
            {
                Ok(Some(admission)) => admission,
                Ok(None) => return None,
                Err(()) => Admission::Duplicate,
            };
            match admission {
                Admission::Admitted => {}
                Admission::Duplicate | Admission::Waiting => duplicate = true,
                Admission::Replaces(replaced) => {
                    for subscribe_id in replaced {
                        channel
                            .withdraw_replaced_subscribe(subscribe_id, &track)
                            .await;
                    }
                }
            }
        }
        let terms = match &message {
            Message::Fetch(fetch) => RequestTerms::of_fetch(fetch),
            Message::Publish { publish, settings } => RequestTerms {
                publish_settings: **settings,
                ..RequestTerms::of_publish(publish)
            },
            _ => RequestTerms::default(),
        };
        let mut baseline = None;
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
                    channel
                        .wait_joining_request(fetch.request_id, joining_request_id)
                        .await;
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
            Message::Publish { publish, .. } => (
                RequestStreamKind::Publish,
                SessionEvent::Publish(PublishHandler::new(
                    scope.session.clone(),
                    scope.connection.clone(),
                    publish,
                )),
            ),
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
            Message::SubscribeTracks { request, forward } => (
                RequestStreamKind::SubscribeTracks(request.track_namespace_prefix.clone()),
                SessionEvent::SubscribeNameSpace(SubscribeNamespaceHandler::with_interest(
                    scope.connection.clone(),
                    request,
                    NamespaceInterest::Tracks,
                    forward,
                )),
            ),
            _ => unreachable!("non-request messages returned above"),
        };
        let stream = RequestStream {
            terms,
            default_publisher_priority,
            ..RequestStream::new(kind, sender.clone())
        };
        if duplicate {
            channel.deliver_request(request_id, stream, || {});
            refuse_duplicate(event).await;
            return None;
        }
        channel.deliver_request(request_id, stream.clone(), || emit(scope, event));
        Some((request_id, stream, baseline))
    }

    async fn reject(
        revision: Revision,
        sender: &StreamSender,
        code: RequestErrorCode,
        reason: &str,
    ) {
        let Ok(message) = messages::encode_request_error(revision, code, reason) else {
            return;
        };
        if sender.send(&message).await.is_ok() {
            let _ = sender.close().await;
        }
    }

    async fn reject_property(
        revision: Revision,
        sender: &StreamSender,
        reason: &str,
        property: u64,
    ) {
        let Ok(message) = messages::encode_unsupported_property(revision, reason, property) else {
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
        if let Message::RequestUpdate(RequestUpdateMessage { request_id, .. })
        | Message::RefusedUpdate { request_id, .. } = &message
        {
            if !accept_request_id(scope, *request_id) {
                return FollowUp::Done;
            }
            scope.channel().mark_delivered(*request_id);
        }
        // A TRACK_STATUS stream takes no update at all, closed below.
        if let Message::RequestUpdate(RequestUpdateMessage {
            parameter_types, ..
        })
        | Message::RefusedUpdate {
            parameter_types, ..
        } = &message
            && *kind != RequestStreamKind::TrackStatus
            && !accept_update_parameters(
                scope,
                kind,
                *kind != RequestStreamKind::Publish,
                parameter_types,
            )
        {
            return FollowUp::Done;
        }
        match (kind, message) {
            (
                RequestStreamKind::TrackStatus,
                Message::RequestUpdate(_) | Message::RefusedUpdate { .. },
            ) => {
                close_on_violation(
                    scope,
                    CloseCode::UnexpectedMessage,
                    "REQUEST_UPDATE on a TRACK_STATUS stream",
                );
                FollowUp::Done
            }
            (_, Message::RefusedUpdate { code, reason, .. }) => {
                FollowUp::RefuseUpdate(code, reason)
            }
            (RequestStreamKind::Publish, Message::PublishStateNotify) => FollowUp::Continue,
            (RequestStreamKind::Subscribe, Message::PublishStateNotify) => {
                close_on_violation(
                    scope,
                    CloseCode::RoleViolation,
                    "a publisher received PUBLISH_STATE_NOTIFY",
                );
                FollowUp::Done
            }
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
                    SubscribeNamespaceUpdateHandler::new(request_id, prefix, &new_prefix, interest);
                emit(scope, SessionEvent::SubscribeNamespaceUpdate(handler));
                FollowUp::AnswerNamespaceUpdate(answer_receiver, new_prefix)
            }
            (_, Message::RequestUpdate(_)) => FollowUp::AcceptUpdate,
            (RequestStreamKind::Publish, Message::RequestOk(ok)) => {
                if !accept_request_ok(scope, None, &ok) {
                    return FollowUp::Done;
                }
                scope
                    .channel()
                    .answer_update(request_id, Ok(ok.largest_object()));
                FollowUp::Continue
            }
            (RequestStreamKind::Publish, Message::RequestError(error)) => {
                if !accept_request_error(scope, &RequestStreamKind::Publish, &error) {
                    return FollowUp::Done;
                }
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
                close_on_violation(
                    scope,
                    CloseCode::UnexpectedMessage,
                    "unexpected message on a request stream",
                );
                FollowUp::Done
            }
        }
    }

    /// The requester cancelled, or ended its half before its request was
    /// complete, or this side refused its update and has sent the answer
    /// (`StreamEnd::Complete`, as a reset would discard it).
    async fn peer_ended(
        scope: &Scope,
        request_id: RequestId,
        kind: RequestStreamKind,
        end: StreamEnd,
    ) {
        if kind == RequestStreamKind::Fetch {
            fetch_cancelled(scope, request_id).await;
            return;
        }
        if !finish_incoming(scope, request_id, end).await {
            return;
        }
        let event = match kind {
            RequestStreamKind::Subscribe => SessionEvent::Unsubscribe(UnsubscribeHandler::new(
                scope.session.clone(),
                request_id,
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
                    Some(request_id),
                ))
            }
            RequestStreamKind::SubscribeTracks(prefix) => {
                SessionEvent::UnsubscribeNamespace(UnsubscribeNamespaceHandler::new(
                    UnsubscribeNamespace::new(prefix),
                    NamespaceInterest::Tracks,
                    Some(request_id),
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

async fn wait_for_subscription(
    scope: &Scope,
    request: SubscriptionRequest,
    request_id: RequestId,
    track: &FullTrackName,
    sender: &StreamSender,
    receiver: &mut MessageReceiver,
    prefetched: &mut VecDeque<Option<Message>>,
) -> Option<Admission> {
    let released = scope.channel().requests().subscriptions.released();
    let outlives_fin = request == SubscriptionRequest::Subscribe
        && RequestStreamKind::Subscribe.outlives_requester_fin(scope.revision());
    loop {
        let finished = matches!(prefetched.back(), Some(None));
        let notified = released.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let mut requests = scope.channel().requests();
            match requests.subscriptions.received(
                request,
                request_id,
                track.clone(),
                SameKind::Deferred,
            ) {
                Admission::Waiting => {}
                admission => return Some(admission),
            }
        }
        tokio::select! {
            () = &mut notified => {}
            _ = sender.stopped(), if outlives_fin => return None,
            received = receiver.receive(), if !finished => {
                match received {
                    Ok(Some(message)) => prefetched.push_back(Some(message)),
                    Ok(None) if outlives_fin => prefetched.push_back(None),
                    Ok(None) | Err(StreamReceiveError::Closed(_)) => return None,
                    Err(
                        StreamReceiveError::Decode(reason)
                        | StreamReceiveError::ProtocolViolation(reason),
                    ) => {
                        close_on_bad_message(scope, receiver, &reason);
                        return None;
                    }
                    Err(StreamReceiveError::MalformedTrack(_)) => {
                        unreachable!("only object streams report a malformed track")
                    }
                }
            }
        }
    }
}

enum Next {
    Received(Result<Option<Message>, StreamReceiveError>),
    Stopped(Option<u64>),
    Cancelled,
    UpdateAnswer(DueUpdate),
}

enum FollowUp {
    Continue,
    AcceptUpdate,
    AnswerUpdate(UpdateAnswerReceiver),
    AnswerNamespaceUpdate(NamespaceUpdateAnswerReceiver, TrackNamespace),
    RefuseUpdate(RequestErrorCode, &'static str),
    Done,
    Finish,
}

enum StreamEnd {
    Complete,
    Abandoned,
}

async fn finish_incoming(scope: &Scope, request_id: RequestId, end: StreamEnd) -> bool {
    let Some(stream) = scope
        .channel()
        .take_incoming(request_id, RequestEnd::PeerWithdrawal)
    else {
        return false;
    };
    let ended = match end {
        StreamEnd::Complete => stream.sender.close().await,
        StreamEnd::Abandoned => abandon(scope.revision(), &stream.sender).await,
    };
    if let Err(error) = ended {
        tracing::debug!(%error, "could not end the stream of a request the peer ended");
    }
    true
}
