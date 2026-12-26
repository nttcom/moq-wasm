pub(super) mod incoming;
pub(super) mod outgoing;
mod updates;

use std::sync::{Arc, Weak};

use futures::{FutureExt, future::select};
use tracing::{Instrument, Span};

use incoming::IncomingRequestTask;

use super::{
    ControlChannel, RequestStreamKind, Revision, Scope,
    codec::CloseCode,
    message_stream::{MessageDecoder, MessageReceiver},
    messages::{
        self, Message, RequestErrorMessage, RequestOkMessage, has_mandatory_track_property,
    },
    parameters::{
        AUTHORIZATION_TOKEN, FILL_PARAMETERS, NEW_GROUP_REQUEST, OBJECT_DELIVERY_TIMEOUT,
        OBJECT_PROPERTY_FILTER, OBJECTID_FILTER, PAUSED, PRIORITY_FILTER, Parameter,
        SUBGROUP_DELIVERY_TIMEOUT, SUBGROUP_FILTER, SUBSCRIBER_PRIORITY, SUBSCRIPTION_FILTER,
        TRACK_NAMESPACE_PREFIX, TRACK_PROPERTY_FILTER,
    },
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
                enums::{RequestId, RequestRejection},
                error_codes::{PublishDoneCode, RequestErrorCode},
                handler::{
                    go_away_handler::GoAwayHandler, publish_done_handler::PublishDoneHandler,
                },
            },
            data_plane::stream::{
                stream_receiver::StreamReceiveError, stream_sender::StreamSender,
            },
            domains::{connection::Connection, session_context::SessionContext},
            version::update_answer::UpdateWaiters,
        },
        transport::read_error::ReadError,
    },
};

pub(super) const TOO_MANY_FILTER_RANGES: &str = "more filter ranges than MAX_FILTER_RANGES";

/// Fails the updates still waiting once the task reading their stream ends.
struct CloseUpdates(Arc<UpdateWaiters>);

impl Drop for CloseUpdates {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn emit(scope: &Scope, event: SessionEvent) {
    if let SessionEvent::PublishDone(handler) = &event {
        scope.connection.end_subscription(handler.request_id());
        if let Some(publish_done_sender) = scope.channel().publish_done_sender() {
            let _ = publish_done_sender.send(handler.clone());
        }
    }
    scope.connection.note_namespace_event(&event);
    if let Err(error) = scope.connection.event_sender.send(event) {
        tracing::debug!(?error, "session event dropped: the session is gone");
    }
}

fn close_on_violation(scope: &Scope, close_code: impl Into<Option<CloseCode>>, reason: &str) {
    close_on_violation_with(
        scope,
        TerminationErrorCode::ProtocolViolation,
        close_code.into(),
        reason,
    );
}

/// Closes over a message that did not decode, with the code its decoder
/// names, as KEY_VALUE_FORMATTING_ERROR for a Token (draft-18 §10.2.2).
fn close_on_bad_message(scope: &Scope, receiver: &MessageReceiver, reason: &str) {
    let code = receiver
        .violation_code()
        .unwrap_or(TerminationErrorCode::ProtocolViolation);
    close_on_violation_with(scope, code, receiver.close_code(), reason);
}

fn close_on_violation_with(
    scope: &Scope,
    code: TerminationErrorCode,
    close_code: Option<CloseCode>,
    reason: &str,
) {
    tracing::error!(
        error_reason = reason,
        "Protocol violation on a control or request stream; closing session"
    );
    scope
        .connection
        .close_for_violation(close_code, code, reason);
}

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

fn refused_track(
    revision: Revision,
    request_id: RequestId,
    properties: &TrackProperties,
) -> Option<RequestRejection> {
    let (code, reason) = if messages::has_malformed_immutable_properties(properties.iter()) {
        (
            RequestErrorCode::MalformedTrack,
            "malformed Immutable Properties",
        )
    } else if has_mandatory_track_property(revision.version(), properties) {
        (
            RequestErrorCode::UnsupportedExtension,
            "mandatory track property not understood",
        )
    } else {
        return None;
    };
    Some(RequestRejection {
        request_id,
        code,
        reason: reason.to_string(),
        redirect: None,
    })
}

fn accept_request_go_away(scope: &Scope, received_before: bool, new_session_uri: &str) -> bool {
    let checked = if received_before {
        Err((
            CloseCode::UnexpectedMessage,
            "received a second GOAWAY on a request stream",
        ))
    } else {
        scope
            .connection
            .check_go_away_uri(new_session_uri)
            .map_err(|reason| (CloseCode::RoleViolation, reason))
    };
    match checked {
        Ok(()) => true,
        Err((close_code, reason)) => {
            close_on_violation(scope, close_code, reason);
            false
        }
    }
}

/// §10.2.1: whether the REQUEST_OK answering `request` takes `parameter`;
/// `request` is `None` for a REQUEST_UPDATE_OK. The decoder has already
/// refused what no REQUEST_OK takes.
fn request_ok_takes(request: Option<&RequestStreamKind>, parameter: &Parameter) -> bool {
    match request {
        // §10.14: TRACK_STATUS_OK holds what SUBSCRIBE_OK would.
        None | Some(RequestStreamKind::TrackStatus) => {
            matches!(
                parameter,
                Parameter::Expires(_) | Parameter::LargestObject(_)
            )
        }
        Some(RequestStreamKind::Publish) => !matches!(parameter, Parameter::LargestObject(_)),
        Some(_) => false,
    }
}

/// draft-18 §10.5, draft-23 §9.3: the parameters and Track Properties of a
/// REQUEST_OK depend on the request it answers; `request` is `None` for a
/// REQUEST_UPDATE_OK. `false` after closing the session on one that does not
/// belong.
fn accept_request_ok(
    scope: &Scope,
    request: Option<&RequestStreamKind>,
    ok: &RequestOkMessage,
) -> bool {
    let draft23 = scope.revision() == Revision::Draft23;
    let takes_properties = matches!(request, Some(RequestStreamKind::TrackStatus))
        || (draft23 && matches!(request, Some(RequestStreamKind::Fetch)));
    let takes = |parameter: &Parameter| {
        if !draft23 {
            return request_ok_takes(request, parameter);
        }
        !matches!(parameter, Parameter::LargestObject(_))
            || matches!(
                request,
                None | Some(RequestStreamKind::Fetch | RequestStreamKind::TrackStatus)
            )
    };
    let (close_code, violation) =
        if !takes_properties && ok.track_properties.iter().next().is_some() {
            (CloseCode::InvalidField, "Track Properties in a REQUEST_OK")
        } else if !ok.parameters.iter().all(takes) {
            (
                CloseCode::InvalidParameter,
                "message parameter not allowed in this REQUEST_OK",
            )
        } else {
            return true;
        };
    close_on_violation(scope, close_code, violation);
    false
}

/// §10.6.1: a Redirect a server receives names no Connect URI, and one
/// answering PUBLISH_NAMESPACE or SUBSCRIBE_NAMESPACE names no Track Name,
/// nor in draft-23 one answering SUBSCRIBE_TRACKS (§9.4.2.1).
/// `false` after closing the session when `error` carries a Redirect that
/// breaks either rule.
fn accept_request_error(
    scope: &Scope,
    kind: &RequestStreamKind,
    error: &RequestErrorMessage,
) -> bool {
    let namespace_scoped = match kind {
        RequestStreamKind::PublishNamespace(_) | RequestStreamKind::SubscribeNamespace(_) => true,
        RequestStreamKind::SubscribeTracks(_) => scope.revision() == Revision::Draft23,
        _ => false,
    };
    let violation = error
        .redirect
        .as_ref()
        .and_then(|redirect| redirect.violation(scope.connection.is_server(), namespace_scoped));
    match violation {
        Some(reason) => {
            // A server is never given a Connect URI (§9.4.2.1); the other
            // rule is about the Track Name field.
            let server_uri = scope.connection.is_server()
                && error
                    .redirect
                    .as_ref()
                    .is_some_and(|redirect| !redirect.connect_uri.is_empty());
            let close_code = match server_uri {
                true => CloseCode::RoleViolation,
                false => CloseCode::InvalidField,
            };
            close_on_violation(scope, close_code, reason);
            false
        }
        None => true,
    }
}

const SUBSCRIPTION_UPDATE_PARAMETERS: &[u64] = &[
    OBJECT_DELIVERY_TIMEOUT,
    AUTHORIZATION_TOKEN,
    SUBGROUP_DELIVERY_TIMEOUT,
    PAUSED,
    SUBSCRIBER_PRIORITY,
    SUBSCRIPTION_FILTER,
    FILL_PARAMETERS,
    SUBGROUP_FILTER,
    OBJECTID_FILTER,
    PRIORITY_FILTER,
    OBJECT_PROPERTY_FILTER,
    NEW_GROUP_REQUEST,
];

/// The parameters a REQUEST_UPDATE from this side's peer may carry for its
/// request of `kind` (draft-23 §9.5). On a PUBLISH stream the peer is the
/// publisher when `kind` came in from it, and Range Filters come only from a
/// subscriber (§3.3.2).
fn update_parameters(kind: &RequestStreamKind, from_subscriber: bool) -> Vec<u64> {
    match kind {
        RequestStreamKind::Subscribe => SUBSCRIPTION_UPDATE_PARAMETERS.to_vec(),
        RequestStreamKind::Publish => SUBSCRIPTION_UPDATE_PARAMETERS
            .iter()
            .copied()
            .filter(|parameter| {
                from_subscriber || !(SUBGROUP_FILTER..=TRACK_PROPERTY_FILTER).contains(parameter)
            })
            .collect(),
        RequestStreamKind::Fetch => vec![AUTHORIZATION_TOKEN, SUBSCRIBER_PRIORITY],
        RequestStreamKind::PublishNamespace(_) => vec![AUTHORIZATION_TOKEN],
        RequestStreamKind::SubscribeNamespace(_) => {
            vec![AUTHORIZATION_TOKEN, TRACK_NAMESPACE_PREFIX]
        }
        RequestStreamKind::SubscribeTracks(_) => vec![
            AUTHORIZATION_TOKEN,
            PAUSED,
            TRACK_PROPERTY_FILTER,
            TRACK_NAMESPACE_PREFIX,
        ],
        RequestStreamKind::TrackStatus => Vec::new(),
    }
}

/// `false` after closing the session over a REQUEST_UPDATE that carries a
/// parameter its request does not take (§9.19.1).
fn accept_update_parameters(
    scope: &Scope,
    kind: &RequestStreamKind,
    from_subscriber: bool,
    parameter_types: &[u64],
) -> bool {
    let allowed = update_parameters(kind, from_subscriber);
    let takes = parameter_types
        .iter()
        .all(|parameter| allowed.contains(parameter));
    if !takes {
        close_on_violation(
            scope,
            CloseCode::InvalidParameter,
            "a parameter the updated request does not take",
        );
    }
    takes
}

/// Answers a REQUEST_UPDATE this endpoint does not serve. A subscription
/// whose update failed also ends with PUBLISH_DONE (draft-23 §9.5);
/// `serves_subscription` says this side is its publisher.
async fn refuse_update(
    revision: Revision,
    sender: &StreamSender,
    serves_subscription: bool,
    code: RequestErrorCode,
    reason: &str,
) {
    let error = messages::encode_request_error(revision, code, reason);
    // The Stream Count is not known here (§9.9).
    let done = serves_subscription.then(|| {
        messages::encode_publish_done(revision, PublishDoneCode::UpdateFailed, u64::MAX, reason)
    });
    for message in [Some(error), done].into_iter().flatten() {
        let Ok(message) = message else { return };
        if sender.send(&message).await.is_err() {
            return;
        }
    }
    let _ = sender.close().await;
}

async fn room_for_event(connection: &Weak<Connection>) {
    if let Some(scope) = Scope::of(connection) {
        scope.session.room_for_event(&scope.connection).await;
    }
}

async fn receive_unless_cancelled(
    receiver: &mut MessageReceiver,
    reader_stop: &tokio::sync::Notify,
    room: impl Future<Output = ()>,
) -> Option<Result<Option<Message>, StreamReceiveError>> {
    let stopped = reader_stop.notified();
    tokio::pin!(stopped);
    let received = tokio::select! {
        biased;
        () = &mut stopped => {
            receiver.stop(super::cancelled());
            return None;
        }
        received = async {
            room.await;
            receiver.receive().await
        } => received,
    };
    // A cancel can land after `stopped` was polled and before the receive
    // completes in the same poll; the end read then answers its reset.
    let ended = matches!(received, Ok(None) | Err(StreamReceiveError::Closed(_)));
    if ended && stopped.now_or_never().is_some() {
        return None;
    }
    Some(received)
}

pub(crate) fn run_control_receiver(
    control_stream: MessageReceiver,
    session: Weak<SessionContext>,
    connection: Weak<Connection>,
    publish_done_sender: tokio::sync::mpsc::UnboundedSender<PublishDoneHandler>,
    span: Span,
) -> JoinHandle {
    if let Some(connection) = connection.upgrade() {
        ControlChannel::of(&connection).bind(
            session,
            Arc::downgrade(&connection),
            publish_done_sender,
        );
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
                    let close_code =
                        match scope.connection.is_server() && !go_away.new_session_uri.is_empty() {
                            true => CloseCode::RoleViolation,
                            false => CloseCode::UnexpectedMessage,
                        };
                    close_on_violation(&scope, close_code, reason);
                    return;
                }
                emit(
                    &scope,
                    SessionEvent::GoAway(GoAwayHandler::new(GoAway::new(go_away.new_session_uri))),
                );
            }
            Ok(Some(_)) => {
                close_on_violation(
                    &scope,
                    CloseCode::UnexpectedMessage,
                    "unexpected message on the control stream",
                );
                return;
            }
            Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => {
                tracing::debug!("control stream ended with the session");
                return;
            }
            Ok(None) | Err(StreamReceiveError::Closed(_)) => {
                close_on_violation(
                    &scope,
                    CloseCode::ClosedControlStream,
                    "the control stream closed",
                );
                return;
            }
            Err(
                StreamReceiveError::Decode(reason) | StreamReceiveError::ProtocolViolation(reason),
            ) => {
                close_on_bad_message(&scope, &control_stream, &reason);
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
        let (revision, accepted) = match connection.upgrade() {
            Some(connection) => (
                ControlChannel::of(&connection).revision(),
                connection.transport.accept_bi().await,
            ),
            None => return,
        };
        match accepted {
            Ok((send_stream, receive_stream)) => {
                IncomingRequestTask::run(
                    connection.clone(),
                    Arc::new(StreamSender::new(send_stream)),
                    MessageReceiver::new(receive_stream, MessageDecoder(revision)),
                );
            }
            Err(error) => {
                tracing::debug!(%error, "stopped accepting request streams: the session ended");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, task::Poll};

    use bytes::{Bytes, BytesMut};

    use super::{RequestStreamKind, messages, receive_unless_cancelled, update_parameters};
    use crate::modules::{
        moqt::{
            control_plane::control_messages::messages::parameters::{
                authorization_token::AuthorizationToken,
                range_filter::{FilterKind, RangeFilterChange},
            },
            names::TrackNamespace,
            version::draft18::{
                Revision, codec,
                message_stream::{MessageDecoder, MessageReceiver},
                parameters::{FILL_PARAMETERS, LocationFilter, Parameter, put_parameters},
            },
        },
        transport::transport_receive_stream::MockTransportReceiveStream,
    };

    #[tokio::test]
    async fn a_stream_end_read_after_a_cancel_lands_mid_poll_reads_as_cancelled() {
        // Arrange: the cancel lands after `reader_stop` was polled, and the peer's half ends in the same poll, as its FIN answering the cancel's reset
        let reader_stop = Arc::new(tokio::sync::Notify::new());
        let cancel = reader_stop.clone();
        let mut receive_stream = MockTransportReceiveStream::new();
        receive_stream.expect_poll_read().returning(move |_, _| {
            cancel.notify_one();
            Poll::Ready(Ok(()))
        });
        let mut receiver =
            MessageReceiver::new(Box::new(receive_stream), MessageDecoder(Revision::Draft18));

        // Act
        let received =
            receive_unless_cancelled(&mut receiver, &reader_stop, std::future::ready(())).await;

        // Assert
        assert!(received.is_none(), "{received:?}");
    }

    #[test]
    fn a_draft23_update_is_taken_with_every_parameter_listed_for_its_request() {
        let remove = |kind| Parameter::range_filter(&RangeFilterChange::Remove(kind));
        let token = || {
            Parameter::AuthorizationToken(AuthorizationToken::UseValue {
                token_type: 1,
                token_value: Bytes::from_static(b"token"),
            })
        };
        let prefix = || Parameter::TrackNamespacePrefix(TrackNamespace::from(["ns"]));
        let publisher = || {
            vec![
                Parameter::ObjectDeliveryTimeout(1),
                token(),
                Parameter::SubgroupDeliveryTimeout(1),
                Parameter::Forward(true),
                Parameter::SubscriberPriority(1),
                Parameter::LocationFilter(LocationFilter::NextObject),
                // FILL_PARAMETERS holding no parameter; `put_parameters`
                // writes none itself
                Parameter::RangeFilter {
                    kind: FILL_PARAMETERS,
                    value: Bytes::from_static(&[0]),
                },
                Parameter::NewGroupRequest(1),
            ]
        };
        let subscriber = || {
            let mut parameters = publisher();
            parameters.extend([
                remove(FilterKind::SubgroupId),
                remove(FilterKind::ObjectId),
                remove(FilterKind::PublisherPriority),
                remove(FilterKind::ObjectProperty),
            ]);
            parameters
        };
        let namespace = TrackNamespace::from(["ns"]);
        // draft-23 §9.5
        for (kind, from_subscriber, listed) in [
            (RequestStreamKind::Subscribe, true, subscriber()),
            (RequestStreamKind::Publish, true, subscriber()),
            (RequestStreamKind::Publish, false, publisher()),
            (
                RequestStreamKind::Fetch,
                true,
                vec![token(), Parameter::SubscriberPriority(1)],
            ),
            (
                RequestStreamKind::PublishNamespace(namespace.clone()),
                true,
                vec![token()],
            ),
            (
                RequestStreamKind::SubscribeNamespace(namespace.clone()),
                true,
                vec![token(), prefix()],
            ),
            (
                RequestStreamKind::SubscribeTracks(namespace.clone()),
                true,
                vec![
                    token(),
                    Parameter::Forward(true),
                    remove(FilterKind::TrackProperty),
                    prefix(),
                ],
            ),
        ] {
            for parameter in listed {
                // Arrange
                let mut payload = BytesMut::new();
                codec::put_vi64(&mut payload, 2);
                put_parameters(
                    Revision::Draft23,
                    &mut payload,
                    std::slice::from_ref(&parameter),
                )
                .unwrap();
                let mut framed =
                    messages::frame(Revision::Draft23, messages::REQUEST_UPDATE, &payload).unwrap();
                let (message_type, payload) =
                    messages::take_message(Revision::Draft23, &mut framed).unwrap();

                // Act
                let decoded = messages::decode_message(Revision::Draft23, message_type, payload);

                // Assert
                let parameter_types = match decoded {
                    Ok(messages::Message::RequestUpdate(update)) => update.parameter_types,
                    Ok(messages::Message::RefusedUpdate {
                        parameter_types, ..
                    }) => parameter_types,
                    decoded => panic!("{parameter:?} decoded as {decoded:?}"),
                };
                let allowed = update_parameters(&kind, from_subscriber);
                assert!(
                    parameter_types.len() == 1 && allowed.contains(&parameter_types[0]),
                    "{parameter:?} on {kind:?}: {parameter_types:?}"
                );
            }
        }
    }
}
