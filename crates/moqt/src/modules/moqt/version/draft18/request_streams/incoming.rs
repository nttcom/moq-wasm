use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::Duration,
};

use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::{
    RangeFilterChange, RangeFilterUpdate,
};
use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
use tracing::Instrument;

use super::{
    super::{RequestTerms, Revision, codec::CloseCode},
    CloseUpdates, TOO_MANY_FILTER_RANGES, accept_request_error, accept_request_go_away,
    accept_request_id, accept_request_ok, accept_update_parameters, close_on_bad_message,
    close_on_violation, emit, refuse_update, refused_track, room_for_event,
    updates::{
        DueUpdate, UpdateAnswers, UpdateReply, after_answer, apply_range_filters, apply_update,
        due_refusal, emit_update, namespace_prefix_answer, send_update_answer, subscription_answer,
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
                    fetch::FetchParams,
                    fetch_cancel::FetchCancel,
                    parameters::range_filter::{FilterKind, RangeFilters},
                    publish_namespace_done::PublishNamespaceDone,
                    subscribe_update::SubscribeUpdate,
                    unsubscribe_namespace::UnsubscribeNamespace,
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
                draft18::served_fill::FillDefaults,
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

/// What a REQUEST_UPDATE of an incoming SUBSCRIBE changes.
struct Subscribed {
    baseline: SubscribeUpdate,
    range_filters: RangeFilters,
    fill_defaults: FillDefaults,
}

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
        let Some((request_id, stream, mut subscribed)) =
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
                    // Claimed first: aborting the fills wakes a waiting PUBLISH_DONE.
                    if serves && !context.channel().claim_publish_done(request_id) {
                        return;
                    }
                    context.channel().abort_fills(request_id).await;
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
                        &mut subscribed,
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
    ) -> Option<(RequestId, RequestStream, Option<Subscribed>)> {
        let channel = scope.channel();
        let request_id = match &message {
            Message::Subscribe(m, _) | Message::TrackStatus(m) => m.request_id,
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
        let requested_ranges = match &message {
            Message::Subscribe(subscribe, fill) => {
                let filters = &subscribe.range_filters;
                let filled = fill.as_ref().map(|fill| fill.range_filters(filters));
                filters
                    .range_count()
                    .max(filled.map_or(0, |filters| filters.range_count()))
            }
            Message::Fetch(fetch) => fetch.range_filters.range_count(),
            Message::SubscribeTracks { option, .. } => option.range_filters.range_count(),
            _ => 0,
        };
        if requested_ranges as u64 > channel.max_filter_ranges() {
            Self::reject(
                scope.revision(),
                sender,
                RequestErrorCode::InvalidFilter,
                TOO_MANY_FILTER_RANGES,
            )
            .await;
            return None;
        }
        let subscription = match &message {
            Message::Subscribe(subscribe, _) => {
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
        let mut subscribed = None;
        let mut tracks = SubscribeTracksOption::default();
        let (kind, event) = match message {
            Message::Subscribe(subscribe, fill_request) => {
                let defaults = FillDefaults {
                    filter: subscribe.filter_type,
                    group_order: subscribe.group_order,
                };
                subscribed = Some(Subscribed {
                    baseline: update_baseline(
                        subscribe.request_id,
                        subscribe.subscriber_priority,
                        subscribe.forward,
                        subscribe.filter_type,
                        subscribe.delivery_timeout,
                    ),
                    range_filters: subscribe.range_filters.clone(),
                    fill_defaults: defaults,
                });
                // §3.4.1: a paused subscription opens no fill. The first one
                // of a subscription is always admitted.
                let fill = fill_request.filter(|_| subscribe.forward).and_then(|fill| {
                    let claim = channel.admit_fill(request_id, request_id)?;
                    Some(defaults.pending(
                        *fill,
                        subscribe.subscriber_priority,
                        &subscribe.range_filters,
                        claim,
                    ))
                });
                (
                    RequestStreamKind::Subscribe,
                    SessionEvent::Subscribe(
                        SubscribeHandler::new(
                            scope.session.clone(),
                            scope.connection.clone(),
                            subscribe,
                        )
                        .with_fill(fill),
                    ),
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
            Message::Publish { publish, settings } => {
                let mut handler =
                    PublishHandler::new(scope.session.clone(), scope.connection.clone(), publish);
                // The application knows its SUBSCRIBE_TRACKS by the
                // session-wide ID `subscribe_tracks` returned.
                handler.subscribe_tracks_id = settings
                    .subscribe_tracks_id
                    .map(|id| scope.connection.logical_request_id(id).get());
                (RequestStreamKind::Publish, SessionEvent::Publish(handler))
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
            Message::SubscribeTracks { request, option } => {
                let kind =
                    RequestStreamKind::SubscribeTracks(request.track_namespace_prefix.clone());
                let mut handler = SubscribeNamespaceHandler::with_interest(
                    scope.connection.clone(),
                    request,
                    NamespaceInterest::Tracks,
                    option.forward,
                );
                handler.range_filters = option.range_filters.clone();
                tracks = *option;
                // §3.6.2: that filter is the SUBSCRIBE_TRACKS's own.
                if let Ok(removal) = RangeFilterUpdate::new(vec![RangeFilterChange::Remove(
                    FilterKind::TrackProperty,
                )]) {
                    tracks.range_filters.apply(removal);
                }
                (kind, SessionEvent::SubscribeNameSpace(handler))
            }
            _ => unreachable!("non-request messages returned above"),
        };
        let stream = RequestStream {
            terms,
            tracks,
            default_publisher_priority,
            ..RequestStream::new(kind, sender.clone())
        };
        if duplicate {
            channel.deliver_request(request_id, stream, || {});
            refuse_duplicate(event).await;
            return None;
        }
        channel.deliver_request(request_id, stream.clone(), || emit(scope, event));
        Some((request_id, stream, subscribed))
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
        subscribed: &mut Option<Subscribed>,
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
                let Some(subscribed) = subscribed else {
                    unreachable!("a SUBSCRIBE stream keeps its baseline")
                };
                if !apply_range_filters(
                    &mut subscribed.range_filters,
                    &update.range_filters,
                    scope.channel().max_filter_ranges(),
                ) {
                    return FollowUp::RefuseUpdate(
                        RequestErrorCode::InvalidFilter,
                        TOO_MANY_FILTER_RANGES,
                    );
                }
                let (mut applied, filter) = apply_update(
                    &mut subscribed.baseline,
                    update.request_id,
                    update.parameters,
                );
                applied.range_filters = update.range_filters;
                match scope.channel().admit_update_fill(
                    &mut subscribed.fill_defaults,
                    &applied,
                    filter,
                    update.fill,
                    &subscribed.range_filters,
                ) {
                    Ok(fill) => FollowUp::AnswerUpdate(emit_update(scope, applied, filter, fill)),
                    Err((code, reason)) => FollowUp::RefuseUpdate(code, reason),
                }
            }
            (
                RequestStreamKind::SubscribeNamespace(prefix)
                | RequestStreamKind::SubscribeTracks(prefix),
                Message::RequestUpdate(update),
            ) => {
                // A SUBSCRIBE_TRACKS hands its filters to the application
                // once: a change would not reach it.
                let limit = scope.channel().max_filter_ranges();
                if update.range_filters.range_count() as u64 > limit {
                    return FollowUp::RefuseUpdate(
                        RequestErrorCode::InvalidFilter,
                        TOO_MANY_FILTER_RANGES,
                    );
                }
                if !update.range_filters.is_empty() && limit != 0 {
                    return FollowUp::RefuseUpdate(
                        RequestErrorCode::NotSupported,
                        "changing the filters of a SUBSCRIBE_TRACKS is not supported",
                    );
                }
                // §9.19.18: PAUSED sets the state of later PUBLISHes. Draft-18
                // takes no FORWARD here (§10.2.12).
                if scope.revision() == Revision::Draft23
                    && let Some(forward) =
                        update
                            .parameters
                            .iter()
                            .find_map(|parameter| match parameter {
                                Parameter::Forward(forward) => Some(*forward),
                                _ => None,
                            })
                    && let Some(stream) = scope.channel().requests().incoming.get_mut(&request_id)
                {
                    stream.forward_update = Some(forward);
                }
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
    // The application ended an `ending` subscription itself.
    !stream.ending
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::single_range_in_vec_init,
        reason = "a filter may hold one range"
    )]

    use bytes::BytesMut;

    use crate::modules::moqt::control_plane::control_messages::messages::publish_ok::PublishOk;
    use crate::{
        RequestErrorCode, RequestFailure, Session, SessionEvent, Subscription,
        fetch::FetchOption,
        modules::{
            moqt::{
                control_plane::control_messages::messages::{
                    parameters::{
                        filter_type::FilterType,
                        group_order::GroupOrder,
                        range_filter::{
                            FilterKind, FilterTarget, RangeFilter, RangeFilterChange,
                            RangeFilterUpdate, RangeFilters,
                        },
                    },
                    subscribe::Subscribe,
                    subscribe_namespace::SubscribeNamespace,
                },
                data_plane::stream::stream_sender::StreamSender,
                version::{
                    Version,
                    draft18::{
                        ControlChannel, Revision,
                        codec::CloseCode,
                        message_stream::{MessageDecoder, MessageReceiver},
                        messages::{
                            Message, RequestErrorMessage, encode_publish_ok_update,
                            encode_range_filter_update, encode_subscribe, encode_subscribe_tracks,
                            publish_ok_changes,
                        },
                    },
                },
            },
            test_support::{
                connected_sessions_advertising, location, next_event, published_track_between,
                sent_update, subscribe_requested, within,
            },
        },
        namespace::{SubscribeNamespaceHandler, SubscribeTracksOption},
        object::ContentExists,
        publish::{PublishDoneCode, PublishHandler, PublishOption},
        subscribe::{SubscribeOption, SubscribeUpdateHandler},
    };
    use crate::{TrackName, TrackNamespace};

    fn objects(set_id: u8, ranges: &[std::ops::RangeInclusive<u64>]) -> RangeFilter {
        RangeFilter::new(set_id, FilterTarget::ObjectId, ranges.to_vec()).unwrap()
    }

    fn filters(filters: &[RangeFilter]) -> RangeFilters {
        RangeFilters::new(filters.to_vec()).unwrap()
    }

    fn update(changes: Vec<RangeFilterChange>) -> RangeFilterUpdate {
        RangeFilterUpdate::new(changes).unwrap()
    }

    fn option(range_filters: RangeFilters) -> SubscribeOption {
        SubscribeOption {
            range_filters,
            ..SubscribeOption::default()
        }
    }

    fn subgroup_set() -> RangeFilterChange {
        RangeFilterChange::Set(RangeFilter::new(0, FilterTarget::SubgroupId, vec![0..=0]).unwrap())
    }

    fn subscribe_message(request_id: u64, range_filters: RangeFilters) -> BytesMut {
        let subscribe = Subscribe {
            request_id,
            track_namespace: TrackNamespace::from(["ns"]),
            track_name: TrackName::from("raw"),
            subscriber_priority: 128,
            group_order: GroupOrder::Publisher,
            forward: true,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
            range_filters,
        };
        encode_subscribe(Revision::Draft23, &subscribe).unwrap()
    }

    /// A SUBSCRIBE written past the sender's own limit check.
    async fn raw_subscribe(
        session: &Session,
        range_filters: RangeFilters,
    ) -> (u64, StreamSender, MessageReceiver) {
        let connection = session.context().connection();
        let request_id = connection.control.take_request_id().await;
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        sender
            .send(&subscribe_message(request_id, range_filters))
            .await
            .unwrap();
        let receiver = MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft23));
        (request_id, sender, receiver)
    }

    async fn assert_invalid_filter(receiver: &mut MessageReceiver) {
        let answer = within(receiver.receive()).await;
        assert!(
            matches!(
                answer,
                Ok(Some(Message::RequestError(RequestErrorMessage {
                    code: RequestErrorCode::InvalidFilter,
                    ..
                })))
            ),
            "{answer:?}"
        );
    }

    async fn served_subscription(
        client: &Session,
        server: &Session,
        range_filters: RangeFilters,
    ) -> Subscription {
        let (request, handler) = subscribe_requested(client, server, option(range_filters)).await;
        handler.ok(0, ContentExists::False).await.unwrap();
        request.await.unwrap().unwrap()
    }

    async fn update_received(
        client: &Session,
        server: &Session,
        subscription: &Subscription,
        change: RangeFilterUpdate,
    ) -> SubscribeUpdateHandler {
        let subscriber = client.subscriber();
        sent_update(
            subscriber.update_range_filters(subscription, change),
            server,
        )
        .await
    }

    #[tokio::test]
    async fn subscribe_and_fetch_filters_reach_the_handlers() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("filters-surfaced", Version::Draft23, 0, 8).await;
        let wanted = filters(&[objects(0, &[0..=0])]);

        // Act
        let (_request, subscribe) =
            subscribe_requested(&client, &server, option(wanted.clone())).await;
        let mut subscriber = client.subscriber();
        let fetched = wanted.clone();
        let _fetch = tokio::spawn(async move {
            let option = FetchOption {
                range_filters: fetched,
                ..FetchOption::default()
            };
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    location(1, 0),
                    option,
                )
                .await
                .map(|_| ())
        });
        let SessionEvent::Fetch(fetch) = next_event(&server).await else {
            panic!("expected FETCH");
        };

        // Assert
        assert_eq!(subscribe.range_filters, wanted);
        assert_eq!(fetch.fetch.range_filters, wanted);
    }

    #[tokio::test]
    async fn a_request_over_the_advertised_limit_is_refused_without_surfacing() {
        // Arrange: the server takes one range
        let (client, server) =
            connected_sessions_advertising("filters-over-limit", Version::Draft23, 0, 1).await;
        let two_ranges = filters(&[objects(0, &[0..=0, 2..=2])]);

        // Act
        let (_, _sender, mut answers) = raw_subscribe(&client, two_ranges).await;
        assert_invalid_filter(&mut answers).await;
        let (_request, next) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;

        // Assert: the first event is the request that follows
        assert_eq!(next.range_filters, RangeFilters::default());
    }

    #[tokio::test]
    async fn filters_fail_locally_without_draft23_or_over_the_peers_limit() {
        for (version, server_limit, peer_limit) in [
            (Version::Draft14, 8, 0),
            (Version::Draft18, 8, 0),
            (Version::Draft23, 0, 0),
            (Version::Draft23, 1, 1),
        ] {
            // Arrange
            let name = format!("filters-local-{version:?}-{server_limit}");
            let (client, server) =
                connected_sessions_advertising(&name, version, 0, server_limit).await;
            let two_ranges = filters(&[objects(0, &[0..=0, 2..=2])]);
            let mut subscriber = client.subscriber();

            // Act
            let subscribed = subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    "refused".into(),
                    option(two_ranges.clone()),
                )
                .await;
            let fetched = subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "refused".into(),
                    location(0, 0),
                    location(1, 0),
                    FetchOption {
                        range_filters: two_ranges,
                        ..FetchOption::default()
                    },
                )
                .await;
            let (_request, next) =
                subscribe_requested(&client, &server, SubscribeOption::default()).await;

            // Assert: nothing was written before the request that follows
            let expected = |failure: &RequestFailure| {
                matches!(
                    failure,
                    RequestFailure::RangeFiltersUnsupported { requested: 2, peer_limit: limit }
                        if *limit == peer_limit
                )
            };
            assert!(
                subscribed.is_err_and(|failure| expected(&failure)),
                "{name}"
            );
            assert!(fetched.is_err_and(|failure| expected(&failure)), "{name}");
            assert_eq!(next.track_name, TrackName::from("track"), "{name}");
        }
    }

    #[tokio::test]
    async fn an_update_replaces_and_removes_filters_and_counts_those_kept() {
        // Arrange: two ranges of the two the server takes
        let (client, server) =
            connected_sessions_advertising("filters-update", Version::Draft23, 0, 2).await;
        let start = filters(&[objects(0, &[0..=0, 2..=2])]);
        let subscription = served_subscription(&client, &server, start).await;
        let subscriber = client.subscriber();

        // Act: a third range on top of the two kept, then the same in place of them
        let over = subscriber
            .update_range_filters(&subscription, update(vec![subgroup_set()]))
            .await;
        let replacing = update(vec![
            RangeFilterChange::Remove(FilterKind::ObjectId),
            subgroup_set(),
        ]);
        let received = update_received(&client, &server, &subscription, replacing.clone()).await;
        let after = update(vec![RangeFilterChange::Set(objects(0, &[1..=1]))]);
        let received_after = update_received(&client, &server, &subscription, after.clone()).await;

        // Assert
        let over = over.unwrap_err().downcast::<RequestFailure>().unwrap();
        assert!(
            matches!(
                over,
                RequestFailure::RangeFiltersUnsupported {
                    requested: 3,
                    peer_limit: 2
                }
            ),
            "{over:?}"
        );
        assert_eq!(received.range_filter_update(), &replacing);
        assert_eq!(received_after.range_filter_update(), &after);
    }

    #[tokio::test]
    async fn an_update_given_up_before_its_credit_leaves_the_filters_in_force() {
        // Arrange: the subscription's update credit is taken
        let (client, server) =
            connected_sessions_advertising("filters-no-credit", Version::Draft23, 0, 2).await;
        let start = filters(&[objects(0, &[0..=0])]);
        let subscription = served_subscription(&client, &server, start.clone()).await;
        let subscriber = client.subscriber();
        let connection = subscriber.session.connection();
        let _credit = within(connection.control.admit_update(subscription.request_id()))
            .await
            .unwrap();

        // Act: the update waits for the credit and is given up there
        {
            let updating =
                subscriber.update_range_filters(&subscription, update(vec![subgroup_set()]));
            tokio::pin!(updating);
            assert!(futures::poll!(&mut updating).is_pending());
        }

        // Assert: nothing was sent, so nothing changed
        assert_eq!(*subscription.last_update().range_filters(), start);
    }

    #[tokio::test]
    async fn an_update_going_over_the_limit_with_the_filters_in_force_is_refused() {
        // Arrange: one range in force of the two the server takes
        let (client, server) =
            connected_sessions_advertising("filters-update-limit", Version::Draft23, 0, 2).await;
        let (_, sender, mut answers) =
            raw_subscribe(&client, filters(&[objects(0, &[0..=0])])).await;
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE");
        };
        handler.ok(0, ContentExists::False).await.unwrap();
        within(answers.receive()).await.unwrap();
        let two_more = update(vec![RangeFilterChange::Set(
            RangeFilter::new(0, FilterTarget::SubgroupId, vec![0..=0, 2..=2]).unwrap(),
        )]);

        // Act: two more ranges, alone within the limit
        let update_id = client
            .context()
            .connection()
            .control
            .take_request_id()
            .await;
        let message = encode_range_filter_update(Revision::Draft23, update_id, &two_more).unwrap();
        sender.send(&message).await.unwrap();

        // Assert
        assert_invalid_filter(&mut answers).await;
    }

    #[tokio::test]
    async fn a_range_filter_update_from_the_publisher_of_a_publish_closes_the_session() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("filters-from-publisher", Version::Draft23, 8, 8).await;
        let track = published_track_between(client, server).await;
        let request_id = track.published.request_id();
        let change = update(vec![subgroup_set()]);

        // Act: the publisher writes it on the PUBLISH stream
        let connection = track.client.publisher().session.connection();
        let update_id = connection.control.take_request_id().await;
        let message = encode_range_filter_update(Revision::Draft23, update_id, &change).unwrap();
        let stream = ControlChannel::of(&connection)
            .requests()
            .outgoing
            .get(&request_id)
            .cloned()
            .unwrap();
        stream.sender.send(&message).await.unwrap();
        let closed = within(track.client.closed()).await;

        // Assert: the peer closed the session with INVALID_PARAMETER
        assert_eq!(closed.code, Some(CloseCode::InvalidParameter as u32));
    }

    #[tokio::test]
    async fn an_object_filter_in_an_update_of_subscribe_tracks_closes_the_session() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("tracks-object-filter", Version::Draft23, 0, 8).await;
        let (request_id, _interest) =
            accepted_subscribe_tracks(&client, &server, SubscribeTracksOption::default()).await;
        let connection = client.context().connection();
        let update_id = connection.control.take_request_id().await;
        let change = update(vec![subgroup_set()]);
        let message = encode_range_filter_update(Revision::Draft23, update_id, &change).unwrap();
        let stream = ControlChannel::of(&connection)
            .requests()
            .outgoing
            .get(&request_id)
            .cloned()
            .unwrap();

        // Act
        stream.sender.send(&message).await.unwrap();
        let closed = within(client.closed()).await;

        // Assert: §9.5 allows only TRACK_PROPERTY_FILTER there
        assert_eq!(closed.code, Some(CloseCode::InvalidParameter as u32));
    }

    #[tokio::test]
    async fn a_track_property_filter_on_a_subscription_fails_locally() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("filters-track-local", Version::Draft23, 0, 8).await;
        let track =
            filters(&[RangeFilter::new(0, FilterTarget::TrackProperty(6), vec![0..=0]).unwrap()]);
        let mut subscriber = client.subscriber();

        // Act
        let subscribed = subscriber
            .subscribe(
                TrackNamespace::from(["ns"]),
                "refused".into(),
                option(track),
            )
            .await;
        let (_request, next) =
            subscribe_requested(&client, &server, SubscribeOption::default()).await;

        // Assert
        assert!(matches!(
            subscribed,
            Err(RequestFailure::TrackPropertyFilterNotAllowed)
        ));
        assert_eq!(next.track_name, TrackName::from("track"));
    }

    #[tokio::test]
    async fn a_track_filter_update_of_subscribe_tracks_is_not_supported() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("filters-tracks-update", Version::Draft23, 0, 8).await;
        let connection = client.context().connection();
        let request_id = connection.control.take_request_id().await;
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let mut answers = MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft23));
        let request = SubscribeNamespace::new(request_id, TrackNamespace::from(["ns"]), vec![]);
        let message =
            encode_subscribe_tracks(Revision::Draft23, &request, &Default::default()).unwrap();
        sender.send(&message).await.unwrap();
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_TRACKS");
        };
        handler.ok().await.unwrap();
        within(answers.receive()).await.unwrap();

        // Act
        let update_id = connection.control.take_request_id().await;
        let change = update(vec![RangeFilterChange::Set(
            RangeFilter::new(0, FilterTarget::TrackProperty(6), vec![0..=0]).unwrap(),
        )]);
        let message = encode_range_filter_update(Revision::Draft23, update_id, &change).unwrap();
        sender.send(&message).await.unwrap();
        let answer = within(answers.receive()).await;

        // Assert
        assert!(
            matches!(
                answer,
                Ok(Some(Message::RequestError(RequestErrorMessage {
                    code: RequestErrorCode::NotSupported,
                    ..
                })))
            ),
            "{answer:?}"
        );
    }

    fn two_updates(too_many_ranges: u64, accepted: u64) -> [BytesMut; 2] {
        let one = update(vec![subgroup_set()]);
        let two = update(vec![RangeFilterChange::Set(objects(0, &[0..=0, 2..=2]))]);
        [(accepted, one), (too_many_ranges, two)].map(|(request_id, change)| {
            encode_range_filter_update(Revision::Draft23, request_id, &change).unwrap()
        })
    }

    /// Returns once `channel` has read the peer's request `request_id`.
    async fn read_request(channel: &ControlChannel, request_id: u64) {
        within(async {
            while channel.next_peer_request_id() <= request_id {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_accepted_update_is_answered_before_a_refused_one_behind_it() {
        // Arrange: the server takes one range
        let (client, server) =
            connected_sessions_advertising("filters-answer-order", Version::Draft23, 0, 1).await;
        let (_, sender, mut answers) = raw_subscribe(&client, RangeFilters::default()).await;
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE");
        };
        handler.ok(0, ContentExists::False).await.unwrap();
        within(answers.receive()).await.unwrap();
        let control = &client.context().connection().control;
        let accepted = control.take_request_id().await;
        let refused = control.take_request_id().await;

        // Act: the application answers the first once the second was read
        for message in two_updates(refused, accepted) {
            sender.send(&message).await.unwrap();
        }
        let SessionEvent::SubscribeUpdate(first) = next_event(&server).await else {
            panic!("expected REQUEST_UPDATE");
        };
        read_request(ControlChannel::of(&server.context().connection()), refused).await;
        let _ = first.ok(None);

        // Assert
        let first_answer = within(answers.receive()).await;
        assert!(
            matches!(first_answer, Ok(Some(Message::RequestOk(_)))),
            "{first_answer:?}"
        );
        assert_invalid_filter(&mut answers).await;
    }

    #[tokio::test]
    async fn an_accepted_update_of_a_publish_is_answered_before_a_refused_one_behind_it() {
        // Arrange: the publisher takes one range
        let (client, server) =
            connected_sessions_advertising("filters-publish-order", Version::Draft23, 1, 8).await;
        let track = published_track_between(client, server).await;
        let connection = track.server.context().connection();
        let stream = ControlChannel::of(&connection)
            .requests()
            .incoming
            .get(&track.published.request_id())
            .cloned()
            .unwrap();
        let accepted = connection.control.take_request_id().await;
        let refused = connection.control.take_request_id().await;
        let answers = [(); 2].map(|_| stream.update_waiters.enqueue().written());

        // Act: the publisher answers the first once the second was read
        for message in two_updates(refused, accepted) {
            stream.sender.send(&message).await.unwrap();
        }
        let SessionEvent::SubscribeUpdate(first) = next_event(&track.client).await else {
            panic!("expected REQUEST_UPDATE");
        };
        let publisher = track.client.context().connection();
        read_request(ControlChannel::of(&publisher), refused).await;
        let _ = first.ok(None);

        // Assert
        let [first_answer, second_answer] = answers;
        within(first_answer.wait()).await.unwrap();
        let refusal = within(second_answer.wait()).await.unwrap_err();
        assert!(refusal.to_string().contains("InvalidFilter"), "{refusal}");
    }

    #[tokio::test]
    async fn the_subscriber_of_a_publish_updates_its_filters() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("filters-publish-update", Version::Draft23, 8, 8).await;
        let track = published_track_between(client, server).await;
        let change = update(vec![RangeFilterChange::Set(objects(0, &[0..=0]))]);
        let subscriber = track.server.subscriber();

        // Act
        let received = sent_update(
            subscriber.update_range_filters(&track.accepted, change.clone()),
            &track.client,
        )
        .await;

        // Assert
        assert_eq!(received.range_filter_update(), &change);
    }

    async fn accepted_subscribe_tracks(
        client: &Session,
        server: &Session,
        option: SubscribeTracksOption,
    ) -> (u64, SubscribeNamespaceHandler) {
        let subscriber = client.subscriber();
        let (request_id, handler) = within(async {
            tokio::join!(
                subscriber.subscribe_tracks(TrackNamespace::from(["ns"]), option),
                async {
                    let SessionEvent::SubscribeNameSpace(handler) = next_event(server).await else {
                        panic!("expected SUBSCRIBE_TRACKS");
                    };
                    handler.ok().await.unwrap();
                    handler
                }
            )
        })
        .await;
        (request_id.unwrap(), handler)
    }

    /// PUBLISHes `ns/track` from `server`, which `client` accepts with `answer`.
    async fn publish_under_subscribe_tracks(
        client: &Session,
        server: &Session,
        option: PublishOption,
        answer: (u8, FilterType, bool),
    ) -> (PublishHandler, Subscription, Subscription) {
        let publisher = server.publisher();
        let (published, (handler, accepted)) = within(async {
            tokio::join!(
                publisher.publish(TrackNamespace::from(["ns"]), "track".into(), option),
                async {
                    let SessionEvent::Publish(handler) = next_event(client).await else {
                        panic!("expected PUBLISH");
                    };
                    let (priority, filter, forward) = answer;
                    let accepted = handler.ok(priority, filter, forward).await.unwrap();
                    (handler, accepted)
                }
            )
        })
        .await;
        (handler, published.unwrap(), accepted)
    }

    #[tokio::test]
    async fn the_parameters_of_subscribe_tracks_start_the_publish_it_leads_to() {
        // Arrange
        let (client, server) =
            connected_sessions_advertising("tracks-parameters", Version::Draft23, 0, 8).await;
        let wanted = filters(&[
            objects(0, &[0..=0]),
            RangeFilter::new(0, FilterTarget::TrackProperty(0x06), vec![1..=2]).unwrap(),
        ]);
        let option = SubscribeTracksOption {
            forward: false,
            subscriber_priority: Some(5),
            group_order: GroupOrder::Descending,
            filter_type: Some(FilterType::NextGroupStart),
            delivery_timeout: Some(100),
            range_filters: wanted.clone(),
        };
        let (request_id, interest) = accepted_subscribe_tracks(&client, &server, option).await;

        // Act
        let (handler, published, _accepted) = publish_under_subscribe_tracks(
            &client,
            &server,
            PublishOption::default(),
            (5, FilterType::NextGroupStart, false),
        )
        .await;

        // Assert: draft-23 §3.6.2
        assert!(!interest.forward);
        assert_eq!(interest.range_filters, wanted);
        assert_eq!(handler.subscribe_tracks_id, Some(request_id));
        assert!(!handler.forward);
        let Subscription::PublisherInitiated(published) = published else {
            panic!("expected a publisher-initiated subscription");
        };
        assert_eq!(published.subscriber_priority, 5);
        assert_eq!(published.group_order, GroupOrder::Descending);
        assert_eq!(published.filter_type, FilterType::NextGroupStart);
        assert_eq!(published.delivery_timeout, Some(100));
        assert!(!published.forward);
    }

    #[tokio::test]
    async fn the_filters_of_subscribe_tracks_count_against_the_limit_of_its_publish() {
        // Arrange: the publisher takes one range, which SUBSCRIBE_TRACKS uses
        let (client, server) =
            connected_sessions_advertising("tracks-filter-limit", Version::Draft23, 0, 1).await;
        let option = SubscribeTracksOption {
            range_filters: filters(&[objects(0, &[0..=0])]),
            ..SubscribeTracksOption::default()
        };
        accepted_subscribe_tracks(&client, &server, option).await;
        let (_, _published, accepted) = publish_under_subscribe_tracks(
            &client,
            &server,
            PublishOption::default(),
            (128, FilterType::LargestObject, true),
        )
        .await;
        let subscriber = client.subscriber();
        // The update PUBLISH_OK leads to: dropped, so answered before the next.
        drop(next_event(&server).await);

        // Act: one range of another kind makes two
        let _ =
            within(subscriber.update_range_filters(&accepted, update(vec![subgroup_set()]))).await;
        let event = next_event(&client).await;

        // Assert
        assert!(
            matches!(&event, SessionEvent::PublishDone(done) if done.status_code() == PublishDoneCode::UpdateFailed),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn a_paused_update_of_subscribe_tracks_sets_the_state_of_later_publishes() {
        // Arrange: a paused SUBSCRIBE_TRACKS
        let (client, server) =
            connected_sessions_advertising("tracks-unpause", Version::Draft23, 0, 0).await;
        let connection = client.context().connection();
        let request_id = connection.control.take_request_id().await;
        let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
        let sender = StreamSender::new(send_stream);
        let mut answers = MessageReceiver::new(receive_stream, MessageDecoder(Revision::Draft23));
        let request = SubscribeNamespace::new(request_id, TrackNamespace::from(["ns"]), vec![]);
        let paused = SubscribeTracksOption {
            forward: false,
            ..SubscribeTracksOption::default()
        };
        let message = encode_subscribe_tracks(Revision::Draft23, &request, &paused).unwrap();
        sender.send(&message).await.unwrap();
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_TRACKS");
        };
        handler.ok().await.unwrap();
        within(answers.receive()).await.unwrap();

        // Act: PAUSED alone, then a PUBLISH whose sender still has the first state
        let unpause = PublishOk {
            request_id,
            forward: true,
            subscriber_priority: 128,
            group_order: GroupOrder::Publisher,
            filter_type: FilterType::AbsoluteStart {
                location: location(0, 0),
            },
            delivery_timeout: None,
            new_group_request: None,
        };
        let update_id = connection.control.take_request_id().await;
        let changes = publish_ok_changes(&unpause, false, Default::default());
        let message = encode_publish_ok_update(update_id, &changes).unwrap();
        sender.send(&message).await.unwrap();
        within(answers.receive()).await.unwrap();
        let stale = PublishOption {
            forward: false,
            ..PublishOption::default()
        };
        let (publish, published, _accepted) = publish_under_subscribe_tracks(
            &client,
            &server,
            stale,
            (128, FilterType::LargestObject, true),
        )
        .await;

        // Assert: draft-23 §9.19.18
        assert!(publish.forward);
        assert!(matches!(
            published,
            Subscription::PublisherInitiated(published) if published.forward
        ));
    }
}
