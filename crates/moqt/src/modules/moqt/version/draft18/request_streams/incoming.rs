use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::Duration,
};

use futures::FutureExt;
use tokio::sync::Notify;
use tracing::Instrument;

use super::{
    accept_request_error, accept_request_go_away, accept_request_id, accept_request_ok,
    accept_update_id, close_on_bad_message, close_on_violation, emit, refused_track,
    room_for_event,
    updates::{
        DueUpdate, UpdateAnswers, UpdateReply, after_answer, apply_update, emit_update,
        namespace_prefix_answer, send_update_answer, subscription_answer, update_baseline,
    },
};
use crate::modules::moqt::names::{FullTrackName, TrackNamespace};
#[cfg(test)]
use crate::modules::moqt::version::draft18::{
    namespace_subscriptions::NamespaceAdvertiseStep, served_fetch::fetch_steps::FetchStep,
};
use crate::{
    SessionEvent,
    modules::{
        executor,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    fetch::FetchParams, publish_namespace_done::PublishNamespaceDone,
                    subscribe_update::SubscribeUpdate, unsubscribe_namespace::UnsubscribeNamespace,
                },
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
            data_plane::stream::{stream_receiver::FrameReceiveError, stream_sender::StreamSender},
            domains::connection::{Connection, RequestRef, WireRequestId},
            version::{
                draft18::{
                    RequestEnd, RequestStream, RequestStreamKind, Scope, cancelled,
                    message_stream::MessageReceiver,
                    messages::{self, Message},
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
            Err(FrameReceiveError::Decode { code, reason }) => {
                close_on_bad_message(&context, code, &reason);
                return;
            }
            Ok(None) | Err(FrameReceiveError::Closed(_)) => return,
        };
        let mut prefetched = VecDeque::new();
        let Some((request_id, stream, mut baseline)) =
            Self::accept_request(&context, &sender, message, &mut receiver, &mut prefetched).await
        else {
            return;
        };
        let reader_stop = stream.reader_stop.clone();
        let reader_ending = stream.reader_ending.clone();
        let answering = stream.answering.subscribe();
        let answer_written = stream.answer_written.subscribe();
        let mut kind = stream.kind.clone();
        let mut updated_kind = kind.clone();
        drop(stream);
        drop(context);
        let mut go_away_received = false;
        let mut reading = true;
        let mut watching_stop = kind == RequestStreamKind::Fetch;
        let mut update_answers = UpdateAnswers::<DueUpdate>::default();
        loop {
            // Biased: a request this side ended hands out no more events.
            let next = tokio::select! {
                biased;
                () = reader_ending.notified() => Next::Ending,
                () = reader_stop.notified() => Next::Cancelled,
                answer = update_answers.next() => Next::UpdateAnswer(answer),
                stopped = sender.stopped(), if watching_stop => Next::Stopped(stopped),
                received = async {
                    room_for_event(&connection).await;
                    match prefetched.pop_front() {
                        Some(message) => Ok(Some(message)),
                        None => receiver.receive().await,
                    }
                }, if reading => Next::Received(received),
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
                    if Self::withdraw(&context, request_id, kind).is_some() {
                        Self::reject(&sender, code, &reason).await;
                    }
                    return;
                }
                Next::UpdateAnswer(DueUpdate::Silent) => continue,
                Next::Stopped(stopped) => {
                    watching_stop = false;
                    if stopped.is_some() {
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
                Next::Ending => {
                    while let Some(answer) = update_answers.next().now_or_never() {
                        if let DueUpdate::Subscription(answer) = answer {
                            send_update_answer(&sender, answer).await;
                        }
                    }
                    drop(answering);
                    reader_stop.notified().await;
                    if reading {
                        receiver.stop(cancelled());
                    }
                    return;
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
                    tracing::debug!(request_id = request_id.get(), "per-request GOAWAY ignored");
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
                        FollowUp::RefuseNamespaceUpdate(prefix) => {
                            update_answers.push(Box::pin(after_answer(
                                answer_written.clone(),
                                async {
                                    DueUpdate::NamespacePrefix {
                                        prefix,
                                        decision: Err((
                                            RequestErrorCode::TrackDoesNotExist,
                                            NOT_FOR_APPLICATIONS.to_string(),
                                        )),
                                        moved_sender: None,
                                    }
                                },
                            )));
                        }
                        FollowUp::Done => return,
                        FollowUp::Finish => {
                            publish_done_received(&context, request_id).await;
                            return;
                        }
                    }
                }
                Err(FrameReceiveError::Closed(ReadError::ConnectionLost)) => return,
                Ok(None) if kind == RequestStreamKind::Fetch => {
                    tracing::debug!(
                        request_id = request_id.get(),
                        "FETCH requester finished its request stream"
                    );
                    reading = false;
                    if !watching_stop {
                        return;
                    }
                }
                Ok(None) | Err(FrameReceiveError::Closed(_)) => {
                    Self::peer_ended(&context, request_id, kind).await;
                    return;
                }
                Err(FrameReceiveError::Decode { code, reason }) => {
                    close_on_bad_message(&context, code, &reason);
                    return;
                }
            }
        }
    }

    async fn accept_request(
        scope: &Scope,
        sender: &Arc<StreamSender>,
        message: Message,
        receiver: &mut MessageReceiver,
        prefetched: &mut VecDeque<Message>,
    ) -> Option<(WireRequestId, RequestStream, Option<SubscribeUpdate>)> {
        let channel = scope.channel();
        let request_id = WireRequestId::new(match &message {
            Message::Subscribe(m) | Message::TrackStatus(m) => m.request_id,
            Message::Fetch(m) => m.request_id,
            Message::Publish { publish, .. } => publish.request_id,
            Message::PublishNamespace(m) => m.request_id,
            Message::SubscribeNamespace(m) => m.request_id,
            Message::SubscribeTracks { request, .. } => request.request_id,
            _ => {
                close_on_violation(scope, "a request stream does not begin with a request");
                return None;
            }
        });
        if !accept_request_id(scope, request_id) {
            return None;
        }
        if request_namespace(&message).is_some_and(is_not_for_applications) {
            // A Joining FETCH may name the refused SUBSCRIBE.
            channel.mark_delivered(request_id);
            Self::reject(
                sender,
                RequestErrorCode::TrackDoesNotExist,
                NOT_FOR_APPLICATIONS,
            )
            .await;
            return None;
        }
        let subscription = match &message {
            Message::Subscribe(subscribe) => {
                Some((SubscriptionRequest::Subscribe, subscribe.full_track_name()))
            }
            Message::Publish { publish } => {
                Some((SubscriptionRequest::Publish, publish.full_track_name()))
            }
            _ => None,
        };
        let mut default_publisher_priority = messages::DEFAULT_PUBLISHER_PRIORITY;
        if let Message::Publish { publish } = &message {
            if let Some(rejection) = refused_track(request_id, &publish.track_properties) {
                Self::reject(sender, rejection.code, &rejection.reason).await;
                return None;
            }
            default_publisher_priority =
                messages::default_publisher_priority(&publish.track_properties);
        }
        let mut duplicate = false;
        if let Some((request, track)) = subscription {
            let released = channel.requests().subscriptions.released();
            let admission = match executor::timeout(
                DUPLICATE_SUBSCRIPTION_WAIT,
                wait_for_subscription(
                    scope, &released, request, request_id, &track, receiver, prefetched,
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
        let mut baseline = None;
        let (kind, event) = match message {
            Message::Subscribe(subscribe) => {
                baseline = Some(update_baseline(
                    request_id,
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
                        .wait_joining_request(request_id, WireRequestId::new(joining_request_id))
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
            Message::Publish { publish } => (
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
        request_id: WireRequestId,
        kind: &RequestStreamKind,
        baseline: &mut Option<SubscribeUpdate>,
        message: Message,
    ) -> FollowUp {
        if let Message::RequestUpdate(update) = &message
            && !accept_update_id(scope, WireRequestId::new(update.request_id))
        {
            return FollowUp::Done;
        }
        match (kind, message) {
            (RequestStreamKind::Subscribe, Message::RequestUpdate(update)) => {
                let Some(baseline) = baseline else {
                    unreachable!("a SUBSCRIBE stream keeps its baseline")
                };
                let (update, filter) = apply_update(
                    baseline,
                    WireRequestId::new(update.request_id),
                    update.parameters,
                );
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
                if is_not_for_applications(&new_prefix) {
                    return FollowUp::RefuseNamespaceUpdate(new_prefix);
                }
                let interest = match kind {
                    RequestStreamKind::SubscribeNamespace(_) => NamespaceInterest::Namespaces,
                    _ => NamespaceInterest::Tracks,
                };
                let (handler, answer_receiver) =
                    SubscribeNamespaceUpdateHandler::new(request_id, prefix, &new_prefix, interest);
                emit(scope, SessionEvent::SubscribeNamespaceUpdate(handler));
                FollowUp::AnswerNamespaceUpdate(answer_receiver, new_prefix)
            }
            (RequestStreamKind::TrackStatus, Message::RequestUpdate(_)) => {
                close_on_violation(scope, "REQUEST_UPDATE on a TRACK_STATUS stream");
                FollowUp::Done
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
                        RequestRef::Wire(request_id),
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

    async fn peer_ended(scope: &Scope, request_id: WireRequestId, kind: RequestStreamKind) {
        if kind == RequestStreamKind::Fetch {
            fetch_cancelled(scope, request_id).await;
            return;
        }
        if let Some(stream) = Self::withdraw(scope, request_id, kind) {
            #[cfg(test)]
            scope
                .channel()
                .namespace_advertise_steps
                .before(NamespaceAdvertiseStep::PeerEndClose)
                .await;
            end_stream(&stream).await;
        }
    }

    /// Emits the end of the request and returns the stream, whose half the
    /// caller ends afterwards: the peer may send a new request in place of the
    /// old one once it sees that half end, and its event must come second.
    fn withdraw(
        scope: &Scope,
        request_id: WireRequestId,
        kind: RequestStreamKind,
    ) -> Option<RequestStream> {
        let stream = scope
            .channel()
            .take_incoming(request_id, RequestEnd::PeerWithdrawal)?;
        let event = match kind {
            RequestStreamKind::Subscribe => SessionEvent::Unsubscribe(UnsubscribeHandler::new(
                scope.session.clone(),
                RequestRef::Wire(request_id),
            )),
            RequestStreamKind::Fetch => unreachable!("`peer_ended` handles a FETCH"),
            RequestStreamKind::PublishNamespace(namespace) => {
                SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler::new(
                    PublishNamespaceDone::new(namespace),
                    Some(request_id.get()),
                ))
            }
            RequestStreamKind::SubscribeNamespace(prefix) => {
                scope.channel().forget_advertised(request_id);
                SessionEvent::UnsubscribeNamespace(UnsubscribeNamespaceHandler::new(
                    UnsubscribeNamespace::new(prefix),
                    NamespaceInterest::Namespaces,
                    Some(request_id.get()),
                ))
            }
            RequestStreamKind::SubscribeTracks(prefix) => {
                SessionEvent::UnsubscribeNamespace(UnsubscribeNamespaceHandler::new(
                    UnsubscribeNamespace::new(prefix),
                    NamespaceInterest::Tracks,
                    Some(request_id.get()),
                ))
            }
            RequestStreamKind::Publish => SessionEvent::PublishDone(PublishDoneHandler::new(
                RequestRef::Wire(request_id),
                PublishDoneCode::InternalError,
                0,
                "publish request stream ended".to_string(),
            )),
            RequestStreamKind::TrackStatus => return Some(stream),
        };
        emit(scope, event);
        Some(stream)
    }
}

pub(crate) async fn fetch_cancelled(scope: &Scope, request_id: WireRequestId) {
    if !scope.channel().reset_cancelled_fetch(request_id).await {
        return;
    }
    emit(
        scope,
        SessionEvent::FetchCancel(FetchCancelHandler::for_request(
            scope.session.clone(),
            scope.connection.logical_request_id(request_id),
        )),
    );
}

async fn wait_for_subscription(
    scope: &Scope,
    released: &Arc<Notify>,
    request: SubscriptionRequest,
    request_id: WireRequestId,
    track: &FullTrackName,
    receiver: &mut MessageReceiver,
    prefetched: &mut VecDeque<Message>,
) -> Option<Admission> {
    loop {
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
            received = receiver.receive() => {
                match received {
                    Ok(Some(message)) => prefetched.push_back(message),
                    Ok(None) | Err(FrameReceiveError::Closed(_)) => return None,
                    Err(FrameReceiveError::Decode { code, reason }) => {
                        close_on_bad_message(scope, code, &reason);
                        return None;
                    }
                }
            }
        }
    }
}

enum Next {
    Received(Result<Option<Message>, FrameReceiveError>),
    Stopped(Option<u64>),
    Cancelled,
    Ending,
    UpdateAnswer(DueUpdate),
}

enum FollowUp {
    Continue,
    AcceptUpdate,
    AnswerUpdate(UpdateAnswerReceiver),
    AnswerNamespaceUpdate(NamespaceUpdateAnswerReceiver, TrackNamespace),
    RefuseNamespaceUpdate(TrackNamespace),
    Done,
    Finish,
}

const NOT_FOR_APPLICATIONS: &str = "reserved or session-level namespace";

/// §3.2.1, §3.2.2: a `.` first field is reserved and `.session` is MOQT's own;
/// neither is supported.
fn is_not_for_applications(namespace: &TrackNamespace) -> bool {
    namespace
        .fields()
        .first()
        .is_some_and(|field| matches!(field.as_ref(), b"." | b".session"))
}

/// The Track Namespace a request names; a Joining FETCH names none.
fn request_namespace(message: &Message) -> Option<&TrackNamespace> {
    match message {
        Message::Subscribe(m) | Message::TrackStatus(m) => Some(&m.track_namespace),
        Message::Fetch(m) => match &m.fetch_params {
            FetchParams::Standalone {
                track_namespace, ..
            } => Some(track_namespace),
            FetchParams::RelativeJoining { .. } | FetchParams::AbsoluteJoining { .. } => None,
        },
        Message::Publish { publish } => Some(&publish.track_namespace_tuple),
        Message::PublishNamespace(m) => Some(&m.track_namespace),
        Message::SubscribeNamespace(m) => Some(&m.track_namespace_prefix),
        Message::SubscribeTracks { request, .. } => Some(&request.track_namespace_prefix),
        _ => None,
    }
}

/// The peer's PUBLISH_DONE ends the subscription. A PUBLISH still unanswered
/// keeps this side's half open for its one PUBLISH_OK or REQUEST_ERROR
/// (§5.1).
async fn publish_done_received(scope: &Scope, request_id: WireRequestId) {
    {
        let mut requests = scope.channel().requests();
        let requests = &mut *requests;
        if let Some(stream) = requests.incoming.get_mut(&request_id)
            && !*stream.answer_written.borrow()
        {
            stream.publish_done_received = true;
            requests.subscriptions.ended(request_id);
            return;
        }
    }
    if let Some(stream) = scope
        .channel()
        .take_incoming(request_id, RequestEnd::PeerWithdrawal)
    {
        end_stream(&stream).await;
    }
}

async fn end_stream(stream: &RequestStream) {
    if let Err(error) = stream.sender.close().await {
        tracing::debug!(%error, "could not end the stream of a request the peer ended");
    }
}
