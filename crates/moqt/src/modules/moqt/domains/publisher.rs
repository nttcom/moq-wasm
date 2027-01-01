use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::telemetry::current_trace_context;
#[cfg(test)]
use crate::modules::test_support::namespace_steps::NamespaceStep;
use std::sync::Arc;
use tokio::sync::watch;

use crate::modules::moqt::control_plane::error_codes::{PublishDoneCode, RequestErrorCode};

use crate::{
    RequestFailure,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                publish::Publish, publish_namespace::PublishNamespace,
                publish_namespace_done::PublishNamespaceDone, publish_ok::PublishOk,
            },
            enums::ResponseMessage,
            options::PublishOption,
        },
        data_plane::{
            stream::{
                fetch_data_sender::FetchDataSender,
                stream_data_sender_factory::StreamDataSenderFactory,
            },
            stream_priority::FETCH_TRANSPORT_PRIORITY,
        },
        domains::{
            connection::{
                Connection, LogicalRequestId, PeerNamespace, WireRequestId, WireTrackAlias,
            },
            elapsed_ms,
            pending_publish_namespace::{NamespaceRecord, PendingPublishNamespace},
            request_failure::record_outcome,
            send_targets::SendTargets,
            session_context::{
                CarriedGuard, PublishDoneInfo, PublishSubscription, PublishSubscriptionTarget,
                PublishedNamespaceRecord, SessionContext,
            },
            subscription::{PublisherInitiatedSubscription, Subscription},
        },
        version::{Notification, OutgoingRequest, RequestIdReservation},
    },
    object::ContentExists,
    object::DatagramSender,
};

pub struct Publisher {
    pub(crate) session: Arc<SessionContext>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NamespaceAnnouncement {
    Publish,
    ToSubscriptions,
}

impl Publisher {
    #[tracing::instrument(
        level = "info",
        name = "moqt.publisher.publish_namespace",
        skip_all,
        fields(
            track_namespace = %namespace,
            request_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    pub async fn publish_namespace(&self, namespace: TrackNamespace) -> Result<(), RequestFailure> {
        record_outcome(self.publish_namespace_answered(namespace).await)
    }

    async fn publish_namespace_answered(
        &self,
        namespace: TrackNamespace,
    ) -> Result<(), RequestFailure> {
        let (connection, pending) = self
            .announce(namespace, NamespaceAnnouncement::Publish)
            .await?;
        tracing::Span::current().record("request_id", pending.request_id.get());
        match pending.accepted().await {
            Err(error) if self.session.moved_after_loss(&connection, &error).await => Ok(()),
            accepted => accepted,
        }
    }

    pub async fn begin_publish_namespace(
        &self,
        namespace: TrackNamespace,
    ) -> Result<PendingPublishNamespace, RequestFailure> {
        let (_, pending) = self
            .announce(namespace, NamespaceAnnouncement::Publish)
            .await?;
        Ok(pending)
    }

    /// Announces `namespace` only to the peer's namespace subscriptions.
    /// - draft-18: sends NAMESPACE on the peer's SUBSCRIBE_NAMESPACE covering
    ///   it (§10.18), held until that subscription is answered.
    /// - draft-14: sends PUBLISH_NAMESPACE.
    ///
    /// Fails with `RequestFailure::NoNamespaceSubscription`, sending nothing,
    /// when no subscription covers it (draft-18 only). A later connection of
    /// the session does not announce it again.
    pub async fn begin_publish_subscribed_namespace(
        &self,
        namespace: TrackNamespace,
    ) -> Result<PendingPublishNamespace, RequestFailure> {
        let (_, pending) = self
            .announce(namespace, NamespaceAnnouncement::ToSubscriptions)
            .await?;
        Ok(pending)
    }

    async fn announce(
        &self,
        namespace: TrackNamespace,
        announcement: NamespaceAnnouncement,
    ) -> Result<(Arc<Connection>, PendingPublishNamespace), RequestFailure> {
        let request = match announcement {
            NamespaceAnnouncement::Publish => OutgoingRequest::PublishNamespace,
            NamespaceAnnouncement::ToSubscriptions => OutgoingRequest::SubscribedNamespace,
        };
        let (connection, pending) = loop {
            let carried = self.session.read_carried().await;
            let connection = self.session.connection();
            let sent = async {
                let reservation = connection.reserve_request_id().await?;
                // Taken once the ID is reserved, so that waiting for it does
                // not count against the reservation's time limit.
                let _announcing = self.session.announcing.lock().await;
                // Recorded before the send, so that the peer's end of the
                // request finds the record however early it comes. Announced
                // on a subscription of this connection, the namespace is not
                // resent as PUBLISH_NAMESPACE on the next one.
                let record = PublishedNamespaceRecord::insert(
                    &self.session,
                    carried
                        .as_ref()
                        .filter(|_| announcement == NamespaceAnnouncement::Publish),
                    connection.logical_request_id(reservation.request_id()),
                    namespace.clone(),
                );
                // Discards the record of a send that fails or is cancelled.
                let mut unsent = UnsentRecord {
                    record: Some(record),
                    carried: carried.as_ref(),
                };
                let sent =
                    send_publish_namespace(&connection, reservation, namespace.clone(), request)
                        .await;
                #[cfg(test)]
                if sent.is_err() {
                    self.session
                        .namespace_steps
                        .before(NamespaceStep::SendFailed)
                        .await;
                }
                sent.map(|mut pending| {
                    if let Some(record) = unsent.record.take() {
                        pending.recorded(record);
                    }
                    pending
                })
            }
            .await;
            match sent {
                Ok(pending) => break (connection, pending),
                Err(error) => {
                    self.session
                        .resend_after(carried, &connection, error)
                        .await?
                }
            }
        };
        #[cfg(test)]
        self.session
            .namespace_steps
            .before(NamespaceStep::Return)
            .await;
        Ok((connection, pending))
    }

    /// Withdraws a previous PUBLISH_NAMESPACE. Fire-and-forget: the spec
    /// defines no response message for PUBLISH_NAMESPACE_DONE. Call it only
    /// after `begin_publish_namespace` for the namespace returned: a call
    /// still sending may write its PUBLISH_NAMESPACE after this withdrawal.
    pub async fn publish_namespace_done(&self, namespace: TrackNamespace) -> anyhow::Result<()> {
        self.session.withdraw_published_namespace(&namespace).await;
        let mut sent = Ok(());
        for connection in self.session.live_connections() {
            let done =
                Notification::PublishNamespaceDone(PublishNamespaceDone::new(namespace.clone()));
            sent = sent.and(connection.control.notify_end(done).await);
        }
        Ok(sent?)
    }

    /// Tells the peer this side no longer serves `namespace` (draft-14
    /// §9.27). Fire-and-forget: the draft defines no response.
    pub async fn publish_namespace_cancel(
        &self,
        namespace: TrackNamespace,
        code: RequestErrorCode,
        error_reason: String,
    ) -> anyhow::Result<()> {
        let cancelled = PeerNamespace::Announced(namespace.clone());
        for record in self.session.peer_namespaces() {
            record.remove(&cancelled);
        }
        self.session
            .connection()
            .control
            .notify(Notification::PublishNamespaceCancel {
                namespace: namespace.clone(),
                code,
                reason: error_reason,
            })
            .await?;
        Ok(())
    }

    /// Ends a subscription this endpoint publishes on (draft-14 §9.12), on
    /// every connection it is on. A connection already lost has ended it, so
    /// it is not an error.
    pub async fn publish_done(
        &self,
        subscription: &Subscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        error_reason: String,
    ) -> anyhow::Result<()> {
        let request_id = subscription.logical_id();
        let done = PublishDoneInfo {
            code: status_code,
            error_reason,
        };
        let targets: Vec<(Arc<Connection>, WireRequestId)> = match self
            .session
            .remove_publish_subscription(request_id, done.clone())
        {
            Some(publish_subscription) => publish_subscription
                .targets
                .borrow()
                .iter()
                .filter_map(|target| Some((target.connection.upgrade()?, target.request_id())))
                .collect(),
            None => self.session.connection_of(request_id).into_iter().collect(),
        };
        let mut sent = Ok(());
        for (connection, wire_request_id) in targets {
            let result = self
                .publish_done_on(
                    &connection,
                    request_id,
                    wire_request_id,
                    done.clone(),
                    stream_count,
                )
                .await;
            sent = sent.and(result);
        }
        self.session.note_served_changed();
        sent
    }

    /// Writes the PUBLISH_DONE of the subscription `request_id` on one of its
    /// connections, which stops serving it.
    pub(crate) async fn publish_done_on(
        &self,
        connection: &Arc<Connection>,
        request_id: LogicalRequestId,
        wire_request_id: WireRequestId,
        done: PublishDoneInfo,
        stream_count: u64,
    ) -> anyhow::Result<()> {
        let sent = connection
            .control
            .notify_end(Notification::PublishDone {
                request_id: wire_request_id,
                code: done.code,
                stream_count,
                reason: done.error_reason,
            })
            .await;
        connection.stop_serving(request_id);
        self.session.note_served_changed();
        Ok(sent?)
    }

    pub async fn publish(
        &self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        option: PublishOption,
    ) -> Result<Subscription, RequestFailure> {
        self.publish_reporting(track_namespace, track_name, option, None, |_| {})
            .await
    }

    /// `publish`, where `largest` follows the track's Largest Object for a
    /// move of the session to report.
    #[tracing::instrument(
        level = "info",
        name = "moqt.publisher.publish",
        skip_all,
        fields(
            track_namespace = %track_namespace,
            track_name = %track_name,
            request_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    pub(crate) async fn publish_reporting(
        &self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        option: PublishOption,
        largest: Option<watch::Receiver<ContentExists>>,
        reserved: impl FnMut(LogicalRequestId),
    ) -> Result<Subscription, RequestFailure> {
        record_outcome(
            self.publish_answered(track_namespace, track_name, option, largest, reserved)
                .await,
        )
    }

    async fn publish_answered(
        &self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        option: PublishOption,
        largest: Option<watch::Receiver<ContentExists>>,
        mut reserved: impl FnMut(LogicalRequestId),
    ) -> Result<Subscription, RequestFailure> {
        let (_carried, connection, publish_ok, track_alias, unanswered) = loop {
            let carried = self.session.read_carried().await;
            let connection = self.session.connection();
            let mut unanswered = None;
            let sent = send_publish(
                &connection,
                &track_namespace,
                &track_name,
                &option,
                |request_id| {
                    let request_id = connection.logical_request_id(request_id);
                    reserved(request_id);
                    unanswered = self
                        .session
                        .follows_go_away()
                        .then(|| self.session.unanswered_publish(request_id));
                },
            )
            .await;
            match sent {
                Ok((publish_ok, track_alias)) => {
                    break (carried, connection, publish_ok, track_alias, unanswered);
                }
                Err(error) => {
                    self.session
                        .resend_after(carried, &connection, error)
                        .await?
                }
            }
        };
        let wire_request_id = WireRequestId::new(publish_ok.request_id);
        let request_id = connection.logical_request_id(wire_request_id);
        if let Some(unanswered) = unanswered {
            unanswered.record(PublishSubscription {
                track_namespace: track_namespace.clone(),
                track_name: track_name.clone(),
                option: option.clone(),
                largest,
                targets: watch::Sender::new(vec![PublishSubscriptionTarget {
                    connection: Arc::downgrade(&connection),
                    track_alias,
                    publish_ok: publish_ok.clone(),
                    content_exists: option.content_exists,
                }]),
            });
        }
        Ok(Subscription::PublisherInitiated(
            PublisherInitiatedSubscription::new(
                track_namespace,
                track_name,
                track_alias.get(),
                PublishOk {
                    request_id: request_id.get(),
                    ..publish_ok
                },
                option.track_properties.clone(),
            )
            .with_content_exists(option.content_exists),
        ))
    }

    /// Whether one track this session sends may carry objects on subgroup
    /// streams and in datagrams alike: draft-18 §11 allows it, draft-14
    /// §10 gives every track a single forwarding preference. A sender that
    /// relays a mixed track to a session that answers `false` delivers it in
    /// one preference.
    pub fn mixes_forwarding_preferences(&self) -> bool {
        self.session
            .connection()
            .control
            .version()
            .mixes_forwarding_preferences()
    }

    pub fn create_stream(&self, subscription: &Subscription) -> StreamDataSenderFactory {
        StreamDataSenderFactory::new(self.send_targets(subscription))
    }

    pub fn create_datagram(&self, subscription: &Subscription) -> DatagramSender {
        DatagramSender::new(self.send_targets(subscription))
    }

    /// Opens the response stream of the FETCH `request_id` on the connection
    /// it arrived on; fails once that connection is gone.
    pub async fn create_fetch_stream(&self, request_id: u64) -> anyhow::Result<FetchDataSender> {
        let (connection, wire_request_id) = self
            .session
            .connection_of(LogicalRequestId::new(request_id))
            .ok_or_else(|| anyhow::anyhow!("the connection of FETCH {request_id} is gone"))?;
        let send_stream = match connection.open_uni(FETCH_TRANSPORT_PRIORITY).await {
            Ok(send_stream) => send_stream,
            Err(error) => {
                connection
                    .control
                    .fetch_response_failed(wire_request_id)
                    .await;
                return Err(error);
            }
        };
        FetchDataSender::new(
            self.session.clone(),
            &connection,
            send_stream,
            wire_request_id,
        )
        .await
    }

    fn send_targets(&self, subscription: &Subscription) -> SendTargets {
        let request_id = subscription.logical_id();
        if self.session.has_publish_subscription(request_id) {
            return SendTargets::Publish {
                session: self.session.clone(),
                request_id,
            };
        }
        let connection = self
            .session
            .connection_of(request_id)
            .map(|(connection, _)| Arc::downgrade(&connection))
            .unwrap_or_default();
        SendTargets::Connection {
            connection,
            // This side assigned the alias, so its wire and logical values are equal.
            track_alias: WireTrackAlias::new(subscription.track_alias()),
        }
    }
}

/// Discards the record of a PUBLISH_NAMESPACE that was not sent.
struct UnsentRecord<'a> {
    record: Option<PublishedNamespaceRecord>,
    carried: Option<&'a CarriedGuard<'a>>,
}

impl Drop for UnsentRecord<'_> {
    fn drop(&mut self) {
        if let Some(record) = self.record.take() {
            record.discard(self.carried);
        }
    }
}

pub(crate) async fn send_publish_namespace(
    connection: &Arc<Connection>,
    reservation: RequestIdReservation<'_>,
    namespace: TrackNamespace,
    request: fn(PublishNamespace) -> OutgoingRequest,
) -> Result<PendingPublishNamespace, RequestFailure> {
    let request_id = reservation.request_id();
    let pending = connection
        .send_request(
            reservation,
            request(PublishNamespace {
                trace_context: current_trace_context(&connection.control),
                ..PublishNamespace::new(request_id.get(), namespace.clone(), vec![])
            }),
        )
        .await?;
    Ok(PendingPublishNamespace {
        request_id,
        track_namespace: namespace,
        pending,
        record: NamespaceRecord::Unrecorded,
    })
}

pub(crate) async fn send_publish(
    connection: &Arc<Connection>,
    track_namespace: &TrackNamespace,
    track_name: &TrackName,
    option: &PublishOption,
    reserved: impl FnOnce(WireRequestId),
) -> Result<(PublishOk, WireTrackAlias), RequestFailure> {
    if !connection
        .control
        .version()
        .understands(&option.track_properties)
    {
        return Err(RequestFailure::TrackNotUnderstood);
    }
    let track_alias = connection.allocate_track_alias();
    let reservation = connection.reserve_request_id().await?;
    let request_id = reservation.request_id();
    reserved(request_id);
    let publish = Publish {
        request_id: request_id.get(),
        track_namespace_tuple: track_namespace.clone(),
        track_name: track_name.clone(),
        track_alias: track_alias.get(),
        content_exists: option.content_exists,
        forward: option.forward,
        authorization_tokens: vec![],
        track_properties: option.track_properties.clone(),
        trace_context: current_trace_context(&connection.control),
    };
    let pending = connection
        .send_request(reservation, OutgoingRequest::Publish(publish))
        .await?;
    tracing::Span::current().record("request_id", request_id.get());
    let sent_at = pending.sent_at();
    let response = pending.response().await?.accept();
    match response {
        ResponseMessage::PublishOk(message) => {
            tracing::info!(
                request_id = request_id.get(),
                %track_namespace,
                %track_name,
                track_alias = track_alias.get(),
                duration_ms = elapsed_ms(sent_at),
                "PUBLISH_OK received"
            );
            Ok((message, track_alias))
        }
        ResponseMessage::PublishError(rejection) => {
            tracing::info!(
                request_id = rejection.request_id,
                %track_namespace,
                %track_name,
                error_code = ?rejection.code,
                error_reason = %rejection.reason,
                duration_ms = elapsed_ms(sent_at),
                "PUBLISH_ERROR received"
            );
            Err(rejection.into())
        }
        _ => Err(RequestFailure::mismatched_response()),
    }
}

#[cfg(test)]
mod tests {
    use crate::{TrackName, TrackNamespace};
    use std::{pin::pin, sync::Arc, time::Duration};
    use tokio::sync::watch;

    use bytes::Bytes;
    use futures::FutureExt;
    use tokio::task::JoinHandle;

    use crate::{
        RequestErrorCode, RequestFailure, Session, SessionEvent, Subscription, Version,
        fetch::FetchOption,
        modules::{
            moqt::{
                control_plane::control_messages::messages::{
                    parameters::group_order::GroupOrder, publish_ok::PublishOk,
                },
                domains::{
                    connection::{LogicalRequestId, WireTrackAlias},
                    session_context::{
                        PublishSubscription, PublishSubscriptionTarget, SessionContext,
                    },
                },
                runtime::tasks::publish_done_expiry_task::PUBLISH_DONE_GRACE_PERIOD,
            },
            test_support::{
                DRAFTS, HANDSHAKE_TIMEOUT, accept_namespace, capture_telemetry, connected_sessions,
                connected_sessions_following_go_away, data_receiver,
                deferred_send::{DeferredSendKind, in_memory_draft18_sessions_deferring},
                first_subgroup_stream, in_memory_draft18_sessions, location,
                mandatory_track_properties, next_event, next_subgroup, object_with_extensions,
                published_track_between, read_subgroup_objects, send_subgroup_object,
                send_without_waiting, spawn_connected_draft18_sessions,
                spawn_connected_draft18_sessions_following_go_away,
                spawn_connected_native_sessions, spawn_connected_native_sessions_following_go_away,
                stream_open_gate::in_memory_draft18_sessions_gating_open_uni,
                subscribe_namespace_accepted, wait_for_control_delivery, within,
            },
        },
        object::{ContentExists, Location, Object, StreamPriority},
        publish::{PublishDoneCode, PublishHandler, PublishOption},
        subscribe::{FilterType, SubscribeOption},
    };

    const WAIT_TIMEOUT: Duration = Duration::from_secs(3);

    #[tokio::test]
    async fn concurrent_publishes_do_not_wait_for_an_earlier_response_when_following_go_away() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("concurrent-carried-publish").await;

        // Act
        let (first, _first_handler) = pending_publish(&client, &server, "first").await;
        let (second, second_handler) = within(pending_publish(&client, &server, "second")).await;

        // Assert
        assert_eq!(second_handler.track_name, "second");
        first.abort();
        second.abort();
    }

    #[tokio::test]
    async fn publish_takes_its_track_alias_from_the_counter_subscribe_ok_uses() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("publisher-track-alias", version).await;
            let session = client.publisher().session;
            let request = tokio::spawn(async move {
                client
                    .publisher()
                    .publish(
                        TrackNamespace::from(["ns"]),
                        TrackName::from("track"),
                        PublishOption::default(),
                    )
                    .await
            });
            let SessionEvent::Publish(handler) = next_event(&server).await else {
                panic!("expected PUBLISH from the client");
            };

            // Act
            let subscribe_ok_track_alias = session.connection().allocate_track_alias();

            // Assert
            assert_eq!(
                subscribe_ok_track_alias,
                WireTrackAlias::new(handler.track_alias + 1)
            );
            request.abort();
        }
    }

    #[tokio::test]
    async fn only_a_draft18_session_mixes_forwarding_preferences() {
        // Arrange
        let (draft14, _draft14_server) =
            spawn_connected_native_sessions("publisher-mixes-14").await;
        let (draft18, _draft18_server) =
            spawn_connected_draft18_sessions("publisher-mixes-18", "moqt").await;

        // Act / Assert
        assert!(!draft14.publisher().mixes_forwarding_preferences());
        assert!(draft18.publisher().mixes_forwarding_preferences());
    }

    #[tokio::test]
    async fn a_draft14_publish_with_a_mandatory_track_property_is_not_sent() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("publisher-mandatory").await;
        let option = PublishOption {
            track_properties: mandatory_track_properties(),
            ..PublishOption::default()
        };

        // Act
        let published = within(client.publisher().publish(
            TrackNamespace::from(["ns"]),
            TrackName::from("track"),
            option,
        ))
        .await;

        // Assert: draft-18 §2.5.1, a draft-14 peer understands no such property
        assert!(matches!(published, Err(RequestFailure::TrackNotUnderstood)));
        let event = tokio::time::timeout(Duration::from_millis(200), server.receive_event()).await;
        assert!(event.is_err(), "no PUBLISH may reach the peer: {event:?}");
    }

    #[tokio::test]
    async fn a_namespace_is_published_from_its_request_until_its_withdrawal() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("publishes-namespace", version).await;
            let publisher = client.publisher();
            let request = tokio::spawn(async move {
                publisher
                    .publish_namespace(TrackNamespace::from(["live", "room"]))
                    .await
            });
            let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                panic!("expected PUBLISH_NAMESPACE from the client");
            };

            // Act
            let while_unanswered =
                client.publishes_namespace(&TrackNamespace::from(["live", "room"]));
            handler.ok().await.unwrap();
            within(request).await.unwrap().unwrap();
            let while_accepted =
                client.publishes_namespace(&TrackNamespace::from(["live", "room"]));
            client
                .publisher()
                .publish_namespace_done(TrackNamespace::from(["live", "room"]))
                .await
                .unwrap();

            // Assert: a namespace is matched whole, not as a prefix
            assert!(while_unanswered, "{version:?}");
            assert!(while_accepted, "{version:?}");
            assert!(
                !client.publishes_namespace(&TrackNamespace::from(["live"])),
                "{version:?}"
            );
            assert!(
                !client.publishes_namespace(&TrackNamespace::from(["live", "room"])),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_namespace_is_not_published() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("refused-namespace", version).await;
            let publisher = client.publisher();
            let request = tokio::spawn(async move {
                publisher
                    .publish_namespace(TrackNamespace::from(["live", "room"]))
                    .await
            });
            let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                panic!("expected PUBLISH_NAMESPACE from the client");
            };

            // Act
            handler
                .error(RequestErrorCode::Unauthorized, "not allowed".to_string())
                .await
                .unwrap();
            let result = within(request).await.unwrap();

            // Assert
            assert!(result.is_err(), "{version:?}");
            assert!(
                !client.publishes_namespace(&TrackNamespace::from(["live", "room"])),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_rejected_publish_namespace_is_not_carried_into_a_migration() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("carried-rejected-publish-namespace")
                .await;
        let publisher = client.publisher();
        let session = publisher.session.clone();
        let published = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["a"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };

        // Act
        handler
            .error(RequestErrorCode::InternalError, "rejected".to_string())
            .await
            .unwrap();
        let result = within(published).await.unwrap();

        // Assert
        assert!(
            matches!(result, Err(RequestFailure::Rejected { .. })),
            "{result:?}"
        );
        let carried = session
            .read_carried()
            .await
            .unwrap()
            .update(|carried| carried.published_namespaces().clone());
        assert!(carried.is_empty(), "{carried:?}");
    }

    #[tokio::test]
    async fn a_refused_pending_publish_namespace_is_forgotten_when_accepted_returns() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("publisher-refused-pending").await;
        let publisher = client.publisher();
        let pending =
            within(publisher.begin_publish_namespace(TrackNamespace::from(["live", "room"])))
                .await
                .unwrap();
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };
        within(handler.error(RequestErrorCode::Unauthorized, "not allowed".to_string()))
            .await
            .unwrap();

        // Act
        let result = within(pending.accepted()).await;

        // Assert: the refusal clears both records before accepted returns
        assert!(
            matches!(result, Err(RequestFailure::Rejected { .. })),
            "{result:?}"
        );
        assert!(!client.publishes_namespace(&TrackNamespace::from(["live", "room"])));
        let carried = publisher.session.carried_published_namespaces();
        assert!(carried.is_empty(), "{carried:?}");
    }

    #[tokio::test]
    async fn a_subscribed_namespace_is_not_carried_into_a_migration() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("carried-subscribed-namespace").await;
        subscribe_namespace_accepted(
            &server,
            &client,
            &["live"],
            crate::namespace::NamespaceInterest::Namespaces,
        )
        .await;
        let publisher = client.publisher();

        // Act
        let sent = publisher
            .begin_publish_subscribed_namespace(TrackNamespace::from(["live", "room"]))
            .await;

        // Assert
        assert!(sent.is_ok());
        let carried = publisher
            .session
            .read_carried()
            .await
            .unwrap()
            .update(|carried| carried.published_namespaces().clone());
        assert!(carried.is_empty(), "{carried:?}");
    }

    #[tokio::test]
    async fn a_withdrawn_namespace_is_not_carried_into_a_migration() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("carried-withdrawn-namespace").await;
        let publisher = client.publisher();
        let session = publisher.session.clone();
        let published = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["a"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };
        handler.ok().await.unwrap();
        within(published).await.unwrap().unwrap();

        // Act
        client
            .publisher()
            .publish_namespace_done(TrackNamespace::from(["a"]))
            .await
            .unwrap();

        // Assert
        let carried = session
            .read_carried()
            .await
            .unwrap()
            .update(|carried| carried.published_namespaces().clone());
        assert!(carried.is_empty(), "{carried:?}");
        assert!(!session.publishes_namespace(&TrackNamespace::from(["a"])));
    }

    #[tokio::test]
    async fn a_dropped_unanswered_publish_namespace_is_neither_published_nor_carried() {
        // Arrange
        let (client, _server) =
            spawn_connected_native_sessions_following_go_away("dropped-publish-namespace").await;
        let publisher = client.publisher();
        let session = publisher.session.clone();
        let pending = within(publisher.begin_publish_namespace(TrackNamespace::from(["a"])))
            .await
            .unwrap();

        // Act
        drop(pending);

        // Assert
        assert!(!session.publishes_namespace(&TrackNamespace::from(["a"])));
        within(carried_namespaces_empty(&session)).await;
    }

    #[tokio::test]
    async fn a_cancelled_namespace_is_not_published() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("cancelled-namespace", version).await;
            let publisher = client.publisher();
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(TrackNamespace::from(["live", "room"])),
                    accept_namespace(&server)
                )
            })
            .await;
            announced.unwrap();

            // Act
            server
                .publisher()
                .publish_namespace_cancel(
                    TrackNamespace::from(["live", "room"]),
                    RequestErrorCode::Uninterested,
                    "gone".into(),
                )
                .await
                .unwrap();
            let event = next_event(&client).await;

            // Assert: the application still hears the cancel
            assert!(
                matches!(event, SessionEvent::PublishNamespaceCancel(_)),
                "{version:?}: {event:?}"
            );
            assert!(
                !client.publishes_namespace(&TrackNamespace::from(["live", "room"])),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_namespace_cancelled_before_its_announce_returns_is_not_published() {
        for version in DRAFTS {
            // Arrange: the announce is held once its PUBLISH_NAMESPACE is sent
            let (client, server) =
                connected_sessions("cancelled-before-announce-returns", version).await;
            let namespace = TrackNamespace::from(["live", "room"]);
            client.context().namespace_steps.hold();
            let publisher = client.publisher();
            let announced = tokio::spawn({
                let namespace = namespace.clone();
                async move { publisher.begin_publish_namespace(namespace).await }
            });
            accept_namespace(&server).await;
            server
                .publisher()
                .publish_namespace_cancel(
                    namespace.clone(),
                    RequestErrorCode::Uninterested,
                    "gone".into(),
                )
                .await
                .unwrap();
            let event = next_event(&client).await;

            // Act
            client.context().namespace_steps.pass();
            let _pending = within(announced).await.unwrap().unwrap();

            // Assert
            assert!(
                matches!(event, SessionEvent::PublishNamespaceCancel(_)),
                "{version:?}: {event:?}"
            );
            assert!(!client.publishes_namespace(&namespace), "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_namespace_is_not_carried_into_a_migration() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions_following_go_away("carried-cancelled-namespace").await;
        let publisher = client.publisher();
        let session = publisher.session.clone();
        let (announced, ()) = within(async {
            tokio::join!(
                publisher.publish_namespace(TrackNamespace::from(["a"])),
                accept_namespace(&server)
            )
        })
        .await;
        announced.unwrap();

        // Act
        server
            .publisher()
            .publish_namespace_cancel(
                TrackNamespace::from(["a"]),
                RequestErrorCode::Uninterested,
                "gone".into(),
            )
            .await
            .unwrap();
        next_event(&client).await;

        // Assert
        within(carried_namespaces_empty(&session)).await;
    }

    #[tokio::test]
    async fn an_announce_retried_after_a_cancelled_one_is_carried() {
        // Arrange: the peer lets no more request streams open for now
        let (client, server) =
            crate::modules::test_support::spawn_connected_draft18_sessions_following_go_away(
                "retried-announce",
            )
            .await;
        let streams = crate::modules::test_support::use_up_bidi_streams(&client).await;
        let publisher = client.publisher();
        let namespace = TrackNamespace::from(["live", "room"]);

        // Act: the announce is cancelled while it waits for a stream, then
        // retried with the same Request ID
        {
            let cancelled = std::pin::pin!(publisher.publish_namespace(namespace.clone()));
            assert!(futures::poll!(cancelled).is_pending());
        }
        assert!(!client.publishes_namespace(&namespace));
        assert!(client.context().carried_published_namespaces().is_empty());
        let mut retried = std::pin::pin!(publisher.publish_namespace(namespace.clone()));
        assert!(futures::poll!(retried.as_mut()).is_pending());
        // The cancelled announce's cleanup, were one spawned, runs now.
        tokio::task::yield_now().await;
        drop(streams);
        let (announced, ()) =
            within(async { tokio::join!(retried, accept_namespace(&server)) }).await;
        announced.unwrap();

        // Assert: the next server is told of it after a GOAWAY
        assert!(client.publishes_namespace(&namespace));
        assert_eq!(client.context().carried_published_namespaces(), [namespace]);
    }

    #[tokio::test]
    async fn a_failed_announce_keeps_the_record_of_the_next_one() {
        // Arrange: an announce fails, leaving its Request ID unused, and is
        // held before it discards its record
        let (client, server) = connected_sessions("failed-announce", Version::Draft18).await;
        let publisher = client.publisher();
        let namespace = TrackNamespace::from(["live", "room"]);
        client.context().namespace_steps.hold();
        let mut failing = std::pin::pin!(
            publisher.begin_publish_subscribed_namespace(TrackNamespace::from(["none"]))
        );
        assert!(futures::poll!(failing.as_mut()).is_pending());

        // Act: another announce starts before the record is discarded
        let mut announcing = std::pin::pin!(publisher.publish_namespace(namespace.clone()));
        assert!(futures::poll!(announcing.as_mut()).is_pending());
        client.context().namespace_steps.pass();
        let failed = within(failing).await;
        // Before `announcing` records under the same Request ID.
        assert!(!client.publishes_namespace(&TrackNamespace::from(["none"])));
        let (announced, ()) =
            within(async { tokio::join!(announcing, accept_namespace(&server)) }).await;

        // Assert
        assert!(matches!(
            failed,
            Err(RequestFailure::NoNamespaceSubscription)
        ));
        announced.unwrap();
        assert!(client.publishes_namespace(&namespace));
    }

    #[tokio::test]
    async fn a_publish_unsubscribed_before_publish_returns_is_not_carried() {
        for version in DRAFTS {
            // Arrange: `publish` is not polled again once the PUBLISH is sent
            let (client, server) =
                connected_sessions_following_go_away("unsubscribed-before-recorded", version).await;
            let publisher = client.publisher();
            let mut publishing = Box::pin(publisher.publish(
                TrackNamespace::from(["live"]),
                "video".into(),
                PublishOption::default(),
            ));
            let SessionEvent::Publish(handler) =
                send_without_waiting(&mut publishing, &server).await
            else {
                panic!("{version:?}: expected PUBLISH");
            };
            let accepted = handler
                .ok(128, FilterType::LargestObject, true)
                .await
                .unwrap();
            server.subscriber().unsubscribe(&accepted).await.unwrap();
            let event = next_event(&client).await;

            // Act
            let published = within(publishing).await.unwrap();

            // Assert
            assert!(
                matches!(event, SessionEvent::Unsubscribe(_)),
                "{version:?}: {event:?}"
            );
            assert!(
                !client
                    .context()
                    .has_publish_subscription(published.logical_id()),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_dropped_unanswered_publish_keeps_the_next_one_under_its_request_id() {
        // Arrange: a PUBLISH that was not sent, and the next under its ID
        let (client, _server) =
            connected_sessions_following_go_away("reused-publish-id", Version::Draft18).await;
        let request_id = LogicalRequestId::new(0);
        let unsent = client.context().unanswered_publish(request_id);
        let sent = client.context().unanswered_publish(request_id);

        // Act
        drop(unsent);
        sent.record(PublishSubscription {
            track_namespace: TrackNamespace::from(["live"]),
            track_name: "video".into(),
            option: PublishOption::default(),
            largest: None,
            targets: watch::Sender::new(Vec::new()),
        });

        // Assert
        assert!(client.context().has_publish_subscription(request_id));
    }

    async fn carried_namespaces_empty(session: &SessionContext) {
        loop {
            let carried = session
                .read_carried()
                .await
                .unwrap()
                .update(|carried| carried.published_namespaces().is_empty());
            if carried {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn pending_publish_namespace_is_accepted_by_publish_namespace_ok() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("publisher-pending-publish-namespace", version).await;
            let pending = tokio::time::timeout(
                WAIT_TIMEOUT,
                client
                    .publisher()
                    .begin_publish_namespace(TrackNamespace::from(["a", "b"])),
            )
            .await
            .expect("sending PUBLISH_NAMESPACE should not wait for the answer")
            .unwrap();
            let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
                panic!("expected PUBLISH_NAMESPACE from the client");
            };

            // Act
            handler.ok().await.unwrap();

            // Assert
            tokio::time::timeout(WAIT_TIMEOUT, pending.accepted())
                .await
                .expect("PUBLISH_NAMESPACE_OK should resolve the pending request")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn publish_namespace_done_reaches_the_peer_as_publish_namespace_done() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("publisher-publish-namespace-done", version).await;
            let publisher = client.publisher();
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(TrackNamespace::from(["live", "room"])),
                    accept_namespace(&server)
                )
            })
            .await;
            announced.unwrap();

            // Act
            publisher
                .publish_namespace_done(TrackNamespace::from(["live", "room"]))
                .await
                .unwrap();
            let event = next_event(&server).await;

            // Assert
            let SessionEvent::PublishNamespaceDone(done) = event else {
                panic!("expected PUBLISH_NAMESPACE_DONE, got {event:?}");
            };
            assert_eq!(done.track_namespace, TrackNamespace::from(["live", "room"]));
        }
    }

    #[tokio::test]
    async fn publish_namespace_done_names_its_request_on_draft18_only() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("publisher-publish-namespace-done-request-id", version).await;
            let publisher = client.publisher();
            let (announced, handler) = within(async {
                tokio::join!(
                    publisher.publish_namespace(TrackNamespace::from(["live", "room"])),
                    async {
                        let SessionEvent::PublishNamespace(handler) = next_event(&server).await
                        else {
                            panic!("expected PUBLISH_NAMESPACE");
                        };
                        handler.ok().await.unwrap();
                        handler
                    }
                )
            })
            .await;
            announced.unwrap();

            // Act
            publisher
                .publish_namespace_done(TrackNamespace::from(["live", "room"]))
                .await
                .unwrap();
            let event = next_event(&server).await;

            // Assert: draft-14's PUBLISH_NAMESPACE_DONE carries only the namespace
            let SessionEvent::PublishNamespaceDone(done) = event else {
                panic!("expected PUBLISH_NAMESPACE_DONE, got {event:?}");
            };
            let expected = match version {
                Version::Draft14 => None,
                Version::Draft18 => Some(handler.request_id()),
            };
            assert_eq!(done.request_id, expected);
        }
    }

    #[tokio::test]
    async fn publish_namespace_ok_is_logged_with_the_request_id_of_the_span() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) =
            spawn_connected_native_sessions("publisher-publish-namespace-ok-log").await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["a", "b"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };

        // Act
        handler.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Assert
        let logged = telemetry.events("PUBLISH_NAMESPACE_OK received");
        let spans = telemetry.closed_spans("moqt.publisher.publish_namespace");
        assert_eq!(logged.len(), 1);
        assert_eq!(spans.len(), 1);
        assert!(spans[0].field("request_id").is_some());
        assert_eq!(spans[0].field("request_id"), logged[0].field("request_id"));
        assert_eq!(logged[0].field("track_namespace"), Some("a-b"));
    }

    #[tokio::test]
    async fn a_publish_namespace_withdrawn_before_its_answer_fails_as_withdrawn() {
        // Arrange: a draft-18 session that waits for a migration after a lost connection
        let (client, server) =
            spawn_connected_draft18_sessions_following_go_away("publisher-withdrawn-unanswered")
                .await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["live", "room"]))
                .await
        });
        let SessionEvent::PublishNamespace(_unanswered) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };

        // Act
        client
            .publisher()
            .publish_namespace_done(TrackNamespace::from(["live", "room"]))
            .await
            .unwrap();
        let announced = within(request).await.unwrap();

        // Assert
        assert!(
            matches!(announced, Err(RequestFailure::Withdrawn)),
            "{announced:?}"
        );
    }

    #[tokio::test]
    async fn publish_namespace_cancel_reaches_the_peer_with_its_code_and_reason() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("publisher-namespace-cancel").await;

        // Act
        client
            .publisher()
            .publish_namespace_cancel(
                TrackNamespace::from(["live", "room"]),
                RequestErrorCode::Uninterested,
                "moved".to_string(),
            )
            .await
            .unwrap();

        // Assert
        let SessionEvent::PublishNamespaceCancel(cancel) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE_CANCEL from the client");
        };
        assert_eq!(
            cancel.track_namespace(),
            &TrackNamespace::from(["live", "room"])
        );
        assert_eq!(cancel.error_code(), RequestErrorCode::Uninterested);
        assert_eq!(cancel.error_reason(), "moved");
    }

    async fn pending_publish(
        client: &Session,
        server: &Session,
        track_name: &str,
    ) -> (
        JoinHandle<Result<Subscription, RequestFailure>>,
        PublishHandler,
    ) {
        let publisher = client.publisher();
        let track_name = track_name.to_string();
        let request = tokio::spawn(async move {
            publisher
                .publish(
                    TrackNamespace::from(["ns"]),
                    TrackName::from(track_name),
                    PublishOption::default(),
                )
                .await
        });
        let SessionEvent::Publish(handler) = next_event(server).await else {
            panic!("expected PUBLISH from the client");
        };
        (request, handler)
    }

    async fn active_publish(
        client: &Session,
        server: &Session,
        track_name: &str,
    ) -> (Subscription, Subscription) {
        let (request, handler) = pending_publish(client, server, track_name).await;
        handler.accept_data_receiver().await;
        let accepted = handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .unwrap();
        (within(request).await.unwrap().unwrap(), accepted)
    }

    #[tokio::test]
    async fn cancelled_publish_sends_done_for_late_ok_and_allows_later_publish() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("publish-cancel-late-ok", version).await;
            let (request, handler) = pending_publish(&client, &server, "cancelled").await;
            let expected = object_with_extensions();

            // Act
            request.abort();
            let cancelled = request.await.unwrap_err();
            let (done, received) = within(async {
                handler
                    .ok(128, FilterType::LargestObject, true)
                    .await
                    .unwrap();
                let SessionEvent::PublishDone(done) = next_event(&server).await else {
                    panic!("expected PUBLISH_DONE after the late PUBLISH_OK");
                };
                let (published, accepted) = active_publish(&client, &server, "later").await;
                send_subgroup_object(&client, &published, &expected).await;
                let mut receiver = first_subgroup_stream(&server, &accepted).await;
                let received = read_subgroup_objects(&mut receiver).await;
                (done, received)
            })
            .await;

            // Assert
            assert!(cancelled.is_cancelled());
            assert_eq!(done.request_id(), handler.request_id);
            assert_eq!(done.status_code(), PublishDoneCode::InternalError);
            assert_eq!(done.stream_count(), 0);
            assert_eq!(received, vec![expected]);
        }
    }

    #[tokio::test]
    async fn publish_dropped_after_its_publish_ok_arrived_sends_publish_done() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("publish-drop-after-ok").await;
        let publisher = client.publisher();
        let mut request = Box::pin(publisher.publish(
            TrackNamespace::from(["ns"]),
            TrackName::from("track"),
            PublishOption::default(),
        ));
        let SessionEvent::Publish(handler) = send_without_waiting(&mut request, &server).await
        else {
            panic!("expected PUBLISH from the client");
        };
        handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .unwrap();
        wait_for_control_delivery(&server, &client).await;

        // Act
        drop(request);
        let event = next_event(&server).await;

        // Assert
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.request_id(), handler.request_id);
        assert_eq!(done.stream_count(), 0);
    }

    #[tokio::test]
    async fn publish_done_reaches_the_other_targets_after_one_send_fails() {
        // Arrange: the first target names a request stream that is gone
        let (client, server) =
            connected_sessions("publish-done-failed-target", Version::Draft18).await;
        let (published, accepted) = within(active_publish(&client, &server, "track")).await;
        let connection = client.context().connection();
        let target = |request_id| PublishSubscriptionTarget {
            connection: Arc::downgrade(&connection),
            track_alias: WireTrackAlias::new(published.track_alias()),
            publish_ok: PublishOk {
                request_id,
                forward: true,
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                filter_type: FilterType::LargestObject,
                delivery_timeout: None,
                new_group_request: None,
            },
            content_exists: ContentExists::False,
        };
        let unanswered = client.context().unanswered_publish(published.logical_id());
        unanswered.record(PublishSubscription {
            track_namespace: published.track_namespace().clone(),
            track_name: published.track_name().clone(),
            option: PublishOption::default(),
            largest: None,
            targets: watch::Sender::new(vec![target(1_000), target(published.request_id())]),
        });

        // Act
        let sent = client
            .publisher()
            .publish_done(&published, PublishDoneCode::TrackEnded, 0, String::new())
            .await;
        let event = next_event(&server).await;

        // Assert
        assert!(sent.is_err());
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.request_id(), accepted.request_id());
    }

    #[tokio::test]
    async fn publish_namespace_done_reaches_the_other_connection_after_one_send_fails() {
        // Arrange: a client on two connections, as while it follows a GOAWAY
        let (client, server) = in_memory_draft18_sessions().await;
        let (next, next_server, gate) =
            in_memory_draft18_sessions_deferring(DeferredSendKind::FailedReset).await;
        let namespace = TrackNamespace::from(["ns"]);
        for (client, server) in [(&client, &server), (&next, &next_server)] {
            let publisher = client.publisher();
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(server)
                )
            })
            .await;
            announced.unwrap();
        }
        client.context().move_to(next.context().connection());
        gate.open();

        // Act
        let done = client.publisher().publish_namespace_done(namespace).await;
        let event = next_event(&server).await;

        // Assert
        assert!(done.is_err());
        assert!(
            matches!(event, SessionEvent::PublishNamespaceDone(_)),
            "expected PUBLISH_NAMESPACE_DONE, got {event:?}"
        );
    }

    #[tokio::test]
    async fn publish_done_ends_only_its_subscription() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("publish-done-isolation", version).await;
            let (ended, ended_peer) = within(active_publish(&client, &server, "ended")).await;
            let (kept, kept_peer) = within(active_publish(&client, &server, "kept")).await;
            let mut ended_reader = server.subscriber().track_reader(&ended_peer);
            let before = object_with_extensions();
            let after = Object {
                location: Location {
                    group_id: before.location.group_id + 1,
                    object_id: 0,
                },
                payload: Bytes::from_static(b"after the other subscription ended"),
                ..object_with_extensions()
            };
            within(send_subgroup_object(&client, &kept, &before)).await;
            let mut streams = within(data_receiver(&server, &kept_peer)).await;
            let mut first_receiver = within(next_subgroup(&mut streams)).await;
            let received_before = within(read_subgroup_objects(&mut first_receiver)).await;

            // Act
            let done = within(async {
                client
                    .publisher()
                    .publish_done(
                        &ended,
                        PublishDoneCode::TrackEnded,
                        0,
                        "finished".to_string(),
                    )
                    .await
                    .unwrap();
                let SessionEvent::PublishDone(done) = next_event(&server).await else {
                    panic!("expected PUBLISH_DONE for the ended subscription");
                };
                done
            })
            .await;
            tokio::time::pause();
            let ended_object = tokio::time::timeout(
                PUBLISH_DONE_GRACE_PERIOD + HANDSHAKE_TIMEOUT,
                ended_reader.next_object(),
            )
            .await
            .expect("the ended track closes after the grace period")
            .unwrap();
            tokio::time::resume();
            let received_after = within(async {
                send_subgroup_object(&client, &kept, &after).await;
                let mut receiver = next_subgroup(&mut streams).await;
                read_subgroup_objects(&mut receiver).await
            })
            .await;

            // Assert
            assert_eq!(done.request_id(), ended_peer.request_id());
            assert_ne!(done.request_id(), kept_peer.request_id());
            assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
            assert_eq!(done.stream_count(), 0);
            assert_eq!(done.error_reason(), "finished");
            assert!(ended_object.is_none(), "{ended_object:?}");
            assert_eq!(received_before, vec![before]);
            assert_eq!(received_after, vec![after]);
        }
    }

    #[tokio::test]
    async fn reverse_publish_responses_keep_metadata_and_objects_with_their_requests() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("publish-response-order", version).await;
            let (first_request, first_handler) = pending_publish(&client, &server, "first").await;
            let (second_request, second_handler) =
                pending_publish(&client, &server, "second").await;
            first_handler.accept_data_receiver().await;
            second_handler.accept_data_receiver().await;
            let first_object = Object {
                payload: Bytes::from_static(b"first subscription"),
                ..object_with_extensions()
            };
            let second_object = Object {
                payload: Bytes::from_static(b"second subscription"),
                ..object_with_extensions()
            };

            // Act
            let (first, second, first_peer, second_peer, first_received, second_received) =
                within(async {
                    let second_peer = second_handler
                        .ok(17, FilterType::NextGroupStart, true)
                        .await
                        .unwrap();
                    let second = second_request.await.unwrap().unwrap();
                    let first_peer = first_handler
                        .ok(241, FilterType::LargestObject, true)
                        .await
                        .unwrap();
                    let first = first_request.await.unwrap().unwrap();
                    send_subgroup_object(&client, &second, &second_object).await;
                    send_subgroup_object(&client, &first, &first_object).await;
                    let mut first_receiver = first_subgroup_stream(&server, &first_peer).await;
                    let first_received = read_subgroup_objects(&mut first_receiver).await;
                    let mut second_receiver = first_subgroup_stream(&server, &second_peer).await;
                    let second_received = read_subgroup_objects(&mut second_receiver).await;
                    (
                        first,
                        second,
                        first_peer,
                        second_peer,
                        first_received,
                        second_received,
                    )
                })
                .await;

            // Assert
            assert_eq!(first.request_id(), first_handler.request_id);
            assert_eq!(second.request_id(), second_handler.request_id);
            assert_ne!(first.request_id(), second.request_id());
            assert_eq!(first.track_alias(), first_handler.track_alias);
            assert_eq!(second.track_alias(), second_handler.track_alias);
            assert_ne!(first.track_alias(), second.track_alias());
            assert_eq!(first.track_name(), "first");
            assert_eq!(second.track_name(), "second");
            assert_eq!(first.subscriber_priority(), 241);
            assert_eq!(second.subscriber_priority(), 17);
            assert_eq!(first.filter_type(), FilterType::LargestObject);
            assert_eq!(second.filter_type(), FilterType::NextGroupStart);
            assert_eq!(first_peer.track_alias(), first.track_alias());
            assert_eq!(second_peer.track_alias(), second.track_alias());
            assert_eq!(first_received, vec![first_object]);
            assert_eq!(second_received, vec![second_object]);
        }
    }

    #[tokio::test]
    async fn publish_span_records_request_id_and_outcome() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("publisher-span-ok").await;

        // Act
        active_publish(&client, &server, "span").await;

        // Assert
        let logged = telemetry.events("PUBLISH_OK received");
        let spans = telemetry.closed_spans("moqt.publisher.publish");
        assert_eq!(logged.len(), 1);
        assert_eq!(spans.len(), 1);
        assert!(spans[0].field("request_id").is_some());
        assert_eq!(spans[0].field("request_id"), logged[0].field("request_id"));
        assert_eq!(spans[0].field("outcome"), Some("ok"));
    }

    async fn served_while_publish_done_is_unwritten(
        client: &Session,
        subscription: &Subscription,
    ) -> bool {
        let connection = client.context().connection();
        let held = connection.control.hold_draft14_send_stream().await;
        let publisher = client.publisher();
        let mut done = Box::pin(publisher.publish_done(
            subscription,
            PublishDoneCode::TrackEnded,
            0,
            String::new(),
        ));
        assert!((&mut done).now_or_never().is_none());
        let served = client.context().serves_on(&connection);
        drop(held);
        within(done).await.unwrap();
        served
    }

    #[tokio::test]
    async fn a_served_subscribe_holds_its_connection_until_publish_done_is_written() {
        // Arrange
        let (client, server) =
            connected_sessions_following_go_away("publish-done-served", Version::Draft14).await;
        let mut subscriber = server.subscriber();
        let (_, served) = tokio::join!(
            subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                TrackName::from("track"),
                SubscribeOption::default()
            ),
            async {
                let SessionEvent::Subscribe(handler) = next_event(&client).await else {
                    panic!("expected SUBSCRIBE from the server");
                };
                let track_alias = handler
                    .ok(Duration::ZERO, ContentExists::False)
                    .await
                    .unwrap();
                handler.into_subscription(track_alias)
            }
        );

        // Act
        let served_unwritten = served_while_publish_done_is_unwritten(&client, &served).await;

        // Assert: a migration cannot close the connection before PUBLISH_DONE reaches it
        assert!(served_unwritten);
        assert!(!client.context().serves_on(&client.context().connection()));
    }

    #[tokio::test]
    async fn a_publish_subscription_holds_its_connection_until_publish_done_is_written() {
        // Arrange
        let (client, server) =
            connected_sessions_following_go_away("publish-done-published", Version::Draft14).await;
        let (published, _) = within(active_publish(&client, &server, "track")).await;

        // Act
        let served_unwritten = served_while_publish_done_is_unwritten(&client, &published).await;

        // Assert: a migration cannot close the connection before PUBLISH_DONE reaches it
        assert!(served_unwritten);
        assert!(!client.context().serves_on(&client.context().connection()));
    }

    #[tokio::test]
    async fn a_fetch_response_stream_takes_stream_credit_ahead_of_a_queued_subgroup() {
        // Arrange: the client publishes the track and serves the FETCH
        let (client, server, gate) = in_memory_draft18_sessions_gating_open_uni(1024).await;
        let track = published_track_between(client, server).await;
        let end = location(1, 0);
        let mut subscriber = track.server.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    location(0, 0),
                    end,
                    FetchOption::default(),
                )
                .await
        });
        let SessionEvent::Fetch(handler) = next_event(&track.client).await else {
            panic!("expected FETCH from the server");
        };
        within(handler.ok(false, end)).await.unwrap();
        within(request).await.unwrap().unwrap();

        gate.drain().await;
        let publisher = track.client.publisher();
        let factory = publisher.create_stream(&track.published);
        let mut subgroup = pin!(factory.next(StreamPriority::NEUTRAL));
        assert!(futures::poll!(&mut subgroup).is_pending());
        let mut fetch = pin!(publisher.create_fetch_stream(handler.request_id));
        assert!(futures::poll!(&mut fetch).is_pending());

        // Act
        gate.add_permits(1);
        within(fetch.as_mut()).await.unwrap();

        // Assert: the FETCH took the only stream credit; the queued subgroup waits
        assert!(futures::poll!(&mut subgroup).is_pending());

        // Act / Assert: the next credit opens the subgroup
        gate.add_permits(1);
        within(subgroup).await.unwrap();
    }
}
