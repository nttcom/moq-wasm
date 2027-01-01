use crate::modules::moqt::names::{TrackName, TrackNamespace};
pub(crate) mod fetch;
pub(crate) mod namespace;
pub(crate) mod subscribe;
mod update;

use std::sync::Arc;

use crate::{
    RequestFailure, Subscription, TrackReader,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                parameters::authorization_token::AuthorizationToken, subscribe::Subscribe,
            },
            enums::ResponseMessage,
        },
        data_plane::data_receiver::DataReceiver,
        domains::{
            connection::{Connection, LogicalRequestId, LogicalTrackAlias, WireRequestId},
            request_failure::record_outcome,
            session_context::SessionContext,
        },
        version::{OutgoingRequest, Version},
    },
    object::GroupOrder,
    subscribe::FilterType,
    wire::TrackStatusOk,
};

pub struct Subscriber {
    pub(crate) session: Arc<SessionContext>,
}

impl Subscriber {
    pub fn version(&self) -> Version {
        self.session.connection().control.version()
    }

    pub(crate) async fn refresh_authorization_token(
        &self,
        app_id: String,
        token: &str,
    ) -> Result<(), RequestFailure> {
        self.track_status(
            TrackNamespace::from([app_id]),
            TrackName::from("update_auth_token"),
            vec![AuthorizationToken::use_value_utf8(token)],
        )
        .await
        .map(drop)
    }

    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.track_status",
        skip_all,
        fields(
            track_namespace = %track_namespace,
            track_name = %track_name,
            request_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    pub async fn track_status(
        &self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        authorization_tokens: Vec<AuthorizationToken>,
    ) -> Result<TrackStatusOk, RequestFailure> {
        record_outcome(
            self.track_status_answered(track_namespace, track_name, authorization_tokens)
                .await,
        )
    }

    async fn track_status_answered(
        &self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        authorization_tokens: Vec<AuthorizationToken>,
    ) -> Result<TrackStatusOk, RequestFailure> {
        let connection = self.session.connection();
        let reservation = connection.reserve_request_id().await?;
        let request_id = reservation.request_id();
        let track_status = Subscribe {
            request_id: request_id.get(),
            track_namespace,
            track_name,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: false,
            filter_type: FilterType::LargestObject,
            authorization_tokens,
            delivery_timeout: None,
            rendezvous_timeout: None,
            new_group_request: None,
            trace_context: None,
        };
        let pending = connection
            .send_request(reservation, OutgoingRequest::TrackStatus(track_status))
            .await?;
        tracing::Span::current().record("request_id", request_id.get());
        let response = pending.response().await?.accept();
        match response {
            ResponseMessage::TrackStatusOk(message) => {
                tracing::info!(request_id = request_id.get(), "TRACK_STATUS_OK received");
                Ok(message)
            }
            ResponseMessage::TrackStatusError(rejection) => {
                tracing::info!(
                    request_id = rejection.request_id,
                    error_code = ?rejection.code,
                    error_reason = %rejection.reason,
                    "TRACK_STATUS_ERROR received"
                );
                Err(rejection.into())
            }
            _ => Err(RequestFailure::mismatched_response()),
        }
    }

    pub fn track_reader(&self, subscription: &Subscription) -> TrackReader {
        TrackReader::of(
            Subscriber {
                session: self.session.clone(),
            },
            subscription.clone(),
        )
    }

    fn on_live_connections(
        &self,
        logical_id: LogicalRequestId,
    ) -> Vec<(Arc<Connection>, WireRequestId)> {
        self.session
            .live_connections()
            .into_iter()
            .filter_map(|connection| {
                let wire_id = connection.wire_request_id(logical_id)?;
                Some((connection, wire_id))
            })
            .collect()
    }

    fn on_open_subscription_connections(
        &self,
        logical_id: LogicalRequestId,
    ) -> Vec<(Arc<Connection>, WireRequestId)> {
        let mut connections = self.on_live_connections(logical_id);
        connections.retain(|(connection, wire_id)| !connection.subscription_ended(*wire_id));
        connections
    }

    fn on_live_connection(
        &self,
        logical_id: LogicalRequestId,
    ) -> Option<(Arc<Connection>, WireRequestId)> {
        self.on_live_connections(logical_id).into_iter().next()
    }

    /// Takes the receiver of `subscription`'s subgroup streams and datagrams.
    /// Fails when it was already taken or the subscription is not known.
    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.accept_data_receiver",
        skip_all,
        fields(track_alias = subscription.track_alias())
    )]
    pub async fn accept_data_receiver(
        &mut self,
        subscription: &Subscription,
    ) -> anyhow::Result<DataReceiver> {
        let track_alias = subscription.track_alias();
        let channel = self
            .session
            .receiver_map
            .lock()
            .await
            .remove(&LogicalTrackAlias::new(track_alias))
            .ok_or_else(|| anyhow::anyhow!("No receiver for track_alias: {}", track_alias))?;
        Ok(DataReceiver::new(
            track_alias,
            channel.receiver,
            channel.version,
            self.session
                .object_ledger(subscription.track_namespace(), subscription.track_name()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::{TrackName, TrackNamespace};
    use std::time::Duration;

    use bytes::Bytes;
    use futures::FutureExt;
    use proptest::prelude::*;
    use tokio::runtime::Builder;

    use crate::namespace::NamespaceInterest;
    use crate::object::GroupOrder;
    use crate::publish::PublishDoneCode;

    use tokio::task::JoinHandle;

    use crate::{
        RequestErrorCode, RequestFailure, Session, SessionEvent, Subscription,
        TerminationErrorCode, TrackEvent, TrackReader, Version,
        fetch::{
            Fetch, FetchCancelHandler, FetchDataReceiver, FetchDataSender, FetchHandle,
            FetchHandler, FetchOption, FetchParams,
        },
        modules::{
            moqt::domains::connection::{
                IncomingObjectNotification, LogicalRequestId, WireRequestId,
            },
            test_support::{
                DISCONNECT_TIMEOUT, DRAFTS, HANDSHAKE_TIMEOUT, NEW_GROUP_AFTER,
                SUBSCRIBER_PRIORITY, capture_telemetry, connected_sessions, data_receiver,
                deferred_send::{DeferredSendKind, in_memory_draft18_sessions_deferring},
                first_subgroup_stream, in_memory_draft18_sessions, largest, location, next_event,
                next_subgroup, notify_datagram, object_with_extensions, open_subgroup,
                read_fetch_objects, read_subgroup_objects, receive_disconnected,
                send_subgroup_object, send_until_stopped, send_without_waiting, sent_update,
                spawn_connected_draft18_sessions, spawn_connected_native_sessions,
                spawn_connected_native_sessions_following_go_away, start_subscribe_group_start,
                subscribe_namespace_accepted, subscribed_track,
                update_steps::{UpdateOption, UpdateStep},
                wait_for_control_delivery, wait_for_draft14_response, within,
            },
            transport::transport_send_stream::TransportSendError,
        },
        object::{
            ContentExists, DataStreamResetCode, ExtensionHeaders, ForwardingPreference, Location,
            Object, ObjectStatus,
        },
        subscribe::{FilterType, SubscribeHandler, SubscribeOption, SubscribeUpdateHandler},
    };

    const START: Location = Location {
        group_id: 0,
        object_id: 0,
    };
    const END: Location = Location {
        group_id: 1,
        object_id: 0,
    };
    const TRACK: &str = "track";
    /// Exceeds quinn's default limit of 100 open streams per type, so a FETCH
    /// stream that is never finished or stopped stalls a later round.
    const REPEATED_FETCHES: usize = 150;

    fn fetch_object(location: Location, payload: &'static [u8]) -> Object {
        Object {
            location,
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::from_static(payload),
            ends_group: false,
        }
    }

    async fn start_fetch(
        client: &Session,
        server: &Session,
        track_name: &str,
    ) -> (
        JoinHandle<Result<FetchHandle, RequestFailure>>,
        FetchHandler,
    ) {
        let mut subscriber = client.subscriber();
        let track_name = track_name.to_string();
        let request = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(track_name),
                    START,
                    END,
                    FetchOption::default(),
                )
                .await
        });
        let SessionEvent::Fetch(handler) = next_event(server).await else {
            panic!("expected FETCH from the client");
        };
        (request, handler)
    }

    fn has_pending_fetch(client: &Session, request_id: u64) -> bool {
        let session = client.subscriber().session;
        session
            .connection()
            .fetch_notification_map
            .lock()
            .unwrap()
            .contains_key(&WireRequestId::new(request_id))
            || session
                .fetch_receiver_map
                .lock()
                .unwrap()
                .contains_key(&LogicalRequestId::new(request_id))
    }

    async fn serve_fetch(
        server: &Session,
        handler: &FetchHandler,
        end: Location,
        objects: &[Object],
    ) {
        handler.ok(false, end).await.unwrap();
        let sender = server
            .publisher()
            .create_fetch_stream(handler.request_id)
            .await
            .unwrap();
        for object in objects {
            sender.send_object(object).await.unwrap();
        }
        sender.close().await.unwrap();
    }

    async fn receive_fetch(
        client: &Session,
        request: JoinHandle<Result<FetchHandle, RequestFailure>>,
    ) -> (FetchHandle, Vec<Object>) {
        let handle = request.await.unwrap().unwrap();
        let mut receiver = client
            .subscriber()
            .accept_fetch_receiver(&handle)
            .await
            .unwrap();
        let objects = read_fetch_objects(&mut receiver).await;
        (handle, objects)
    }

    async fn complete_fetch(
        client: &Session,
        server: &Session,
        objects: &[Object],
    ) -> (FetchHandle, Vec<Object>) {
        let (request, handler) = start_fetch(client, server, TRACK).await;
        serve_fetch(server, &handler, END, objects).await;
        receive_fetch(client, request).await
    }

    struct OpenFetch {
        handle: FetchHandle,
        handler: FetchHandler,
        sender: FetchDataSender,
        receiver: FetchDataReceiver,
    }

    async fn open_fetch(
        client: &Session,
        server: &Session,
        track_name: &str,
        first: &Object,
    ) -> OpenFetch {
        let (request, handler) = start_fetch(client, server, track_name).await;
        handler.ok(false, END).await.unwrap();
        let sender = server
            .publisher()
            .create_fetch_stream(handler.request_id)
            .await
            .unwrap();
        sender.send_object(first).await.unwrap();
        let handle = request.await.unwrap().unwrap();
        let receiver = client
            .subscriber()
            .accept_fetch_receiver(&handle)
            .await
            .unwrap();
        OpenFetch {
            handle,
            handler,
            sender,
            receiver,
        }
    }

    async fn receive_fetch_cancel(server: &Session) -> FetchCancelHandler {
        let SessionEvent::FetchCancel(cancel) = next_event(server).await else {
            panic!("expected FETCH_CANCEL from the client");
        };
        cancel
    }

    fn holds_ledger(client: &Session) -> bool {
        client
            .subscriber()
            .session
            .holds_ledger(&TrackNamespace::from(["ns"]), &TrackName::from(TRACK))
    }

    async fn fetch_never_taken_keeps_no_ledger(client: Session, server: Session) {
        // Arrange
        let (request, handler) = start_fetch(&client, &server, TRACK).await;
        // Act: the response ends while the application never takes it
        serve_fetch(&server, &handler, END, &[fetch_object(START, b"object")]).await;
        let _handle = request.await.unwrap().unwrap();
        // Assert
        assert!(!holds_ledger(&client));
    }

    #[tokio::test]
    async fn unsubscribe_namespace_reaches_the_other_connection_after_one_send_fails() {
        // Arrange: a client on two connections, as while it follows a GOAWAY
        let (client, server) = in_memory_draft18_sessions().await;
        let (next, next_server, gate) =
            in_memory_draft18_sessions_deferring(DeferredSendKind::FailedReset).await;
        for (client, server) in [(&client, &server), (&next, &next_server)] {
            subscribe_namespace_accepted(client, server, &["ns"], NamespaceInterest::Namespaces)
                .await;
        }
        client.context().move_to(next.context().connection());
        gate.open();

        // Act
        let unsubscribed = within(
            client
                .subscriber()
                .unsubscribe_namespace(TrackNamespace::from(["ns"])),
        )
        .await;
        let event = next_event(&server).await;

        // Assert
        assert!(unsubscribed.is_err());
        assert!(
            matches!(event, SessionEvent::UnsubscribeNamespace(_)),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn unsubscribe_reaches_the_other_connection_after_one_send_fails() {
        // Arrange: a client on two connections, as while it follows a GOAWAY
        let (client, server) = in_memory_draft18_sessions().await;
        let (next, next_server, gate) =
            in_memory_draft18_sessions_deferring(DeferredSendKind::FailedReset).await;
        let mut subscribers = [client.subscriber(), next.subscriber()];
        let mut accepted = Vec::new();
        for (subscriber, server) in subscribers.iter_mut().zip([&server, &next_server]) {
            let (subscription, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        TrackNamespace::from(["ns"]),
                        TrackName::from(TRACK),
                        SubscribeOption::default()
                    ),
                    async {
                        let SessionEvent::Subscribe(handler) = next_event(server).await else {
                            panic!("expected SUBSCRIBE");
                        };
                        handler
                            .ok(Duration::ZERO, ContentExists::False)
                            .await
                            .unwrap();
                    }
                )
            })
            .await;
            accepted.push(subscription.unwrap());
        }
        client.context().move_to(next.context().connection());
        gate.open();

        // Act
        let unsubscribed = client.subscriber().unsubscribe(&accepted[0]).await;
        let event = next_event(&server).await;

        // Assert
        assert!(unsubscribed.is_err());
        assert!(
            matches!(event, SessionEvent::Unsubscribe(_)),
            "expected UNSUBSCRIBE, got {event:?}"
        );
    }

    #[tokio::test]
    async fn a_fetch_whose_response_is_never_taken_keeps_no_ledger() {
        for version in DRAFTS {
            let (client, server) =
                connected_sessions("subscriber-fetch-ledger-untaken", version).await;
            fetch_never_taken_keeps_no_ledger(client, server).await;
        }
    }

    async fn fetch_releases_the_ledger_at_its_end(client: Session, server: Session) {
        // Arrange
        let (request, handler) = start_fetch(&client, &server, TRACK).await;
        serve_fetch(&server, &handler, END, &[fetch_object(START, b"object")]).await;
        let handle = request.await.unwrap().unwrap();
        let mut receiver = client
            .subscriber()
            .accept_fetch_receiver(&handle)
            .await
            .unwrap();
        let held_while_read = holds_ledger(&client);
        // Act: read up to the FIN, keeping the receiver
        within(read_fetch_objects(&mut receiver)).await;
        // Assert: draft-18 §5.2, the FETCH state ends with the FIN
        assert!(held_while_read);
        assert!(!holds_ledger(&client));
    }

    #[tokio::test]
    async fn a_fetch_response_read_to_its_end_releases_the_ledger() {
        for version in DRAFTS {
            let (client, server) = connected_sessions("subscriber-fetch-ledger-end", version).await;
            fetch_releases_the_ledger_at_its_end(client, server).await;
        }
    }

    #[tokio::test]
    async fn accepted_fetch_releases_its_stream_sender_and_keeps_delivering_objects() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-fetch-sender", version).await;
            let (request, handler) = start_fetch(&client, &server, TRACK).await;
            handler.ok(false, END).await.unwrap();
            let fetch_sender = server
                .publisher()
                .create_fetch_stream(handler.request_id)
                .await
                .unwrap();
            let fetch_handle = request.await.unwrap().unwrap();

            // Act
            let mut fetch_receiver = client
                .subscriber()
                .accept_fetch_receiver(&fetch_handle)
                .await
                .unwrap();
            fetch_sender
                .send_object(&fetch_object(START, b"object"))
                .await
                .unwrap();
            let object = fetch_receiver.receive().await.unwrap();

            // Assert
            assert!(
                !client
                    .subscriber()
                    .session
                    .connection()
                    .fetch_notification_map
                    .lock()
                    .unwrap()
                    .contains_key(&WireRequestId::new(fetch_handle.request_id))
            );
            assert!(
                matches!(&object, Fetch::Object(received) if *received == fetch_object(START, b"object")),
                "{object:?}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_receiver_fails_when_the_peer_disconnects_before_the_stream() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-fetch-disconnect-before-stream", version).await;
            let (request, handler) = start_fetch(&client, &server, TRACK).await;
            handler.ok(false, END).await.unwrap();
            let fetch_handle = request.await.unwrap().unwrap();
            let mut subscriber = client.subscriber();

            // Act
            server.close_with_error(TerminationErrorCode::NoError, "closing");
            let accepted = tokio::time::timeout(
                DISCONNECT_TIMEOUT,
                subscriber.accept_fetch_receiver(&fetch_handle),
            )
            .await;

            // Assert
            let accepted = accepted.expect("the stream wait ends once the peer disconnects");
            assert!(accepted.is_err(), "{accepted:?}");
        }
    }

    #[tokio::test]
    async fn fetch_ok_hands_its_max_cache_duration_to_the_fetch_handle() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-fetch-max-cache-duration", version).await;
            let (request, mut handler) = start_fetch(&client, &server, TRACK).await;
            handler.track_properties.set_max_cache_duration(Some(2_000));

            // Act
            handler.ok(false, END).await.unwrap();

            // Assert
            let fetch_handle = request.await.unwrap().unwrap();
            assert_eq!(
                fetch_handle.track_properties.max_cache_duration(),
                Some(2_000)
            );
        }
    }

    #[tokio::test]
    async fn rejected_fetch_releases_its_pending_state() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-fetch-rejected", version).await;
            let (request, handler) = start_fetch(&client, &server, TRACK).await;

            // Act
            handler
                .error(RequestErrorCode::InternalError, "rejected".to_string())
                .await
                .unwrap();
            let result = request.await.unwrap();

            // Assert
            assert!(result.is_err());
            assert!(!has_pending_fetch(&client, handler.request_id));
        }
    }

    #[tokio::test]
    async fn abandoned_fetch_releases_its_pending_state() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-fetch-abandoned", version).await;
            let (request, handler) = start_fetch(&client, &server, TRACK).await;

            // Act
            request.abort();
            let _ = request.await;

            // Assert
            assert!(!has_pending_fetch(&client, handler.request_id));
        }
    }

    #[tokio::test]
    async fn repeated_fetches_on_one_session_each_end_and_release_their_state() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-fetch-repeated", version).await;
            let with_objects = [
                fetch_object(location(0, 0), b"first"),
                fetch_object(location(0, 1), b"second"),
            ];
            let rounds: Vec<&[Object]> = (0..REPEATED_FETCHES)
                .map(|round| {
                    if round % 2 == 0 {
                        &with_objects[..]
                    } else {
                        &[]
                    }
                })
                .collect();

            // Act
            let mut fetched = Vec::new();
            for (round, objects) in rounds.iter().enumerate() {
                let completed = tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    complete_fetch(&client, &server, objects),
                )
                .await
                .unwrap_or_else(|_| panic!("FETCH round {round} did not complete"));
                fetched.push(completed);
            }

            // Assert
            for (round, ((_, received), sent)) in fetched.iter().zip(&rounds).enumerate() {
                assert_eq!(received.as_slice(), *sent, "round {round}");
            }
            for (handle, _) in &fetched {
                assert!(!has_pending_fetch(&client, handle.request_id));
            }
        }
    }

    #[tokio::test]
    async fn fetch_ok_after_the_caller_stopped_waiting_cancels_the_fetch_and_later_fetches_succeed()
    {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-fetch-late-ok", version).await;
            let (request, handler) = start_fetch(&client, &server, TRACK).await;
            request.abort();
            let _ = request.await;
            let later_objects = [fetch_object(START, b"later")];

            // Act
            handler.ok(false, END).await.unwrap();
            let sender = server
                .publisher()
                .create_fetch_stream(handler.request_id)
                .await
                .unwrap();
            let cancel = within(receive_fetch_cancel(&server)).await;
            let stopped = within(send_until_stopped(&sender)).await;
            let (_, later) = within(complete_fetch(&client, &server, &later_objects)).await;

            // Assert
            assert_eq!(cancel.request_id(), handler.request_id);
            assert!(failed_for_the_cancel(version, &stopped), "{stopped:#}");
            assert!(!has_pending_fetch(&client, handler.request_id));
            assert_eq!(later, later_objects);
        }
    }

    #[tokio::test]
    async fn fetches_answered_in_reverse_order_each_get_their_own_response_and_objects() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-fetch-reverse-order", version).await;
            let tracks = ["track-0", "track-1", "track-2"];
            let mut requests = Vec::new();
            for track in tracks {
                requests.push(start_fetch(&client, &server, track).await);
            }
            let end_of = |index: usize| location(index as u64 + 1, 0);
            let object_of =
                |index: usize| fetch_object(location(index as u64, 0), tracks[index].as_bytes());

            // Act
            for (index, (_, handler)) in requests.iter().enumerate().rev() {
                within(serve_fetch(
                    &server,
                    handler,
                    end_of(index),
                    &[object_of(index)],
                ))
                .await;
            }
            let mut fetched = Vec::new();
            for (request, handler) in requests {
                fetched.push((
                    handler.request_id,
                    within(receive_fetch(&client, request)).await,
                ));
            }

            // Assert
            for (index, (request_id, (handle, objects))) in fetched.into_iter().enumerate() {
                assert_eq!(handle.request_id, request_id, "{}", tracks[index]);
                assert_eq!(handle.end_location, end_of(index), "{}", tracks[index]);
                assert_eq!(objects, [object_of(index)], "{}", tracks[index]);
            }
        }
    }

    #[tokio::test]
    async fn cancelling_one_fetch_leaves_the_other_fetches_on_the_session_running() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-fetch-cancel-one", version).await;
            let firsts = [b"a0", b"b0", b"c0"].map(|payload| fetch_object(location(0, 0), payload));
            let seconds = [b"a1", b"c1"].map(|payload| fetch_object(location(0, 1), payload));
            let mut kept_a = open_fetch(&client, &server, "track-a", &firsts[0]).await;
            let cancelled = open_fetch(&client, &server, "track-b", &firsts[1]).await;
            let mut kept_c = open_fetch(&client, &server, "track-c", &firsts[2]).await;

            // Act
            client
                .subscriber()
                .fetch_cancel(&cancelled.handle)
                .await
                .unwrap();
            drop(cancelled.receiver);
            let cancel = within(receive_fetch_cancel(&server)).await;
            let stopped = within(send_until_stopped(&cancelled.sender)).await;
            for (kept, second) in [(&kept_a, &seconds[0]), (&kept_c, &seconds[1])] {
                kept.sender.send_object(second).await.unwrap();
                kept.sender.close().await.unwrap();
            }
            let received_a = within(read_fetch_objects(&mut kept_a.receiver)).await;
            let received_c = within(read_fetch_objects(&mut kept_c.receiver)).await;

            // Assert
            assert_eq!(cancel.request_id(), cancelled.handler.request_id);
            assert!(failed_for_the_cancel(version, &stopped), "{stopped:#}");
            assert_eq!(received_a, [firsts[0].clone(), seconds[0].clone()]);
            assert_eq!(received_c, [firsts[2].clone(), seconds[1].clone()]);
        }
    }

    #[tokio::test]
    async fn fetch_fails_as_soon_as_the_peer_disconnects_without_answering() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-fetch-disconnect-response", version).await;
            let (request, _handler) = start_fetch(&client, &server, TRACK).await;

            // Act
            server.close_with_error(TerminationErrorCode::NoError, "closing");
            let fetched = tokio::time::timeout(DISCONNECT_TIMEOUT, request).await;

            // Assert
            let fetched = fetched
                .expect("the FETCH wait ends once the peer disconnects")
                .unwrap();
            assert!(
                matches!(fetched, Err(RequestFailure::SessionClosed(_))),
                "{fetched:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_request_failing_on_the_peers_close_reports_its_code_and_reason() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-fetch-close-reason", version).await;
            let (request, _handler) = start_fetch(&client, &server, TRACK).await;

            // Act
            server.close_with_error(TerminationErrorCode::GoawayTimeout, "bye");
            let fetched = within(request).await.unwrap();

            // Assert: GOAWAY_TIMEOUT is 0x10 (16) in both drafts
            let Err(failure) = fetched else {
                panic!("{version:?}: the FETCH succeeded");
            };
            assert_eq!(
                failure.to_string(),
                "the session closed before the response arrived: bye (code 16)",
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_stream_fails_instead_of_ending_when_the_peer_disconnects_mid_stream() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-fetch-disconnect-mid-stream", version).await;
            let mut open =
                open_fetch(&client, &server, TRACK, &fetch_object(START, b"first")).await;
            let Fetch::Object(_) = within(open.receiver.receive()).await.unwrap() else {
                panic!("expected the first object of the FETCH");
            };

            // Act
            server.close_with_error(TerminationErrorCode::NoError, "closing");
            let received = tokio::time::timeout(DISCONNECT_TIMEOUT, open.receiver.receive()).await;

            // Assert
            let received = received.expect("the receive wait ends once the peer disconnects");
            assert!(received.is_err(), "{received:?}");
        }
    }

    async fn start_subscribe(
        client: &Session,
        server: &Session,
        track_name: &str,
    ) -> (
        JoinHandle<Result<Subscription, RequestFailure>>,
        SubscribeHandler,
    ) {
        start_subscribe_with(client, server, track_name, SubscribeOption::default()).await
    }

    async fn start_subscribe_with(
        client: &Session,
        server: &Session,
        track_name: &str,
        option: SubscribeOption,
    ) -> (
        JoinHandle<Result<Subscription, RequestFailure>>,
        SubscribeHandler,
    ) {
        let mut subscriber = client.subscriber();
        let track_name = track_name.to_string();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(track_name),
                    option,
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE from the client");
        };
        (request, handler)
    }

    async fn receive_subscribe_objects(
        client: &Session,
        subscription: &Subscription,
    ) -> (u64, Vec<Object>) {
        let mut receiver = first_subgroup_stream(client, subscription).await;
        let objects = read_subgroup_objects(&mut receiver).await;
        (receiver.track_alias, objects)
    }

    #[tokio::test]
    async fn subscribe_ok_after_cancellation_unsubscribes_and_later_subscribe_delivers() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-subscribe-late-ok", version).await;
            let (request, handler) = start_subscribe(&client, &server, "cancelled").await;
            let mut object = object_with_extensions();
            object.payload = Bytes::from_static(b"later subscription");

            // Act
            request.abort();
            let cancelled = request.await.unwrap_err();
            let unsubscribe = within(async {
                handler
                    .ok(Duration::ZERO, ContentExists::False)
                    .await
                    .unwrap();
                let SessionEvent::Unsubscribe(unsubscribe) = next_event(&server).await else {
                    panic!("expected UNSUBSCRIBE after a late SUBSCRIBE_OK");
                };
                unsubscribe
            })
            .await;
            let (later_request, later_handler) = start_subscribe(&client, &server, "later").await;
            let (later, received_alias, objects) = within(async {
                let alias = later_handler
                    .ok(Duration::ZERO, ContentExists::False)
                    .await
                    .unwrap();
                let later = later_request.await.unwrap().unwrap();
                send_subgroup_object(&server, &later_handler.into_subscription(alias), &object)
                    .await;
                let (received_alias, objects) = receive_subscribe_objects(&client, &later).await;
                (later, received_alias, objects)
            })
            .await;

            // Assert
            assert!(cancelled.is_cancelled());
            assert_eq!(unsubscribe.subscribe_id(), handler.request_id());
            assert_ne!(later.request_id(), handler.request_id());
            assert_eq!(later.track_name(), "later");
            assert_eq!(received_alias, later.track_alias());
            assert_eq!(objects, [object]);
        }
    }

    #[tokio::test]
    async fn unsubscribing_one_track_leaves_the_other_delivering_on_the_same_session() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-unsubscribe-one", version).await;
            let (cancelled_request, cancelled_handler) =
                start_subscribe(&client, &server, "cancelled").await;
            let cancelled_alias =
                within(cancelled_handler.ok(Duration::ZERO, ContentExists::False))
                    .await
                    .unwrap();
            let cancelled = within(cancelled_request).await.unwrap().unwrap();
            let (kept_request, kept_handler) = start_subscribe(&client, &server, "kept").await;
            let kept_alias = within(kept_handler.ok(Duration::ZERO, ContentExists::False))
                .await
                .unwrap();
            let kept = within(kept_request).await.unwrap().unwrap();
            let mut before = object_with_extensions();
            before.payload = Bytes::from_static(b"before unsubscribe");
            within(send_subgroup_object(
                &server,
                &cancelled_handler.into_subscription(cancelled_alias),
                &before,
            ))
            .await;
            let (_, cancelled_before) =
                within(receive_subscribe_objects(&client, &cancelled)).await;
            within(send_subgroup_object(
                &server,
                &kept_handler.into_subscription(kept_alias),
                &before,
            ))
            .await;
            let mut kept_receiver = within(data_receiver(&client, &kept)).await;
            let mut first = within(next_subgroup(&mut kept_receiver)).await;
            let kept_before = within(read_subgroup_objects(&mut first)).await;
            let mut after = object_with_extensions();
            after.location.group_id += 1;
            after.payload = Bytes::from_static(b"after unsubscribe");

            // Act
            let (unsubscribe, received_alias, objects) = within(async {
                client.subscriber().unsubscribe(&cancelled).await.unwrap();
                let SessionEvent::Unsubscribe(unsubscribe) = next_event(&server).await else {
                    panic!("expected UNSUBSCRIBE from the client");
                };
                send_subgroup_object(&server, &kept_handler.into_subscription(kept_alias), &after)
                    .await;
                let mut next = next_subgroup(&mut kept_receiver).await;
                let received_alias = next.track_alias;
                let objects = read_subgroup_objects(&mut next).await;
                (unsubscribe, received_alias, objects)
            })
            .await;

            // Assert
            assert_eq!(cancelled_before, [before.clone()]);
            assert_eq!(kept_before, [before]);
            assert_eq!(unsubscribe.subscribe_id(), cancelled_handler.request_id());
            assert_ne!(unsubscribe.subscribe_id(), kept.request_id());
            assert_eq!(received_alias, kept_alias);
            assert_eq!(objects, [after]);
        }
    }

    #[tokio::test]
    async fn subscribes_answered_in_reverse_order_receive_their_own_metadata_alias_and_objects() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-subscribe-reverse-order", version).await;
            let tracks = ["track-0", "track-1", "track-2"];
            let mut requests = Vec::new();
            for track in tracks {
                requests.push(start_subscribe(&client, &server, track).await);
            }
            let objects = tracks.map(|track| {
                let mut object = object_with_extensions();
                object.payload = Bytes::copy_from_slice(track.as_bytes());
                object
            });
            let content_of = |index: usize| ContentExists::True {
                location: location(index as u64 + 1, 0),
            };
            let mut aliases = vec![0; tracks.len()];

            // Act
            let received = within(async {
                for (index, (_, handler)) in requests.iter_mut().enumerate().rev() {
                    handler
                        .track_properties
                        .set_max_cache_duration(Some(1000 + index as u64));
                    aliases[index] = handler
                        .ok(Duration::from_millis(10 + index as u64), content_of(index))
                        .await
                        .unwrap();
                }
                let mut received = Vec::new();
                for (index, (request, handler)) in requests.into_iter().enumerate() {
                    let subscription = request.await.unwrap().unwrap();
                    send_subgroup_object(
                        &server,
                        &handler.into_subscription(aliases[index]),
                        &objects[index],
                    )
                    .await;
                    let (received_alias, objects) =
                        receive_subscribe_objects(&client, &subscription).await;
                    received.push((handler.request_id(), subscription, received_alias, objects));
                }
                received
            })
            .await;

            // Assert
            for (index, (request_id, subscription, received_alias, received_objects)) in
                received.into_iter().enumerate()
            {
                assert_eq!(subscription.request_id(), request_id, "{}", tracks[index]);
                assert_eq!(
                    subscription.track_namespace(),
                    &TrackNamespace::from(["ns"])
                );
                assert_eq!(subscription.track_name(), tracks[index]);
                assert_eq!(subscription.track_alias(), aliases[index]);
                assert_eq!(received_alias, aliases[index]);
                assert_eq!(
                    subscription.expires(),
                    Some(Duration::from_millis(10 + index as u64))
                );
                assert_eq!(subscription.content_exists(), content_of(index));
                assert_eq!(
                    subscription.track_properties().max_cache_duration(),
                    Some(1000 + index as u64)
                );
                assert_eq!(received_objects, [objects[index].clone()]);
            }
            assert_ne!(aliases[0], aliases[1]);
            assert_ne!(aliases[1], aliases[2]);
            assert_ne!(aliases[0], aliases[2]);
        }
    }

    async fn subscribe_after_group_3(
        client: &Session,
        server: &Session,
    ) -> (Subscription, SubscribeHandler) {
        let (request, handler) = start_subscribe(client, server, "track").await;
        let largest = Location {
            group_id: 3,
            object_id: 1,
        };
        handler
            .ok(Duration::ZERO, ContentExists::True { location: largest })
            .await
            .unwrap();
        (request.await.unwrap().unwrap(), handler)
    }

    async fn receive_subscribe_update(server: &Session) -> SubscribeUpdateHandler {
        let SessionEvent::SubscribeUpdate(update) = next_event(server).await else {
            panic!("expected SUBSCRIBE_UPDATE from the client");
        };
        update
    }

    async fn subscribed(client: &Session, server: &Session) -> (Subscription, SubscribeHandler) {
        let (request, handler) = start_subscribe(client, server, "track").await;
        let largest = location(3, 1);
        handler
            .ok(Duration::ZERO, ContentExists::True { location: largest })
            .await
            .unwrap();
        (request.await.unwrap().unwrap(), handler)
    }

    fn failed_for_the_cancel(version: Version, error: &anyhow::Error) -> bool {
        match version {
            Version::Draft14 => TransportSendError::is_stopped_by_peer(error),
            Version::Draft18 => error.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<TransportSendError>(),
                    Some(TransportSendError::ClosedStream)
                )
            }),
        }
    }

    #[tokio::test]
    async fn a_relative_joining_fetch_names_its_subscription_and_delivers_the_joined_objects() {
        for version in DRAFTS {
            // Arrange: the subscription's Largest is {3, 1}
            let (client, server) = connected_sessions("subscriber-relative-joining", version).await;
            let (subscription, subscribe_handler) = subscribed(&client, &server).await;
            let joined = [
                fetch_object(location(2, 0), b"joined-2"),
                fetch_object(location(3, 0), b"joined-3"),
            ];

            // Act
            let mut subscriber = client.subscriber();
            let (handle, fetch_params) = within(async {
                tokio::join!(
                    subscriber.fetch_relative_joining(&subscription, 1, FetchOption::default()),
                    async {
                        let SessionEvent::Fetch(handler) = next_event(&server).await else {
                            panic!("expected FETCH from the client");
                        };
                        serve_fetch(&server, &handler, location(3, 2), &joined).await;
                        handler.fetch.fetch_params.clone()
                    }
                )
            })
            .await;
            let mut receiver = subscriber
                .accept_fetch_receiver(&handle.unwrap())
                .await
                .unwrap();
            let fetched = within(read_fetch_objects(&mut receiver)).await;

            // Assert
            assert_eq!(
                fetch_params,
                FetchParams::RelativeJoining {
                    joining_request_id: subscribe_handler.request_id(),
                    joining_start: 1,
                }
            );
            assert_eq!(fetched, joined);
        }
    }

    /// The filter an update that leaves the range as it is carries: draft-14
    /// always states the range, draft-18 leaves it out.
    fn restated(version: Version, filter: FilterType) -> Option<FilterType> {
        (version == Version::Draft14).then_some(filter)
    }

    #[tokio::test]
    async fn update_forward_repeats_the_subscription_fields_with_the_new_forward_flag() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-update-forward", version).await;
            let (subscription, handler) = subscribed(&client, &server).await;

            // Act
            let subscriber = client.subscriber();
            let update =
                sent_update(subscriber.update_forward(&subscription, false), &server).await;

            // Assert
            assert_eq!(update.subscription_request_id(), handler.request_id());
            assert!(!update.forward());
            assert_eq!(
                update.filter(),
                restated(
                    version,
                    FilterType::AbsoluteStart {
                        location: location(3, 2)
                    }
                ),
                "{version:?}"
            );
            assert_eq!(update.subscriber_priority(), 128);
        }
    }

    #[tokio::test]
    async fn update_forward_of_a_subscription_after_the_last_location_leaves_its_range() {
        // Arrange: only a draft-18 Largest reaches the last Location
        let (client, server) =
            connected_sessions("subscriber-update-empty", Version::Draft18).await;
        let (request, handler) = start_subscribe(&client, &server, "track").await;
        handler
            .ok(
                Duration::ZERO,
                ContentExists::True {
                    location: Location::MAX,
                },
            )
            .await
            .unwrap();
        let subscription = request.await.unwrap().unwrap();

        // Act
        let subscriber = client.subscriber();
        let update = sent_update(subscriber.update_forward(&subscription, false), &server).await;

        // Assert
        assert_eq!(update.filter(), None);
    }

    #[tokio::test]
    async fn update_priority_repeats_the_subscription_fields_with_the_new_priority() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-update-priority", version).await;
            let (subscription, handler) = subscribed(&client, &server).await;

            // Act
            let subscriber = client.subscriber();
            let update = sent_update(subscriber.update_priority(&subscription, 7), &server).await;

            // Assert
            assert_eq!(update.subscription_request_id(), handler.request_id());
            assert_eq!(update.subscriber_priority(), 7);
            assert!(update.forward());
            assert_eq!(
                update.filter(),
                restated(
                    version,
                    FilterType::AbsoluteStart {
                        location: location(3, 2)
                    }
                ),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn update_forward_after_update_priority_repeats_that_priority() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("subscriber-update-forward-after-priority").await;
        let (subscription, _handler) = subscribe_after_group_3(&client, &server).await;
        client
            .subscriber()
            .update_priority(&subscription, 7)
            .await
            .unwrap();
        receive_subscribe_update(&server).await;

        // Act
        client
            .subscriber()
            .update_forward(&subscription, false)
            .await
            .unwrap();

        // Assert: repeating the SUBSCRIBE's priority would undo the update
        let update = receive_subscribe_update(&server).await;
        assert!(!update.forward());
        assert_eq!(update.subscriber_priority(), 7);
    }

    #[tokio::test]
    async fn a_draft18_update_returns_once_the_peer_answered_it() {
        // Arrange
        let (client, server) =
            connected_sessions("subscriber-update-answered", Version::Draft18).await;
        let (subscription, _handler) = subscribed(&client, &server).await;
        let subscriber = client.subscriber();
        let mut update = Box::pin(subscriber.update_forward(&subscription, false));
        let SessionEvent::SubscribeUpdate(handler) =
            send_without_waiting(&mut update, &server).await
        else {
            panic!("expected SUBSCRIBE_UPDATE from the client");
        };
        let before_the_answer = (&mut update).now_or_never();

        // Act
        handler.ok(None);
        let updated = within(update).await;

        // Assert: §10.9, the REQUEST_OK tells the subscriber the update is in effect
        assert!(before_the_answer.is_none());
        assert!(updated.is_ok());
    }

    #[tokio::test]
    async fn a_draft18_update_fails_when_the_subscription_ends_before_its_answer() {
        // Arrange
        let (client, server) =
            connected_sessions("subscriber-update-ended", Version::Draft18).await;
        let (request, handler) = start_subscribe(&client, &server, "track").await;
        let track_alias = handler
            .ok(Duration::ZERO, ContentExists::False)
            .await
            .unwrap();
        let subscription = request.await.unwrap().unwrap();
        let served = handler.into_subscription(track_alias);
        let subscriber = client.subscriber();
        let mut update = Box::pin(subscriber.update_forward(&subscription, false));
        let SessionEvent::SubscribeUpdate(_unanswered) =
            send_without_waiting(&mut update, &server).await
        else {
            panic!("expected SUBSCRIBE_UPDATE from the client");
        };

        // Act
        server
            .publisher()
            .publish_done(&served, PublishDoneCode::TrackEnded, 0, String::new())
            .await
            .unwrap();
        let updated = within(update).await;

        // Assert: §10.9 the update was neither answered nor applied
        assert!(updated.is_err());
    }

    #[tokio::test]
    async fn send_forward_update_returns_before_the_peer_answers() {
        // Arrange
        let (client, server) =
            connected_sessions("subscriber-forward-unanswered", Version::Draft18).await;
        let (subscription, _handler) = subscribed(&client, &server).await;

        // Act
        let _unanswered = within(
            client
                .subscriber()
                .send_forward_update(&subscription, false),
        )
        .await
        .unwrap();

        // Assert: the update was written although nobody answered it
        assert!(!receive_subscribe_update(&server).await.forward());
    }

    #[tokio::test]
    async fn the_answer_of_a_forward_update_tells_the_largest_object_only_on_draft18() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-forward-largest", version).await;
            let (subscription, _handler) = subscribed(&client, &server).await;
            let answered = within(client.subscriber().send_forward_update(&subscription, true))
                .await
                .unwrap();

            // Act
            receive_subscribe_update(&server)
                .await
                .ok(Some(location(3, 1)));
            let told = within(answered).await.unwrap();

            // Assert: a draft-14 update has no answer
            assert_eq!(
                told,
                (version == Version::Draft18).then_some(location(3, 1))
            );
        }
    }

    #[tokio::test]
    async fn accepting_an_update_tells_the_subscriber_the_largest_object_only_on_draft18() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-update-largest", version).await;
            let (subscription, _handler) = subscribed(&client, &server).await;
            let subscriber = client.subscriber();
            let update = sent_update(subscriber.update_forward(&subscription, true), &server).await;

            // Act
            let told = update.ok(Some(location(3, 1)));

            // Assert: draft-18 §10.2.11 REQUEST_OK; draft-14 SUBSCRIBE_UPDATE has no answer
            assert_eq!(
                told,
                crate::subscribe::UpdateAnswer::Accepted {
                    largest_told: version == Version::Draft18
                },
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn end_before_group_zero_unsubscribes() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-end-before-group-zero", version).await;
            let (subscription, handler) = subscribed(&client, &server).await;

            // Act
            within(client.subscriber().end_before_group(&subscription, 0))
                .await
                .unwrap();

            // Assert: End Group 0 would mean open-ended, and no group is before 0
            let event = next_event(&server).await;
            let SessionEvent::Unsubscribe(unsubscribe) = event else {
                panic!("{version:?}: expected UNSUBSCRIBE, got {event:?}");
            };
            assert_eq!(unsubscribe.subscribe_id(), handler.request_id());
        }
    }

    #[tokio::test]
    async fn end_before_group_sends_the_group_as_end_group_plus_one() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-end-before-group", version).await;
            let (subscription, handler) = subscribed(&client, &server).await;

            // Act
            let subscriber = client.subscriber();
            let update = sent_update(subscriber.end_before_group(&subscription, 7), &server).await;

            // Assert: groups up to 6 stay in the range, which the field encodes as 6 + 1
            assert_eq!(update.subscription_request_id(), handler.request_id());
            assert!(update.forward());
            assert_eq!(
                update.filter(),
                Some(FilterType::AbsoluteRange {
                    location: Location {
                        group_id: 3,
                        object_id: 2
                    },
                    end_group: 6,
                })
            );
        }
    }

    #[tokio::test]
    async fn end_before_group_retried_after_a_dropped_call_still_states_the_end() {
        for version in DRAFTS {
            // Arrange: the first call records the end, waits for a Request ID
            // and is dropped before it writes
            let (client, server) =
                connected_sessions("subscriber-end-before-group-retried", version).await;
            let (subscription, _handler) = subscribed(&client, &server).await;
            let connection = client.context().connection();
            let reservation = connection.reserve_request_id().await.unwrap();
            let subscriber = client.subscriber();
            assert!(
                subscriber
                    .end_before_group(&subscription, 7)
                    .now_or_never()
                    .is_none()
            );
            drop(reservation);

            // Act
            let update = sent_update(subscriber.end_before_group(&subscription, 7), &server).await;

            // Assert
            assert_eq!(
                update.filter(),
                Some(FilterType::AbsoluteRange {
                    location: location(3, 2),
                    end_group: 6,
                }),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn end_before_group_repeats_the_forward_state_of_the_subscribe() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscriber-end-before-group-forward", version).await;
            let option = SubscribeOption {
                forward: false,
                ..SubscribeOption::default()
            };
            let (request, handler) = start_subscribe_with(&client, &server, "track", option).await;
            handler
                .ok(Duration::ZERO, ContentExists::False)
                .await
                .unwrap();
            let subscription = request.await.unwrap().unwrap();

            // Act
            let subscriber = client.subscriber();
            let update = sent_update(subscriber.end_before_group(&subscription, 7), &server).await;

            // Assert: Forward 1 would start the delivery the SUBSCRIBE held back
            assert!(!update.forward());
        }
    }

    #[tokio::test]
    async fn end_before_group_after_update_forward_repeats_that_forward_state() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("subscriber-end-after-update-forward").await;
        let (subscription, _handler) = subscribe_after_group_3(&client, &server).await;
        client
            .subscriber()
            .update_forward(&subscription, false)
            .await
            .unwrap();
        receive_subscribe_update(&server).await;

        // Act
        client
            .subscriber()
            .end_before_group(&subscription, 7)
            .await
            .unwrap();

        // Assert
        assert!(!receive_subscribe_update(&server).await.forward());
    }

    #[tokio::test]
    async fn update_forward_after_end_before_group_repeats_that_end_group() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("subscriber-update-forward-after-end").await;
        let (subscription, _handler) = subscribe_after_group_3(&client, &server).await;
        client
            .subscriber()
            .end_before_group(&subscription.clone(), 7)
            .await
            .unwrap();
        receive_subscribe_update(&server).await;

        // Act
        client
            .subscriber()
            .update_forward(&subscription, false)
            .await
            .unwrap();

        // Assert: an End Group of 0 would widen the range back to open-ended
        let update = receive_subscribe_update(&server).await;
        assert!(!update.forward());
        assert_eq!(
            update.filter(),
            Some(FilterType::AbsoluteRange {
                location: Location {
                    group_id: 3,
                    object_id: 2
                },
                end_group: 6,
            })
        );
    }

    #[tokio::test]
    async fn concurrent_updates_do_not_widen_the_end_group() {
        for version in DRAFTS {
            // Arrange: each update stops after computing its option and before recording it
            let (client, server) =
                connected_sessions("subscriber-concurrent-update", version).await;
            let (subscription, _handler) = subscribe_after_group_3(&client, &server).await;
            client.context().update_steps.hold();
            let narrow_subscription = subscription.clone();
            let forward_subscription = subscription.clone();
            let narrow_subscriber = client.subscriber();
            let forward_subscriber = client.subscriber();
            let narrow = tokio::spawn(async move {
                narrow_subscriber
                    .end_before_group(&narrow_subscription, 5)
                    .await
                    .unwrap();
            });
            let forward = tokio::spawn(async move {
                forward_subscriber
                    .update_forward(&forward_subscription, false)
                    .await
                    .unwrap();
            });

            // Act: release the waiting updates, the narrower End Group first
            let mut seen = Vec::new();
            let mut pending = Vec::new();
            while seen.len() < 2 {
                if pending.is_empty() {
                    pending = recorded_updates(&client).await;
                    pending.sort_by_key(|(_, update)| update.end_group_plus_one == 0);
                }
                let (task, _) = pending.remove(0);
                client.context().update_steps.release(task);
                let update = receive_subscribe_update(&server).await;
                // Draft-18 tasks wait for REQUEST_OK; draft-14 has no answer.
                update.ok(None);
                seen.push(update);
            }
            within(narrow).await.unwrap();
            within(forward).await.unwrap();

            // Assert: draft-14 §9.10 End Group MUST NOT increase, and the peer's last update is last_update
            let stated: Vec<_> = seen.iter().filter_map(|update| update.filter()).collect();
            let mut previous = None;
            for filter in &stated {
                let end_group_plus_one = end_group_plus_one_of(*filter);
                if let Some(previous) = previous {
                    assert!(
                        !end_group_widens(previous, end_group_plus_one),
                        "End Group increased from {previous} to {end_group_plus_one}: {seen:?} ({version:?})"
                    );
                }
                previous = Some(end_group_plus_one);
            }
            let recorded = subscription
                .last_update()
                .try_lock()
                .expect("the update lock is free once both sends finished");
            let recorded = recorded.expect("an update was recorded");
            let last = seen.last().expect("both updates were sent");
            assert_eq!(last.forward(), recorded.forward, "{version:?}");
            assert_eq!(
                last.subscriber_priority(),
                recorded.subscriber_priority,
                "{version:?}"
            );
            assert_eq!(
                stated.last().copied(),
                Some(FilterType::absolute(
                    recorded.start_location,
                    recorded.end_group_plus_one
                )),
                "{recorded:?} ({version:?})"
            );
        }
    }

    async fn recorded_updates(client: &Session) -> Vec<(tokio::task::Id, UpdateOption)> {
        // A later update of this subscription waits on the update lock, so the
        // count stops growing once whoever reached the step is held.
        within(async {
            let mut held = Vec::new();
            loop {
                tokio::task::yield_now().await;
                let next: Vec<_> = client
                    .context()
                    .update_steps
                    .held()
                    .into_iter()
                    .filter_map(|(task, step)| match (task, step) {
                        (Some(task), UpdateStep::Computed(option)) => Some((task, option)),
                        _ => None,
                    })
                    .collect();
                if !next.is_empty() && next.len() == held.len() {
                    break;
                }
                held = next;
            }
            held
        })
        .await
    }

    fn end_group_plus_one_of(filter: FilterType) -> u64 {
        match filter {
            FilterType::AbsoluteRange { end_group, .. } => end_group + 1,
            FilterType::AbsoluteStart { .. } => 0,
            FilterType::LargestObject | FilterType::NextGroupStart => {
                panic!("a SUBSCRIBE_UPDATE states an absolute range")
            }
        }
    }

    fn end_group_widens(previous: u64, next: u64) -> bool {
        match (previous, next) {
            (0, _) => false,
            (_, 0) => true,
            (previous, next) => next > previous,
        }
    }

    #[tokio::test]
    async fn fetch_dropped_after_its_fetch_ok_arrived_cancels_the_fetch() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("subscriber-fetch-drop-after-ok").await;
        let mut subscriber = client.subscriber();
        let mut request = Box::pin(subscriber.fetch(
            TrackNamespace::from(["ns"]),
            TrackName::from(TRACK),
            START,
            END,
            FetchOption::default(),
        ));
        let SessionEvent::Fetch(handler) = send_without_waiting(&mut request, &server).await else {
            panic!("expected FETCH from the client");
        };
        handler.ok(false, END).await.unwrap();
        wait_for_control_delivery(&server, &client).await;

        // Act
        drop(request);
        let cancel = within(receive_fetch_cancel(&server)).await;

        // Assert
        assert_eq!(cancel.request_id(), handler.request_id);
    }

    #[tokio::test]
    async fn an_unsubscribed_subscription_sends_no_further_message() {
        for version in DRAFTS {
            // Arrange
            let track = subscribed_track("subscriber-after-unsubscribe", version).await;
            let subscriber = track.client.subscriber();
            subscriber.unsubscribe(&track.subscription).await.unwrap();
            let SessionEvent::Unsubscribe(_) = next_event(&track.server).await else {
                panic!("expected UNSUBSCRIBE");
            };

            // Act
            let updated = subscriber.end_before_group(&track.subscription, 1).await;
            let unsubscribed = subscriber.unsubscribe(&track.subscription).await;

            // Assert: the next message the publisher gets is the marker
            assert!(updated.is_ok(), "{version:?}: {updated:?}");
            assert!(unsubscribed.is_ok(), "{version:?}: {unsubscribed:?}");
            wait_for_control_delivery(&track.client, &track.server).await;
        }
    }

    #[tokio::test]
    async fn unsubscribe_after_the_session_ended_succeeds() {
        for version in DRAFTS {
            // Arrange
            let track = subscribed_track("subscriber-unsubscribe-after-disconnect", version).await;
            track
                .server
                .close_with_error(TerminationErrorCode::NoError, "closing");
            receive_disconnected(&track.client).await.unwrap();

            // Act
            let unsubscribed = track
                .client
                .subscriber()
                .unsubscribe(&track.subscription)
                .await;

            // Assert
            assert!(unsubscribed.is_ok(), "{version:?}: {unsubscribed:?}");
        }
    }

    #[tokio::test]
    async fn subscribe_dropped_after_its_subscribe_ok_arrived_unsubscribes() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("subscriber-drop-after-ok").await;
        let session = client.subscriber().session;
        let mut subscriber = client.subscriber();
        let mut request = Box::pin(subscriber.subscribe(
            TrackNamespace::from(["ns"]),
            TrackName::from(TRACK),
            SubscribeOption::default(),
        ));
        let SessionEvent::Subscribe(handler) = send_without_waiting(&mut request, &server).await
        else {
            panic!("expected SUBSCRIBE from the client");
        };
        handler
            .ok(Duration::ZERO, ContentExists::False)
            .await
            .unwrap();
        wait_for_draft14_response(&session, handler.request_id()).await;

        // Act
        drop(request);
        let event = next_event(&server).await;

        // Assert
        let SessionEvent::Unsubscribe(unsubscribe) = event else {
            panic!("expected UNSUBSCRIBE, got {event:?}");
        };
        assert_eq!(unsubscribe.subscribe_id(), handler.request_id());
    }

    #[tokio::test]
    async fn subscribe_dropped_while_registering_its_receiver_unsubscribes() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("subscriber-drop-registering").await;
        let session = client.subscriber().session;
        let mut subscriber = client.subscriber();
        let mut request = Box::pin(subscriber.subscribe(
            TrackNamespace::from(["ns"]),
            TrackName::from(TRACK),
            SubscribeOption::default(),
        ));
        let SessionEvent::Subscribe(handler) = send_without_waiting(&mut request, &server).await
        else {
            panic!("expected SUBSCRIBE from the client");
        };
        let track_alias = handler
            .ok(Duration::ZERO, ContentExists::False)
            .await
            .unwrap();
        wait_for_draft14_response(&session, handler.request_id()).await;
        let receiver_map = session.receiver_map.lock().await;
        assert!(request.as_mut().now_or_never().is_none());

        // Act
        drop(request);
        drop(receiver_map);
        let event = next_event(&server).await;
        let notification = notify_datagram(&session, track_alias).await;

        // Assert: the receiver installed before the drop no longer takes objects
        let SessionEvent::Unsubscribe(unsubscribe) = event else {
            panic!("expected UNSUBSCRIBE, got {event:?}");
        };
        assert_eq!(unsubscribe.subscribe_id(), handler.request_id());
        assert!(
            matches!(notification, IncomingObjectNotification::Discarded),
            "{notification:?}"
        );
    }

    #[tokio::test]
    async fn subscribe_fails_as_soon_as_the_peer_disconnects_without_answering() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscriber-peer-disconnects", version).await;
            let mut subscriber = client.subscriber();
            let request = tokio::spawn(async move {
                subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        TrackName::from("track"),
                        SubscribeOption::default(),
                    )
                    .await
            });
            let SessionEvent::Subscribe(_) = next_event(&server).await else {
                panic!("expected SUBSCRIBE from the client");
            };

            // Act
            drop(server);
            let subscribed = tokio::time::timeout(DISCONNECT_TIMEOUT, request).await;

            // Assert
            assert!(subscribed.unwrap().unwrap().is_err());
        }
    }

    async fn receives_no_event(server: &Session) -> bool {
        tokio::time::timeout(Duration::from_millis(100), server.receive_event())
            .await
            .is_err()
    }

    #[tokio::test]
    async fn subscribe_sends_its_delivery_timeout() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-delivery-timeout", "moqt").await;
        let mut subscriber = client.subscriber();
        let option = SubscribeOption {
            delivery_timeout: Some(Duration::from_millis(2_000)),
            ..SubscribeOption::default()
        };

        // Act
        let request = tokio::spawn(async move {
            subscriber
                .subscribe(TrackNamespace::from(["ns"]), TrackName::from(TRACK), option)
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Assert
        assert_eq!(handler.delivery_timeout, Some(Duration::from_millis(2_000)));
        request.abort();
    }

    #[tokio::test]
    async fn time_values_arrive_as_sent_up_to_the_largest_wire_value() {
        let largest = Duration::from_millis(u64::MAX);
        let above_largest = Duration::from_secs(u64::MAX / 1000 + 1);
        for (time, arrives) in [
            (Duration::ZERO, Duration::ZERO),
            (largest, largest),
            (above_largest, largest),
        ] {
            // Arrange
            let (client, server) =
                spawn_connected_draft18_sessions("subscriber-time-limits", "moqt").await;
            let mut subscriber = client.subscriber();
            let option = SubscribeOption {
                delivery_timeout: Some(time),
                rendezvous_timeout: Some(time),
                ..SubscribeOption::default()
            };

            // Act
            let request = tokio::spawn(async move {
                subscriber
                    .subscribe(TrackNamespace::from(["ns"]), TrackName::from(TRACK), option)
                    .await
            });
            let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                panic!("expected SUBSCRIBE from the client");
            };
            handler.ok(time, ContentExists::False).await.unwrap();
            let subscription = within(request).await.unwrap().unwrap();

            // Assert
            assert_eq!(handler.delivery_timeout, Some(arrives));
            assert_eq!(handler.rendezvous_timeout(), Some(arrives));
            assert_eq!(subscription.expires(), Some(arrives));
        }
    }

    #[tokio::test]
    async fn subscribe_current_group_sends_its_priority_delivery_timeout_and_group_order() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-current-group-options", "moqt").await;
        let mut subscriber = client.subscriber();

        // Act
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_current_group(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(TRACK),
                    SubscribeOption {
                        subscriber_priority: SUBSCRIBER_PRIORITY,
                        delivery_timeout: Some(Duration::from_millis(2_000)),
                        group_order: GroupOrder::Descending,
                        ..SubscribeOption::default()
                    },
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Assert
        assert_eq!(
            (
                handler.subscriber_priority,
                handler.delivery_timeout,
                handler.group_order
            ),
            (
                SUBSCRIBER_PRIORITY,
                Some(Duration::from_millis(2_000)),
                GroupOrder::Descending
            )
        );
        request.abort();
    }

    #[tokio::test]
    async fn subscribe_group_start_sends_its_delivery_timeout_and_group_order() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-timeout", "moqt").await;
        let mut subscriber = client.subscriber();

        // Act
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_group_start(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(TRACK),
                    NEW_GROUP_AFTER,
                    SubscribeOption {
                        delivery_timeout: Some(Duration::from_millis(2_000)),
                        group_order: GroupOrder::Descending,
                        ..SubscribeOption::default()
                    },
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Assert
        assert_eq!(handler.delivery_timeout, Some(Duration::from_millis(2_000)));
        assert_eq!(handler.group_order, GroupOrder::Descending);
        request.abort();
    }

    #[tokio::test]
    async fn subscribe_group_start_sends_its_subscriber_priority() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-priority", "moqt").await;

        // Act
        let (_reader, served) =
            start_subscribe_group_start(&client, &server, largest(3, 1), true).await;

        // Assert
        assert_eq!(served.subscriber_priority(), SUBSCRIBER_PRIORITY);
    }

    #[tokio::test]
    async fn subscribe_group_start_fetches_a_group_that_began_recently() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-recent", "moqt").await;

        // Act
        let (mut reader, served) =
            start_subscribe_group_start(&client, &server, largest(3, 1), true).await;
        let event = next_event(&server).await;
        let SessionEvent::Fetch(fetch) = event else {
            panic!("expected the joining FETCH, got {event:?}");
        };
        serve_fetch(
            &server,
            &fetch,
            location(3, 2),
            &[
                fetch_object(location(3, 0), b"fetched-0"),
                fetch_object(location(3, 1), b"fetched-1"),
            ],
        )
        .await;
        send_subgroup_object(&server, &served, &fetch_object(location(3, 2), b"live")).await;
        let payloads = read_payloads(&mut reader, 3).await;

        // Assert
        assert_eq!(payloads, ["fetched-0", "fetched-1", "live"]);
    }

    #[tokio::test]
    async fn subscribe_group_start_fetches_an_old_group_of_a_track_without_dynamic_groups() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-static", "moqt").await;

        // Act
        let _subscribed =
            start_subscribe_group_start(&client, &server, largest(3, NEW_GROUP_AFTER), false).await;
        let event = next_event(&server).await;

        // Assert: §10.2.13 forbids NEW_GROUP_REQUEST without DYNAMIC_GROUPS
        assert!(matches!(event, SessionEvent::Fetch(_)), "{event:?}");
    }

    #[tokio::test]
    async fn subscribe_group_start_reads_a_track_without_content_without_a_fetch() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-empty", "moqt").await;

        // Act
        let (mut reader, served) =
            start_subscribe_group_start(&client, &server, ContentExists::False, true).await;
        let nothing_requested = receives_no_event(&server).await;
        send_subgroup_object(&server, &served, &fetch_object(location(3, 0), b"live")).await;
        let payloads = read_payloads(&mut reader, 1).await;

        // Assert
        assert!(nothing_requested);
        assert_eq!(payloads, ["live"]);
    }

    async fn next_request_update(server: &Session) -> SubscribeUpdateHandler {
        match next_event(server).await {
            SessionEvent::SubscribeUpdate(update) => update,
            event => panic!("expected REQUEST_UPDATE, got {event:?}"),
        }
    }

    #[tokio::test]
    async fn subscribe_group_start_asks_for_a_new_group_and_yields_from_it() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-new", "moqt").await;

        // Act
        let (mut reader, served) =
            start_subscribe_group_start(&client, &server, largest(3, NEW_GROUP_AFTER), true).await;
        let update = next_request_update(&server).await;
        send_subgroup_object(&server, &served, &fetch_object(location(3, 6), b"rest")).await;
        send_subgroup_object(&server, &served, &fetch_object(location(4, 0), b"new")).await;
        let payloads = read_payloads(&mut reader, 1).await;

        // Assert: the rest of group 3 cannot be decoded and is not yielded
        assert_eq!(update.new_group_request(), Some(4));
        assert_eq!(update.filter(), None);
        assert_eq!(payloads, ["new"]);
    }

    async fn reset_live_subgroup(count: u64) -> (Session, Session, Subscription, TrackReader) {
        let (client, server) = in_memory_draft18_sessions().await;
        let (mut reader, served) =
            start_subscribe_group_start(&client, &server, largest(3, NEW_GROUP_AFTER), true).await;
        next_request_update(&server).await;
        let mut stream = open_subgroup(&server.publisher().create_stream(&served), 3).await;
        for id in 6..6 + count {
            stream
                .sender
                .send_object(&fetch_object(location(3, id), b"rest"))
                .await
                .unwrap();
        }
        // Let the paused runtime drain the media before QMux discards unread bytes on reset.
        assert!(
            tokio::time::timeout(Duration::from_millis(1), reader.next_event())
                .await
                .is_err()
        );
        stream
            .sender
            .reset(DataStreamResetCode::Cancelled)
            .await
            .unwrap();

        (client, server, served, reader)
    }

    async fn refuse_joining_fetch(server: &Session) {
        let SessionEvent::Fetch(fetch) = next_event(server).await else {
            panic!("expected the joining FETCH");
        };
        fetch
            .error(RequestErrorCode::InternalError, "rejected".to_string())
            .await
            .unwrap();
    }

    proptest! {
        #[test]
        fn subscribe_group_start_keeps_or_discards_the_entire_subgroup(
            count in prop_oneof![1u64..8, 63u64..=65], fresh in any::<bool>()
        ) {
            // Arrange
            let runtime = Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(async {
                let (_client, server, served, mut reader) = reset_live_subgroup(count).await;

                // Act
                if fresh {
                    send_subgroup_object(&server, &served, &fetch_object(location(4, 0), b"new")).await;
                } else {
                    refuse_joining_fetch(&server).await;
                }

                // Assert
                if fresh {
                    let event = within(reader.next_event()).await.unwrap().unwrap();
                    assert!(matches!(event, TrackEvent::Object(object) if object.group_id == 4));
                } else {
                    for id in 6..6 + count {
                        let event = within(reader.next_event()).await.unwrap().unwrap();
                        assert!(matches!(event, TrackEvent::Object(object) if object.object_id == id));
                    }
                    let event = within(reader.next_event()).await.unwrap().unwrap();
                    assert!(matches!(event, TrackEvent::Reset { group_id: 3, .. }));
                }
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_group_start_replays_media_before_reset_after_failed_fetch() {
        // Arrange
        let (_client, server, _served, mut reader) = reset_live_subgroup(1).await;

        // Act
        refuse_joining_fetch(&server).await;
        let first = within(reader.next_event()).await.unwrap().unwrap();
        let second = within(reader.next_event()).await.unwrap().unwrap();

        // Assert
        assert!(
            matches!((&first, &second),
                (TrackEvent::Object(object), TrackEvent::Reset { group_id: 3, code: DataStreamResetCode::Cancelled })
                if object.group_id == 3 && object.object_id == 6 && object.payload == b"rest"[..]
            ),
            "{first:?}, {second:?}"
        );
    }

    #[tokio::test]
    async fn subscribe_group_start_fetches_the_current_group_when_no_new_group_comes() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-wait", "moqt").await;
        let (mut reader, served) =
            start_subscribe_group_start(&client, &server, largest(3, NEW_GROUP_AFTER), true).await;
        next_request_update(&server).await;
        send_subgroup_object(&server, &served, &fetch_object(location(3, 6), b"rest")).await;

        // Act: the publisher starts no new group
        let SessionEvent::Fetch(fetch) = next_event(&server).await else {
            panic!("expected the joining FETCH");
        };
        serve_fetch(
            &server,
            &fetch,
            location(3, 6),
            &[fetch_object(location(3, 0), b"fetched")],
        )
        .await;
        let payloads = read_payloads(&mut reader, 2).await;

        // Assert
        assert_eq!(payloads, ["fetched", "rest"]);
    }

    /// A draft-18 group start reader holding one object of the current group.
    async fn holding_an_object_of_the_current_group()
    -> (Session, Session, Subscription, TrackReader) {
        let (client, server) = in_memory_draft18_sessions().await;
        let (mut reader, served) =
            start_subscribe_group_start(&client, &server, largest(3, NEW_GROUP_AFTER), true).await;
        next_request_update(&server).await;
        send_subgroup_object(&server, &served, &fetch_object(location(3, 6), b"rest")).await;
        // Let the paused runtime deliver it to the reader.
        assert!(
            tokio::time::timeout(Duration::from_millis(1), reader.next_event())
                .await
                .is_err()
        );
        (client, server, served, reader)
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_group_start_keeps_what_it_held_when_the_session_closes() {
        // Arrange
        let (_client, server, _served, mut reader) = holding_an_object_of_the_current_group().await;

        // Act: before the wait for a new group runs out
        server.close_with_error(TerminationErrorCode::NoError, "");
        let payloads = read_payloads(&mut reader, 1).await;
        let next = within(reader.next_object()).await.unwrap();

        // Assert
        assert_eq!(payloads, ["rest"]);
        assert!(next.is_none(), "{next:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_group_start_yields_what_it_held_when_the_track_ends_while_it_waits() {
        // Arrange
        let (_client, server, served, mut reader) = holding_an_object_of_the_current_group().await;

        // Act: PUBLISH_DONE, counting the one stream sent
        server
            .publisher()
            .publish_done(&served, PublishDoneCode::TrackEnded, 1, String::new())
            .await
            .unwrap();
        let payloads = read_payloads(&mut reader, 1).await;
        let next = within(reader.next_object()).await.unwrap();
        let sent = tokio::time::timeout(Duration::from_millis(1), server.receive_event()).await;

        // Assert: and no FETCH was sent
        assert_eq!(payloads, ["rest"]);
        assert!(next.is_none(), "{next:?}");
        assert!(sent.is_err(), "{:?}", sent.unwrap());
    }

    #[tokio::test]
    async fn subscribe_group_start_sends_the_joining_fetch_after_subscribe_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("subscriber-group-start-ordered", "moqt").await;
        let mut subscriber = client.subscriber();
        let _request = tokio::spawn(async move {
            subscriber
                .subscribe_group_start(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(TRACK),
                    NEW_GROUP_AFTER,
                    SubscribeOption {
                        subscriber_priority: SUBSCRIBER_PRIORITY,
                        ..SubscribeOption::default()
                    },
                )
                .await
        });
        let SessionEvent::Subscribe(subscribe) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Act
        let nothing_before_subscribe_ok = receives_no_event(&server).await;
        subscribe.ok(Duration::ZERO, largest(3, 1)).await.unwrap();
        let event = next_event(&server).await;

        // Assert
        assert!(nothing_before_subscribe_ok);
        let SessionEvent::Fetch(fetch) = event else {
            panic!("expected the joining FETCH, got {event:?}");
        };
        assert_eq!(
            fetch.fetch.fetch_params,
            FetchParams::RelativeJoining {
                joining_request_id: subscribe.request_id(),
                joining_start: 0,
            }
        );
    }

    #[tokio::test]
    async fn request_new_group_is_not_sent_for_a_track_without_dynamic_groups() {
        // Arrange
        let track = subscribed_track("subscriber-new-group-static", Version::Draft18).await;

        // Act
        let sent = track
            .client
            .subscriber()
            .request_new_group(&track.subscription, Some(3))
            .await
            .unwrap();

        // Assert
        assert!(!sent);
    }

    #[tokio::test]
    async fn an_update_that_cannot_be_written_to_the_current_connection_fails() {
        // Arrange
        let track = subscribed_track("subscriber-update-closed", Version::Draft18).await;
        track
            .client
            .close_with_error(TerminationErrorCode::NoError, "closing");

        // Act
        let updated = within(
            track
                .client
                .subscriber()
                .update_forward(&track.subscription, false),
        )
        .await;

        // Assert
        assert!(updated.is_err(), "{updated:?}");
    }

    async fn start_subscribe_current_group(
        client: &Session,
        server: &Session,
        content_exists: ContentExists,
    ) -> (TrackReader, Subscription) {
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .subscribe_current_group(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(TRACK),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE from the client");
        };
        let alias = handler.ok(Duration::ZERO, content_exists).await.unwrap();
        let (_, reader) = request.await.unwrap().unwrap();
        (reader, handler.into_subscription(alias))
    }

    async fn read_payloads(reader: &mut TrackReader, count: usize) -> Vec<Bytes> {
        within(async {
            let mut payloads = Vec::new();
            while payloads.len() < count {
                payloads.push(reader.next_object().await.unwrap().unwrap().payload);
            }
            payloads
        })
        .await
    }

    #[tokio::test]
    async fn subscribe_current_group_yields_the_fetched_group_before_a_live_object_that_arrived_first()
     {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("subscriber-current-group").await;
        let (mut reader, served) = start_subscribe_current_group(
            &client,
            &server,
            ContentExists::True {
                location: location(3, 1),
            },
        )
        .await;
        send_subgroup_object(&server, &served, &fetch_object(location(3, 2), b"live")).await;

        // Act
        let SessionEvent::Fetch(fetch) = next_event(&server).await else {
            panic!("expected the joining FETCH");
        };
        serve_fetch(
            &server,
            &fetch,
            location(3, 2),
            &[
                fetch_object(location(3, 0), b"fetched-0"),
                fetch_object(location(3, 1), b"fetched-1"),
            ],
        )
        .await;
        let payloads = read_payloads(&mut reader, 3).await;

        // Assert
        assert!(matches!(
            fetch.fetch.fetch_params,
            FetchParams::RelativeJoining {
                joining_start: 0,
                ..
            }
        ));
        assert_eq!(payloads, ["fetched-0", "fetched-1", "live"]);
    }

    #[tokio::test]
    async fn subscribe_current_group_yields_live_objects_when_the_joining_fetch_is_refused() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("subscriber-current-refused").await;
        let (mut reader, served) = start_subscribe_current_group(
            &client,
            &server,
            ContentExists::True {
                location: location(3, 1),
            },
        )
        .await;
        let SessionEvent::Fetch(fetch) = next_event(&server).await else {
            panic!("expected the joining FETCH");
        };

        // Act
        fetch
            .error(RequestErrorCode::NotSupported, String::new())
            .await
            .unwrap();
        send_subgroup_object(&server, &served, &fetch_object(location(3, 2), b"live")).await;
        let payloads = read_payloads(&mut reader, 1).await;

        // Assert
        assert_eq!(payloads, ["live"]);
    }

    #[tokio::test]
    async fn subscribe_current_group_sends_the_joining_fetch_before_subscribe_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("subscriber-current-pipelined").await;
        let mut subscriber = client.subscriber();
        let _request = tokio::spawn(async move {
            subscriber
                .subscribe_current_group(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(TRACK),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(subscribe) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Act: the SUBSCRIBE is left unanswered
        let event = next_event(&server).await;

        // Assert
        let SessionEvent::Fetch(fetch) = event else {
            panic!("expected the joining FETCH, got {event:?}");
        };
        assert_eq!(
            fetch.fetch.fetch_params,
            FetchParams::RelativeJoining {
                joining_request_id: subscribe.request_id(),
                joining_start: 0,
            }
        );
    }

    #[tokio::test]
    async fn subscribe_current_group_yields_live_objects_for_a_track_without_content() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("subscriber-current-empty").await;
        let (mut reader, served) =
            start_subscribe_current_group(&client, &server, ContentExists::False).await;
        let SessionEvent::Fetch(fetch) = next_event(&server).await else {
            panic!("expected the joining FETCH");
        };

        // Act: refused with INVALID_RANGE, as draft-14 §9.16.2 requires for a track without content
        fetch
            .error(RequestErrorCode::InvalidRange, String::new())
            .await
            .unwrap();
        send_subgroup_object(&server, &served, &fetch_object(location(0, 0), b"live")).await;
        let payloads = read_payloads(&mut reader, 1).await;

        // Assert
        assert_eq!(payloads, ["live"]);
    }

    #[tokio::test]
    async fn unsubscribe_namespace_reaches_the_peer_with_its_prefix() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("subscriber-unsubscribe-namespace").await;
        subscribe_namespace_accepted(
            &client,
            &server,
            &["room", "a"],
            NamespaceInterest::NamespacesAndTracks,
        )
        .await;

        // Act
        client
            .subscriber()
            .unsubscribe_namespace(TrackNamespace::from(["room", "a"]))
            .await
            .unwrap();
        let event = next_event(&server).await;

        // Assert
        let SessionEvent::UnsubscribeNamespace(handler) = event else {
            panic!("expected UNSUBSCRIBE_NAMESPACE, got {event:?}");
        };
        assert_eq!(
            handler.track_namespace_prefix,
            TrackNamespace::from(["room", "a"])
        );
    }

    #[tokio::test]
    async fn a_subscribe_does_not_wait_for_an_earlier_answer_when_following_go_away() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("concurrent-carried-subscribe").await;
        let (first, _first_handler) = start_subscribe(&client, &server, "first").await;

        // Act
        let (second, second_handler) = start_subscribe(&client, &server, "second").await;

        // Assert
        assert_eq!(second_handler.track_name, "second");
        first.abort();
        second.abort();
    }

    #[tokio::test]
    async fn a_subscribe_namespace_does_not_wait_for_an_earlier_answer_when_following_go_away() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions_following_go_away(
            "concurrent-carried-subscribe-namespace",
        )
        .await;
        let subscriber = client.subscriber();
        let first = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["a"]),
                    NamespaceInterest::NamespacesAndTracks,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(_first_handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE from the client");
        };

        // Act
        let (second, second_handler) = start_subscribe(&client, &server, "second").await;

        // Assert
        assert_eq!(second_handler.track_name, "second");
        first.abort();
        second.abort();
    }

    #[tokio::test]
    async fn an_unsubscribe_namespace_before_the_answer_is_not_carried_into_a_migration() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("carried-unsubscribe-namespace")
                .await;
        let subscriber = client.subscriber();
        let session = subscriber.session.clone();
        let subscribed = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["a"]),
                    NamespaceInterest::NamespacesAndTracks,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE from the client");
        };

        // Act
        within(
            client
                .subscriber()
                .unsubscribe_namespace(TrackNamespace::from(["a"])),
        )
        .await
        .unwrap();
        handler.ok().await.unwrap();
        within(subscribed).await.unwrap().unwrap();

        // Assert
        let carried = session
            .read_carried()
            .await
            .unwrap()
            .update(|carried| carried.namespaces.clone());
        assert!(carried.is_empty(), "{carried:?}");
    }

    #[tokio::test]
    async fn a_rejected_subscribe_namespace_is_not_carried_into_a_migration() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("carried-rejected-namespace").await;
        let subscriber = client.subscriber();
        let session = subscriber.session.clone();
        let subscribed = tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["a"]),
                    NamespaceInterest::NamespacesAndTracks,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE from the client");
        };

        // Act
        handler
            .error(RequestErrorCode::InternalError, "rejected".to_string())
            .await
            .unwrap();
        let result = within(subscribed).await.unwrap();

        // Assert
        assert!(
            matches!(result, Err(RequestFailure::Rejected { .. })),
            "{result:?}"
        );
        let carried = session
            .read_carried()
            .await
            .unwrap()
            .update(|carried| carried.namespaces.clone());
        assert!(carried.is_empty(), "{carried:?}");
    }

    #[tokio::test]
    async fn a_rejected_subscribe_namespace_leaves_a_later_one_of_the_prefix_carried() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("carried-resubscribed-namespace")
                .await;
        let session = client.subscriber().session.clone();
        let subscribe = |subscriber: super::Subscriber| {
            tokio::spawn(async move {
                subscriber
                    .subscribe_namespace(
                        TrackNamespace::from(["a"]),
                        NamespaceInterest::NamespacesAndTracks,
                    )
                    .await
            })
        };
        let rejected = subscribe(client.subscriber());
        let SessionEvent::SubscribeNameSpace(first) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE from the client");
        };
        within(
            client
                .subscriber()
                .unsubscribe_namespace(TrackNamespace::from(["a"])),
        )
        .await
        .unwrap();
        let SessionEvent::UnsubscribeNamespace(_) = next_event(&server).await else {
            panic!("expected UNSUBSCRIBE_NAMESPACE from the client");
        };
        let _accepted = subscribe(client.subscriber());
        let SessionEvent::SubscribeNameSpace(_second) = next_event(&server).await else {
            panic!("expected the second SUBSCRIBE_NAMESPACE from the client");
        };

        // Act
        first
            .error(RequestErrorCode::InternalError, "rejected".to_string())
            .await
            .unwrap();
        within(rejected).await.unwrap().unwrap_err();

        // Assert
        let carried = session
            .read_carried()
            .await
            .unwrap()
            .update(|carried| carried.namespaces.values().cloned().collect::<Vec<_>>());
        assert_eq!(
            carried,
            [(
                TrackNamespace::from(["a"]),
                NamespaceInterest::NamespacesAndTracks
            )]
        );
    }

    #[tokio::test]
    async fn an_unanswered_subscribe_is_logged_as_sent() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("subscriber-sent-log").await;

        // Act
        let (request, handler) = start_subscribe(&client, &server, "sent").await;

        // Assert
        let logged = telemetry.events("SUBSCRIBE sent");
        assert_eq!(logged.len(), 1);
        assert_eq!(
            logged[0].field("request_id"),
            Some(handler.request_id().to_string().as_str())
        );
        assert_eq!(logged[0].field("track_namespace"), Some("ns"));
        assert_eq!(logged[0].field("track_name"), Some("sent"));
        request.abort();
    }

    #[tokio::test]
    async fn subscribe_span_records_request_id_and_ok_outcome() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("subscriber-span-ok").await;
        let (request, handler) = start_subscribe(&client, &server, "span").await;

        // Act
        handler
            .ok(Duration::ZERO, ContentExists::False)
            .await
            .unwrap();
        within(request).await.unwrap().unwrap();

        // Assert
        let logged = telemetry.events("SUBSCRIBE_OK received");
        let spans = telemetry.closed_spans("moqt.subscriber.subscribe");
        assert_eq!(logged.len(), 1);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].field("request_id"), logged[0].field("request_id"));
        assert!(spans[0].field("request_id").is_some());
        assert_eq!(spans[0].field("outcome"), Some("ok"));
    }

    #[tokio::test]
    async fn subscribe_error_marks_the_span_rejected() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("subscriber-span-rejected").await;
        let (request, handler) = start_subscribe(&client, &server, "span").await;

        // Act
        handler
            .error(RequestErrorCode::InternalError, "rejected".to_string())
            .await
            .unwrap();
        let result = within(request).await.unwrap();

        // Assert
        assert!(matches!(result, Err(RequestFailure::Rejected { .. })));
        let spans = telemetry.closed_spans("moqt.subscriber.subscribe");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].field("outcome"), Some("rejected"));
    }

    #[tokio::test]
    async fn unanswered_subscribe_logs_timed_out_and_marks_the_span_timeout_on_draft14() {
        unanswered_subscribe_logs_timed_out_and_marks_the_span_timeout(Version::Draft14).await;
    }

    #[tokio::test]
    async fn unanswered_subscribe_logs_timed_out_and_marks_the_span_timeout_on_draft18() {
        unanswered_subscribe_logs_timed_out_and_marks_the_span_timeout(Version::Draft18).await;
    }

    async fn unanswered_subscribe_logs_timed_out_and_marks_the_span_timeout(version: Version) {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = connected_sessions("subscriber-timeout", version).await;
        let (request, _handler) = start_subscribe(&client, &server, "unanswered").await;

        // Act
        tokio::time::pause();
        let result = request.await.unwrap();
        tokio::time::resume();

        // Assert
        assert!(matches!(result, Err(RequestFailure::Timeout)), "{result:?}");
        let sent = telemetry.events("SUBSCRIBE sent");
        let logged = telemetry.events("SUBSCRIBE timed out");
        let spans = telemetry.closed_spans("moqt.subscriber.subscribe");
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0].field("request_id"), sent[0].field("request_id"));
        assert_eq!(logged[0].field("track_namespace"), Some("ns"));
        assert_eq!(logged[0].field("track_name"), Some("unanswered"));
        let duration_ms = logged[0]
            .field("duration_ms")
            .expect("duration_ms is logged");
        assert!(duration_ms.parse::<u64>().is_ok(), "{duration_ms}");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].field("request_id"), sent[0].field("request_id"));
        assert_eq!(spans[0].field("outcome"), Some("timeout"));
    }

    #[tokio::test]
    async fn subscribe_ok_received_log_carries_duration_ms() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("subscriber-duration").await;
        let (request, handler) = start_subscribe(&client, &server, "span").await;

        // Act
        handler
            .ok(Duration::ZERO, ContentExists::False)
            .await
            .unwrap();
        within(request).await.unwrap().unwrap();

        // Assert
        let logged = telemetry.events("SUBSCRIBE_OK received");
        assert_eq!(logged.len(), 1);
        let duration_ms = logged[0]
            .field("duration_ms")
            .expect("duration_ms is logged");
        assert!(duration_ms.parse::<u64>().unwrap() < HANDSHAKE_TIMEOUT.as_millis() as u64);
    }
}
