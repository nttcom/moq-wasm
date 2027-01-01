use std::sync::{Arc, Weak};

use tracing::{Instrument, Span};

use crate::{
    RequestErrorCode, SessionEvent,
    modules::executor::{self, JoinHandle},
    modules::moqt::{
        control_plane::{
            constants::TerminationErrorCode,
            control_messages::messages::request_error::RequestError,
            enums::{RequestRejection, ResponseMessage},
            error_codes::{PublishDoneCode, RequestKind},
            handler::{
                fetch_cancel_handler::FetchCancelHandler, fetch_handler::FetchHandler,
                go_away_handler::GoAwayHandler, publish_done_handler::PublishDoneHandler,
                publish_handler::PublishHandler,
                publish_namespace_cancel_handler::PublishNamespaceCancelHandler,
                publish_namespace_done_handler::PublishNamespaceDoneHandler,
                publish_namespace_handler::PublishNamespaceHandler,
                subscribe_handler::SubscribeHandler,
                subscribe_namespace_handler::SubscribeNamespaceHandler,
                subscribe_update_handler::SubscribeUpdateHandler,
                track_status_handler::TrackStatusHandler, unsubscribe_handler::UnsubscribeHandler,
                unsubscribe_namespace_handler::UnsubscribeNamespaceHandler,
            },
            namespace_interest::NamespaceInterest,
        },
        data_plane::stream::stream_receiver::FrameReceiveError,
        domains::{
            connection::{Connection, RequestRef, WireRequestId},
            session_context::SessionContext,
        },
        names::FullTrackName,
        runtime::tasks::publish_done_expiry_task::PublishDoneExpiry,
        version::{
            OutgoingResponse,
            draft14::{
                ControlChannel, Entry, PeerRequest, ReceivedResponse, RequestIdViolation,
                control_message_decoder::BiStreamReceiver, error_codes, handle_late_response,
                received_message::ReceivedMessage,
            },
            track_subscriptions::{Admission, SameKind, SubscriptionRequest, refuse_duplicate},
        },
    },
};

#[cfg(test)]
mod model_based_tests;

enum DepacketizeResult {
    SessionEvent(SessionEvent),
    Subscription(SessionEvent, Admission, FullTrackName),
    ResponseMessage(WireRequestId, ResponseMessage),
    Handled,
    SessionClosed,
}

pub(crate) struct ControlMessageReceiveTask;

impl ControlMessageReceiveTask {
    pub(crate) fn run(
        mut receive_stream: BiStreamReceiver,
        session_context: Weak<SessionContext>,
        connection: Weak<Connection>,
        publish_done_sender: tokio::sync::mpsc::UnboundedSender<PublishDoneExpiry>,
        session_span: Span,
    ) -> JoinHandle {
        let fail_inflight_requests = connection
            .upgrade()
            .map(|connection| ControlChannel::of(&connection).fail_inflight_requests_on_drop());
        executor::spawn(
            "Control Message Receiver",
                async move {
                    let _fail_inflight_requests = fail_inflight_requests;
                    loop {
                        if let (Some(session), Some(connection)) =
                            (session_context.upgrade(), connection.upgrade())
                        {
                            let received_message = match receive_stream.receive().await {
                                Ok(Some(received_message)) => received_message,
                                Ok(None) => {
                                    tracing::debug!("control stream ended");
                                    break;
                                }
                                Err(FrameReceiveError::Decode { reason: error, .. }) => {
                                    tracing::error!(%error, "Protocol violation: unknown control message type");
                                    connection.close_with_error(
                                        TerminationErrorCode::ProtocolViolation,
                                        "unknown control message type",
                                    );
                                    break;
                                }
                                Err(error) => {
                                    tracing::debug!(%error, "control stream closed");
                                    break;
                                }
                            };

                            if let Some((request_id, opens)) = new_request(&received_message) {
                                let channel = ControlChannel::of(&connection);
                                match channel.accept_peer_request_id(request_id, opens) {
                                    Ok(None) => {}
                                    Ok(Some(kind)) => {
                                        refuse_request(channel, kind, request_id).await;
                                        continue;
                                    }
                                    Err(RequestIdViolation { code, reason }) => {
                                        tracing::error!(
                                            request_id = request_id.get(),
                                            error_reason = %reason,
                                            "Protocol violation: invalid Request ID"
                                        );
                                        connection.close_with_error(code, reason);
                                        break;
                                    }
                                }
                            }
                            let resolved =
                                Self::resolve_message(&session, &connection, received_message);
                            // After the message has ended what it ends, and
                            // for REQUESTS_BLOCKED, which may follow an end
                            // whose MAX_REQUEST_ID was not sent.
                            ControlChannel::of(&connection).send_max_request_id().await;
                            match resolved {
                                DepacketizeResult::SessionEvent(event) => {
                                    emit(&session, &connection, &publish_done_sender, event).await;
                                }
                                DepacketizeResult::Subscription(event, admission, track) => {
                                    match admission {
                                        Admission::Duplicate => refuse_duplicate(event).await,
                                        Admission::Waiting => {
                                            unreachable!("draft-14 passes SameKind::Accepted")
                                        }
                                        Admission::Admitted => {
                                            emit(&session, &connection, &publish_done_sender, event)
                                                .await;
                                        }
                                        Admission::Replaces(replaced) => {
                                            let channel = ControlChannel::of(&connection);
                                            for request_id in replaced {
                                                channel
                                                    .withdraw_replaced_subscribe(request_id, &track)
                                                    .await;
                                            }
                                            emit(&session, &connection, &publish_done_sender, event)
                                                .await;
                                        }
                                    }
                                }
                                DepacketizeResult::Handled => {}
                                DepacketizeResult::SessionClosed => break,
                                DepacketizeResult::ResponseMessage(request_id, message) => {
                                    let inflight_request = ControlChannel::of(&connection)
                                        .take_inflight_request(request_id);
                                    match inflight_request {
                                        Some(Entry::Waiting {
                                            sender,
                                            on_late_response,
                                        }) => {
                                            let subscribed =
                                                matches!(message, ResponseMessage::SubscribeOk(_));
                                            let channel = ControlChannel::of(&connection);
                                            if subscribed
                                                || matches!(message, ResponseMessage::SubscribeError(..))
                                            {
                                                channel.subscriptions()
                                                    .subscribe_answered(request_id, subscribed);
                                            } else if matches!(message, ResponseMessage::PublishError(..))
                                            {
                                                channel.subscription_ended(request_id);
                                            }
                                            let (handed_over, released) =
                                                tokio::sync::oneshot::channel();
                                            let sent = sender.send(Some(ReceivedResponse::new(
                                                message,
                                                &session,
                                                &connection,
                                                request_id,
                                                on_late_response,
                                                handed_over,
                                            )));
                                            if subscribed && sent.is_ok() {
                                                let _ = released.await;
                                            }
                                        }
                                        Some(Entry::Abandoned { on_late_response: action, .. }) => {
                                            handle_late_response(
                                                &session, &connection, request_id, action,
                                                message,
                                            )
                                            .await;
                                        }
                                        None => {
                                            tracing::error!(
                                                request_id = request_id.get(),
                                                "Protocol violation: response for unknown or already-completed Request ID; closing session"
                                            );
                                            connection.close_with_error(
                                                TerminationErrorCode::ProtocolViolation,
                                                "received response for unknown or already-completed Request ID",
                                            );
                                            break;
                                        }
                                    }
                                }
                            }
                        } else {
                            tracing::debug!("Control Message Receiver stopped: the session was dropped");
                            break;
                        }
                    }
                }
            .instrument(session_span),
        )
    }

    fn resolve_message(
        session: &Arc<SessionContext>,
        connection: &Arc<Connection>,
        received_message: ReceivedMessage,
    ) -> DepacketizeResult {
        tracing::debug!(message = ?received_message, "Event: message_type");
        if let Some((request_id, code, reason)) =
            reference_to_unused_request_id(connection, &received_message)
        {
            tracing::error!(
                request_id = request_id.get(),
                error_reason = reason,
                "Message for a Request ID that never existed; closing session"
            );
            connection.close_with_error(code, reason);
            return DepacketizeResult::SessionClosed;
        }
        match received_message {
            ReceivedMessage::Subscribe(subscribe) => {
                let track = subscribe.full_track_name();
                let admission = ControlChannel::of(connection).subscriptions().received(
                    SubscriptionRequest::Subscribe,
                    WireRequestId::new(subscribe.request_id),
                    track.clone(),
                    SameKind::Accepted,
                );
                let subscribe_handler =
                    SubscribeHandler::new(session.clone(), connection.clone(), subscribe);
                DepacketizeResult::Subscription(
                    SessionEvent::Subscribe(subscribe_handler),
                    admission,
                    track,
                )
            }
            ReceivedMessage::Unsubscribe(unsubscribe) => {
                let channel = ControlChannel::of(connection);
                let request_id = WireRequestId::new(unsubscribe.request_id);
                channel.subscription_ended(request_id);
                channel
                    .peer_requests()
                    .end(request_id, |request| *request == PeerRequest::Subscribe);
                let unsubscribe_handler =
                    UnsubscribeHandler::new(session.clone(), RequestRef::Wire(request_id));
                DepacketizeResult::SessionEvent(SessionEvent::Unsubscribe(unsubscribe_handler))
            }
            ReceivedMessage::SubscribeOk(subscribe_ok) => {
                let request_id = WireRequestId::new(subscribe_ok.request_id);
                let response = ResponseMessage::SubscribeOk(subscribe_ok);
                DepacketizeResult::ResponseMessage(request_id, response)
            }
            ReceivedMessage::SubscribeError(error) => error_response(
                error,
                RequestKind::Subscribe,
                ResponseMessage::SubscribeError,
            ),
            ReceivedMessage::Publish(publish) => {
                let track = publish.full_track_name();
                let admission = ControlChannel::of(connection).subscriptions().received(
                    SubscriptionRequest::Publish,
                    WireRequestId::new(publish.request_id),
                    track.clone(),
                    SameKind::Accepted,
                );
                let publish_handler =
                    PublishHandler::new(session.clone(), connection.clone(), publish);
                DepacketizeResult::Subscription(
                    SessionEvent::Publish(publish_handler),
                    admission,
                    track,
                )
            }
            ReceivedMessage::PublishOk(publish_ok) => {
                let request_id = WireRequestId::new(publish_ok.request_id);
                let response = ResponseMessage::PublishOk(publish_ok);
                DepacketizeResult::ResponseMessage(request_id, response)
            }
            ReceivedMessage::PublishError(error) => {
                error_response(error, RequestKind::Publish, ResponseMessage::PublishError)
            }
            ReceivedMessage::PublishNamespace(publish_namespace) => {
                let publish_namespace_handler =
                    PublishNamespaceHandler::new(connection.clone(), publish_namespace);
                DepacketizeResult::SessionEvent(SessionEvent::PublishNamespace(
                    publish_namespace_handler,
                ))
            }
            ReceivedMessage::PublishNamespaceDone(publish_namespace_done) => {
                ControlChannel::of(connection).peer_requests().end_matching(
                    &PeerRequest::PublishNamespace(publish_namespace_done.track_namespace.clone()),
                );
                let publish_namespace_done_handler = PublishNamespaceDoneHandler {
                    track_namespace: publish_namespace_done.track_namespace,
                    request_id: None,
                };
                DepacketizeResult::SessionEvent(SessionEvent::PublishNamespaceDone(
                    publish_namespace_done_handler,
                ))
            }
            ReceivedMessage::PublishNamespaceOk(publish_namespace_ok) => {
                DepacketizeResult::ResponseMessage(
                    WireRequestId::new(publish_namespace_ok.request_id),
                    ResponseMessage::PublishNamespaceOk,
                )
            }
            ReceivedMessage::PublishNamespaceError(error) => error_response(
                error,
                RequestKind::PublishNamespace,
                ResponseMessage::PublishNamespaceError,
            ),
            ReceivedMessage::SubscribeNamespace(subscribe_namespace) => {
                let subscribe_namespace_handler =
                    SubscribeNamespaceHandler::new(connection.clone(), subscribe_namespace);
                DepacketizeResult::SessionEvent(SessionEvent::SubscribeNameSpace(
                    subscribe_namespace_handler,
                ))
            }
            ReceivedMessage::SubscribeNamespaceOk(subscribe_namespace_ok) => {
                DepacketizeResult::ResponseMessage(
                    WireRequestId::new(subscribe_namespace_ok.request_id),
                    ResponseMessage::SubscribeNameSpaceOk,
                )
            }
            ReceivedMessage::SubscribeNamespaceError(error) => error_response(
                error,
                RequestKind::SubscribeNamespace,
                ResponseMessage::SubscribeNameSpaceError,
            ),
            ReceivedMessage::UnsubscribeNamespace(unsubscribe_namespace) => {
                ControlChannel::of(connection).peer_requests().end_matching(
                    &PeerRequest::SubscribeNamespace(
                        unsubscribe_namespace.track_namespace_prefix.clone(),
                    ),
                );
                let unsubscribe_namespace_handler = UnsubscribeNamespaceHandler {
                    track_namespace_prefix: unsubscribe_namespace.track_namespace_prefix,
                    interest: NamespaceInterest::NamespacesAndTracks,
                    request_id: None,
                };
                DepacketizeResult::SessionEvent(SessionEvent::UnsubscribeNamespace(
                    unsubscribe_namespace_handler,
                ))
            }
            ReceivedMessage::Fetch(fetch) => {
                let fetch_handler = FetchHandler::new(session.clone(), connection.clone(), fetch);
                DepacketizeResult::SessionEvent(SessionEvent::Fetch(fetch_handler))
            }
            ReceivedMessage::FetchOk(fetch_ok) => {
                let request_id = WireRequestId::new(fetch_ok.request_id);
                let response = ResponseMessage::FetchOk(fetch_ok);
                DepacketizeResult::ResponseMessage(request_id, response)
            }
            ReceivedMessage::FetchError(error) => {
                error_response(error, RequestKind::Fetch, ResponseMessage::FetchError)
            }
            ReceivedMessage::SubscribeUpdate(subscribe_update) => {
                let subscribe_update_handler =
                    SubscribeUpdateHandler::new(session.clone(), connection, subscribe_update);
                DepacketizeResult::SessionEvent(SessionEvent::SubscribeUpdate(
                    subscribe_update_handler,
                ))
            }
            ReceivedMessage::PublishDone(publish_done) => {
                let channel = ControlChannel::of(connection);
                let request_id = WireRequestId::new(publish_done.request_id);
                channel.subscription_ended(request_id);
                channel
                    .peer_requests()
                    .end(request_id, |request| *request == PeerRequest::Publish);
                let publish_done_handler = PublishDoneHandler::new(
                    RequestRef::Wire(request_id),
                    error_codes::publish_done_code_from_wire(publish_done.status_code)
                        .unwrap_or(PublishDoneCode::InternalError),
                    publish_done.stream_count,
                    publish_done.error_reason,
                );
                DepacketizeResult::SessionEvent(SessionEvent::PublishDone(publish_done_handler))
            }
            ReceivedMessage::FetchCancel(fetch_cancel) => {
                ControlChannel::of(connection)
                    .peer_requests()
                    .end(WireRequestId::new(fetch_cancel.request_id), |request| {
                        *request == PeerRequest::Fetch
                    });
                let fetch_cancel_handler = FetchCancelHandler::for_request(
                    session.clone(),
                    connection.logical_request_id(WireRequestId::new(fetch_cancel.request_id)),
                );
                DepacketizeResult::SessionEvent(SessionEvent::FetchCancel(fetch_cancel_handler))
            }
            ReceivedMessage::PublishNamespaceCancel(publish_namespace_cancel) => {
                let track_namespace = publish_namespace_cancel.track_namespace;
                session.forget_cancelled_namespace(connection.generation, track_namespace.clone());
                let publish_namespace_cancel_handler = PublishNamespaceCancelHandler::new(
                    track_namespace,
                    error_codes::request_error_code_from_wire(
                        publish_namespace_cancel.error_code,
                        RequestKind::PublishNamespace,
                    ),
                    publish_namespace_cancel.error_reason,
                );
                DepacketizeResult::SessionEvent(SessionEvent::PublishNamespaceCancel(
                    publish_namespace_cancel_handler,
                ))
            }
            ReceivedMessage::GoAway(go_away) => {
                if let Err(reason) = connection.note_go_away_received(&go_away.new_session_uri) {
                    tracing::error!(error_reason = %reason, "protocol violation");
                    connection.close_with_error(TerminationErrorCode::ProtocolViolation, reason);
                    return DepacketizeResult::SessionClosed;
                }
                let go_away_handler = GoAwayHandler::new(go_away);
                DepacketizeResult::SessionEvent(SessionEvent::GoAway(go_away_handler))
            }
            ReceivedMessage::MaxRequestId(max_request_id) => {
                if let Err(reason) = ControlChannel::of(connection)
                    .raise_peer_request_id_limit(max_request_id.request_id)
                {
                    tracing::error!(error_reason = %reason, "Protocol violation");
                    connection.close_with_error(TerminationErrorCode::ProtocolViolation, reason);
                    return DepacketizeResult::SessionClosed;
                }
                DepacketizeResult::Handled
            }
            ReceivedMessage::RequestsBlocked(requests_blocked) => {
                tracing::debug!(
                    maximum_request_id = requests_blocked.maximum_request_id,
                    "REQUESTS_BLOCKED received"
                );
                DepacketizeResult::Handled
            }
            ReceivedMessage::TrackStatus(track_status) => {
                let track_status_handler =
                    TrackStatusHandler::new(connection.clone(), track_status);
                DepacketizeResult::SessionEvent(SessionEvent::TrackStatus(track_status_handler))
            }
            ReceivedMessage::TrackStatusOk(track_status_ok) => {
                let request_id = WireRequestId::new(track_status_ok.request_id);
                let response = ResponseMessage::TrackStatusOk(track_status_ok);
                DepacketizeResult::ResponseMessage(request_id, response)
            }
            ReceivedMessage::TrackStatusError(error) => error_response(
                error,
                RequestKind::TrackStatus,
                ResponseMessage::TrackStatusError,
            ),
            ReceivedMessage::ClientSetup(_) | ReceivedMessage::ServerSetup(_) => {
                tracing::error!(
                    "Protocol violation: SETUP received after the session was established"
                );
                connection.close_with_error(
                    TerminationErrorCode::ProtocolViolation,
                    "SETUP received after the session was established",
                );
                DepacketizeResult::SessionClosed
            }
            ReceivedMessage::FatalError(reason) => {
                tracing::error!(error_reason = %reason, "Protocol violation: malformed control message payload");
                connection.close_with_error(
                    TerminationErrorCode::ProtocolViolation,
                    "malformed control message payload",
                );
                DepacketizeResult::SessionClosed
            }
        }
    }
}

async fn emit(
    session: &SessionContext,
    connection: &Connection,
    publish_done_sender: &tokio::sync::mpsc::UnboundedSender<PublishDoneExpiry>,
    event: SessionEvent,
) {
    session.room_for_event(connection).await;
    if let Some(expiry) = connection.apply_session_event(&event) {
        let _ = publish_done_sender.send(expiry);
    }
    if let Err(error) = connection.event_sender.send(event) {
        tracing::error!(?error, "failed to send a control message");
    }
}

/// Answers a request past the open ones the peer may have with its error
/// message. Its Request ID is below the Maximum Request ID, so
/// TOO_MANY_REQUESTS (§9.5) does not apply.
async fn refuse_request(channel: &ControlChannel, kind: RequestKind, request_id: WireRequestId) {
    tracing::warn!(
        request_id = request_id.get(),
        "request refused: too many open requests"
    );
    let refusal = OutgoingResponse::Error {
        kind,
        request_id,
        code: RequestErrorCode::InternalError,
        reason_phrase: "too many open requests".to_string(),
        redirect: None,
    };
    if let Err(error) = channel.respond(refusal).await {
        tracing::debug!(%error, "failed to refuse a request");
    }
}

/// The Request ID of a message that starts a new request (§9.1), and the
/// request it leaves open.
fn new_request(message: &ReceivedMessage) -> Option<(WireRequestId, Option<PeerRequest>)> {
    match message {
        ReceivedMessage::Subscribe(m) => Some((
            WireRequestId::new(m.request_id),
            Some(PeerRequest::Subscribe),
        )),
        ReceivedMessage::TrackStatus(m) => Some((
            WireRequestId::new(m.request_id),
            Some(PeerRequest::TrackStatus),
        )),
        ReceivedMessage::SubscribeUpdate(m) => Some((WireRequestId::new(m.request_id), None)),
        ReceivedMessage::Fetch(m) => {
            Some((WireRequestId::new(m.request_id), Some(PeerRequest::Fetch)))
        }
        ReceivedMessage::Publish(m) => {
            Some((WireRequestId::new(m.request_id), Some(PeerRequest::Publish)))
        }
        ReceivedMessage::PublishNamespace(m) => Some((
            WireRequestId::new(m.request_id),
            Some(PeerRequest::PublishNamespace(m.track_namespace.clone())),
        )),
        ReceivedMessage::SubscribeNamespace(m) => Some((
            WireRequestId::new(m.request_id),
            Some(PeerRequest::SubscribeNamespace(
                m.track_namespace_prefix.clone(),
            )),
        )),
        ReceivedMessage::ClientSetup(_)
        | ReceivedMessage::ServerSetup(_)
        | ReceivedMessage::GoAway(_)
        | ReceivedMessage::MaxRequestId(_)
        | ReceivedMessage::RequestsBlocked(_)
        | ReceivedMessage::PublishNamespaceOk(_)
        | ReceivedMessage::PublishNamespaceError(_)
        | ReceivedMessage::PublishNamespaceDone(_)
        | ReceivedMessage::PublishNamespaceCancel(_)
        | ReceivedMessage::SubscribeNamespaceOk(_)
        | ReceivedMessage::SubscribeNamespaceError(_)
        | ReceivedMessage::UnsubscribeNamespace(_)
        | ReceivedMessage::PublishOk(_)
        | ReceivedMessage::PublishError(_)
        | ReceivedMessage::PublishDone(_)
        | ReceivedMessage::SubscribeOk(_)
        | ReceivedMessage::SubscribeError(_)
        | ReceivedMessage::Unsubscribe(_)
        | ReceivedMessage::FetchOk(_)
        | ReceivedMessage::FetchError(_)
        | ReceivedMessage::FetchCancel(_)
        | ReceivedMessage::TrackStatusOk(_)
        | ReceivedMessage::TrackStatusError(_)
        | ReceivedMessage::FatalError(_) => None,
    }
}

fn reference_to_unused_request_id(
    connection: &Connection,
    message: &ReceivedMessage,
) -> Option<(WireRequestId, TerminationErrorCode, &'static str)> {
    let reference = match message {
        ReceivedMessage::SubscribeUpdate(m) => (
            WireRequestId::new(m.subscription_request_id),
            TerminationErrorCode::ProtocolViolation,
            "SUBSCRIBE_UPDATE for a Request ID that never existed",
        ),
        ReceivedMessage::PublishDone(m) => (
            WireRequestId::new(m.request_id),
            TerminationErrorCode::InvalidRequestId,
            "PUBLISH_DONE for a Request ID that never existed",
        ),
        ReceivedMessage::ClientSetup(_)
        | ReceivedMessage::ServerSetup(_)
        | ReceivedMessage::GoAway(_)
        | ReceivedMessage::MaxRequestId(_)
        | ReceivedMessage::RequestsBlocked(_)
        | ReceivedMessage::PublishNamespace(_)
        | ReceivedMessage::PublishNamespaceOk(_)
        | ReceivedMessage::PublishNamespaceError(_)
        | ReceivedMessage::PublishNamespaceDone(_)
        | ReceivedMessage::PublishNamespaceCancel(_)
        | ReceivedMessage::SubscribeNamespace(_)
        | ReceivedMessage::SubscribeNamespaceOk(_)
        | ReceivedMessage::SubscribeNamespaceError(_)
        | ReceivedMessage::UnsubscribeNamespace(_)
        | ReceivedMessage::Publish(_)
        | ReceivedMessage::PublishOk(_)
        | ReceivedMessage::PublishError(_)
        | ReceivedMessage::Subscribe(_)
        | ReceivedMessage::SubscribeOk(_)
        | ReceivedMessage::SubscribeError(_)
        | ReceivedMessage::Unsubscribe(_)
        | ReceivedMessage::Fetch(_)
        | ReceivedMessage::FetchOk(_)
        | ReceivedMessage::FetchError(_)
        | ReceivedMessage::FetchCancel(_)
        | ReceivedMessage::TrackStatus(_)
        | ReceivedMessage::TrackStatusOk(_)
        | ReceivedMessage::TrackStatusError(_)
        | ReceivedMessage::FatalError(_) => return None,
    };
    (!ControlChannel::of(connection).request_id_has_existed(reference.0)).then_some(reference)
}

fn error_response(
    error: RequestError,
    kind: RequestKind,
    response: fn(RequestRejection) -> ResponseMessage,
) -> DepacketizeResult {
    let request_id = WireRequestId::new(error.request_id);
    let rejection = RequestRejection {
        request_id: error.request_id,
        code: error_codes::request_error_code_from_wire(error.error_code, kind),
        reason: error.reason_phrase,
        redirect: None,
    };
    DepacketizeResult::ResponseMessage(request_id, response(rejection))
}

#[cfg(test)]
mod tests {
    use crate::TrackNamespace;
    use bytes::BytesMut;
    use std::time::Duration;

    use crate::{
        RequestErrorCode, SessionEvent, Version,
        modules::{
            moqt::{
                control_plane::{
                    control_messages::messages::subscribe_update::SubscribeUpdate,
                    error_codes::PublishDoneCode,
                },
                version::draft14::ControlChannel,
            },
            test_support::{
                DISCONNECT_TIMEOUT, next_event, published_track, received_subscribe_update,
                spawn_connected_native_sessions, subscribed_track, subscription, within,
            },
        },
        object::{ContentExists, Location},
        publish::PublishOption,
        subscribe::SubscribeOption,
    };

    const NEVER_USED_REQUEST_ID: u64 = 1000;

    #[tokio::test]
    async fn a_draft14_unknown_message_type_closes_the_session() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("unknown-message-type").await;
        let connection = client.subscriber().session.connection();
        let mut control_stream = ControlChannel::of(&connection).send_stream.hold().await;

        // Act: draft-14 defines no Message Type 0x3f
        control_stream
            .send(&BytesMut::from(&[0x3f, 0x00, 0x00][..]))
            .await
            .unwrap();

        // Assert: draft-14 §9 MUST close the session
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();
        assert_eq!(close.code, Some(0x3));
        assert_eq!(close.reason, "unknown control message type");
    }

    #[tokio::test]
    async fn a_draft14_update_of_a_request_id_that_never_existed_closes_the_session() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("update-never-existed").await;

        // Act
        client
            .subscriber()
            .update_forward(&subscription(NEVER_USED_REQUEST_ID, 0), true)
            .await
            .unwrap();

        // Assert: draft-14 §9.10 PROTOCOL_VIOLATION
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();
        assert_eq!(close.code, Some(0x3));
        assert_eq!(
            close.reason,
            "SUBSCRIBE_UPDATE for a Request ID that never existed"
        );
    }

    #[tokio::test]
    async fn a_draft14_publish_done_of_a_request_id_that_never_existed_closes_the_session() {
        // Arrange
        let (client, _server) = spawn_connected_native_sessions("publish-done-never-existed").await;

        // Act: the first Request ID, which no request has used yet
        client
            .publisher()
            .publish_done(
                &subscription(0, 0),
                PublishDoneCode::TrackEnded,
                0,
                String::new(),
            )
            .await
            .unwrap();

        // Assert: draft-14 §9.1 INVALID_REQUEST_ID
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
            .await
            .unwrap();
        assert_eq!(close.code, Some(0x4));
        assert_eq!(
            close.reason,
            "PUBLISH_DONE for a Request ID that never existed"
        );
    }

    #[tokio::test]
    async fn a_draft14_subscribe_of_a_track_whose_publish_was_refused_is_admitted() {
        // Arrange: the peer refuses this side's PUBLISH of ns/track
        let (client, server) =
            spawn_connected_native_sessions("subscribe-after-publish-error").await;
        let publisher = client.publisher();
        let (refused, ()) = within(async {
            tokio::join!(
                publisher.publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default()
                ),
                async {
                    let SessionEvent::Publish(handler) = next_event(&server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    handler
                        .error(RequestErrorCode::InternalError, "not now".to_string())
                        .await
                        .unwrap();
                }
            )
        })
        .await;
        assert!(refused.is_err(), "{refused:?}");

        // Act: the peer subscribes to the track it refused
        let mut subscriber = server.subscriber();
        let mut subscribing = Box::pin(subscriber.subscribe(
            TrackNamespace::from(["ns"]),
            "track".into(),
            SubscribeOption::default(),
        ));
        let event = tokio::select! {
            event = next_event(&client) => event,
            refused = &mut subscribing => {
                panic!("the SUBSCRIBE was not handed to the application: {refused:?}")
            }
        };

        // Assert: the refused PUBLISH freed the track, so the SUBSCRIBE is answered
        let SessionEvent::Subscribe(handler) = event else {
            panic!("expected SUBSCRIBE, got {event:?}");
        };
        handler
            .ok(Duration::ZERO, ContentExists::False)
            .await
            .unwrap();
        within(subscribing).await.unwrap();
    }

    #[tokio::test]
    async fn a_draft14_update_of_an_ended_subscription_reaches_the_application() {
        // Arrange
        let track = subscribed_track("update-ended-subscription", Version::Draft14).await;
        track
            .client
            .subscriber()
            .unsubscribe(&track.subscription)
            .await
            .unwrap();
        let event = next_event(&track.server).await;
        assert!(matches!(event, SessionEvent::Unsubscribe(_)), "{event:?}");

        let connection = track.client.subscriber().session.connection();
        let reservation = connection.control.reserve_request_id().await.unwrap();
        let update = SubscribeUpdate {
            request_id: reservation.request_id().get(),
            subscription_request_id: track.subscription.request_id(),
            start_location: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_plus_one: 0,
            subscriber_priority: 128,
            forward: false,
            authorization_tokens: vec![],
            delivery_timeout: None,
            new_group_request: None,
        };

        // Act: the subscriber sends nothing more for it, so write it directly
        connection
            .control
            .send_subscribe_update(reservation, update, false)
            .await
            .unwrap();

        // Assert: draft-14 §9.10 closes the session only for a Request ID that never existed
        let event = next_event(&track.server).await;
        let SessionEvent::SubscribeUpdate(update) = event else {
            panic!("expected SUBSCRIBE_UPDATE, got {event:?}");
        };
        assert_eq!(
            update.subscription_request_id(),
            track.subscription.request_id()
        );
    }

    #[tokio::test]
    async fn a_draft14_update_of_a_publish_the_session_sent_reaches_the_application() {
        // Arrange
        let track = published_track("update-of-own-publish").await;

        // Act
        let update = received_subscribe_update(&track).await;

        // Assert: draft-14 §9.10 names the PUBLISH's own Request ID
        assert_eq!(
            update.subscription_request_id(),
            track.published.request_id()
        );
    }
}
