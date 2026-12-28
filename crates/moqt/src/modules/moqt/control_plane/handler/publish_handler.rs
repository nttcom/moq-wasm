use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::moqt::version::{OutgoingResponse, RequestSummary};
use std::{sync::Arc, time::Duration};

use crate::{
    LastSubscribeUpdate, PublisherInitiatedSubscription, Subscription, SubscriptionEnd,
    TrackProperties,
    modules::{
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::content_exists::ContentExists, publish::Publish,
                    publish_ok::PublishOk,
                },
                control_messages::wire_millis,
                error_codes::{RequestErrorCode, RequestKind},
                handler::response_guard::ResponseGuard,
            },
            domains::{
                connection::{
                    Connection, LogicalRequestId, LogicalTrackAlias, ServedRequest, WireRequestId,
                    WireTrackAlias,
                },
                session_context::SessionContext,
            },
        },
        transport::transport_send_stream::TransportSendError,
    },
    object::GroupOrder,
    subscribe::FilterType,
};

#[derive(Debug, Clone)]
pub struct PublishHandler {
    session_context: Arc<SessionContext>,
    pub request_id: u64,
    pub track_namespace: TrackNamespace,
    pub track_name: TrackName,
    pub track_alias: u64,
    wire_track_alias: WireTrackAlias,
    pub group_order: GroupOrder,
    pub content_exists: ContentExists,
    pub forward: bool,
    pub track_properties: TrackProperties,
    pub delivery_timeout: Option<Duration>,
    /// Sent in PUBLISH_OK (draft-18 §10.2.13); not sent on draft-14 or for a
    /// track without DYNAMIC_GROUPS.
    pub new_group_request: Option<u64>,
    trace_context: Option<TraceContext>,
    guard: ResponseGuard,
    /// Registered when the PUBLISH is read, since the publisher may send
    /// PUBLISH_DONE before the PUBLISH_OK.
    end: SubscriptionEnd,
}

impl PublishHandler {
    pub fn trace_context(&self) -> Option<&TraceContext> {
        self.trace_context.as_ref()
    }

    pub(crate) fn new(
        session_context: Arc<SessionContext>,
        connection: Arc<Connection>,
        publish_message: Publish,
    ) -> Self {
        let guard = ResponseGuard::new(
            connection,
            RequestSummary::new(
                RequestKind::Publish,
                WireRequestId::new(publish_message.request_id),
                Some(&publish_message.track_namespace_tuple),
                Some(&publish_message.track_name),
            ),
        );
        let request_id = guard.connection().register_request(guard.request_id());
        let wire_track_alias = WireTrackAlias::new(publish_message.track_alias);
        let track_alias = guard
            .connection()
            .assign_peer_track_alias(wire_track_alias)
            .get();
        let end = session_context
            .event_sender
            .subscription_ends()
            .register(request_id);
        let request_id = request_id.get();
        Self {
            session_context,
            guard,
            end,
            request_id,
            wire_track_alias,
            track_namespace: publish_message.track_namespace_tuple,
            track_name: publish_message.track_name,
            track_alias,
            group_order: publish_message
                .track_properties
                .group_order()
                .unwrap_or(GroupOrder::Ascending),
            content_exists: publish_message.content_exists,
            forward: publish_message.forward,
            track_properties: publish_message.track_properties,
            trace_context: publish_message.trace_context,
            delivery_timeout: None,
            new_group_request: None,
        }
    }

    /// `forward` is the Forward State the subscription starts in, which need
    /// not be the one the PUBLISH asked for (draft-18 §5.1).
    pub async fn ok(
        &self,
        subscriber_priority: u8,
        filter_type: FilterType,
        forward: bool,
    ) -> Result<Subscription, TransportSendError> {
        let new_group_request = self
            .new_group_request
            .filter(|_| self.track_properties.dynamic_groups());
        let publish_ok = PublishOk {
            request_id: self.guard.request_id().get(),
            forward,
            subscriber_priority,
            group_order: self.group_order,
            filter_type,
            delivery_timeout: self.delivery_timeout.map(wire_millis),
            new_group_request,
        };
        self.guard
            .accept(OutgoingResponse::PublishOk(publish_ok))
            .await?;
        if self.session_context.follows_go_away() {
            self.guard.connection().serve(
                LogicalRequestId::new(self.request_id),
                ServedRequest::Publish,
            );
        }

        Ok(Subscription::PublisherInitiated(
            PublisherInitiatedSubscription {
                request_id: self.request_id,
                track_namespace: self.track_namespace.clone(),
                track_name: self.track_name.clone(),
                track_alias: self.track_alias,
                group_order: self.group_order,
                content_exists: self.content_exists,
                subscriber_priority,
                forward,
                filter_type,
                delivery_timeout: self.delivery_timeout,
                new_group_request,
                track_properties: self.track_properties.clone(),
                last_update: LastSubscribeUpdate::default(),
                end: self.end.clone(),
            },
        ))
    }

    pub async fn accept_data_receiver(&self) {
        if let Err(code) = self
            .session_context
            .install_data_receiver(
                self.guard.connection(),
                self.guard.request_id(),
                self.wire_track_alias,
                LogicalTrackAlias::new(self.track_alias),
            )
            .await
        {
            tracing::error!(
                track_alias = self.track_alias,
                "PUBLISH reused an in-use track alias; closing session"
            );
            self.guard
                .connection()
                .close_with_error(code, "PUBLISH reused an in-use track alias");
            return;
        }
        tracing::debug!(
            track_alias = self.track_alias,
            "publish handler registered incoming object receiver"
        );
    }

    pub async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.session_context
            .cancel_unclaimed_track_alias(self.guard.connection(), self.wire_track_alias)
            .await;
        self.guard.reject(code, reason_phrase).await
    }
}

#[cfg(test)]
mod tests {
    use crate::{TrackName, TrackNamespace};
    use tokio::sync::mpsc::error::TryRecvError;

    use crate::publish::{PublishDoneCode, PublishOption};
    use crate::subscribe::FilterType;
    use crate::{RequestErrorCode, Subscription, TrackProperties, Version};
    use crate::{
        SessionEvent,
        modules::{
            moqt::{
                domains::connection::{IncomingObjectNotification, WireRequestId},
                version::Notification,
            },
            test_support::{
                DRAFTS, connected_sessions, next_event, notify_datagram,
                register_and_take_data_receiver, spawn_connected_native_sessions, within,
            },
        },
    };

    const OTHER_REQUEST_ID: u64 = 99;

    #[tokio::test]
    async fn publish_hands_its_max_cache_duration_to_both_subscriptions() {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("publish-handler-max-cache-duration").await;
        let request = tokio::spawn(async move {
            client
                .publisher()
                .publish(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    PublishOption {
                        track_properties: {
                            let mut properties = TrackProperties::default();
                            properties.set_max_cache_duration(Some(2_000));
                            properties
                        },
                        ..PublishOption::default()
                    },
                )
                .await
        });
        let SessionEvent::Publish(handler) = next_event(&server).await else {
            panic!("expected PUBLISH from the client");
        };

        // Act
        let accepted = handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .unwrap();

        // Assert
        assert_eq!(handler.track_properties.max_cache_duration(), Some(2_000));
        assert_eq!(
            accepted.track_properties().max_cache_duration(),
            Some(2_000)
        );
        let published = request.await.unwrap().unwrap();
        assert_eq!(
            published.track_properties().max_cache_duration(),
            Some(2_000)
        );
    }

    #[tokio::test]
    async fn publish_ok_sets_the_forward_state_of_both_subscriptions() {
        // Arrange: the PUBLISH asks for Forward State 1
        let (client, server) = spawn_connected_native_sessions("publish-handler-forward").await;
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
        let accepted = handler
            .ok(128, FilterType::LargestObject, false)
            .await
            .unwrap();

        // Assert
        let published = request.await.unwrap().unwrap();
        assert!(handler.forward);
        assert!(
            matches!(accepted, Subscription::PublisherInitiated(accepted) if !accepted.forward)
        );
        assert!(
            matches!(published, Subscription::PublisherInitiated(published) if !published.forward)
        );
    }

    #[tokio::test]
    async fn an_accepted_publish_s_publish_done_ends_its_subscription() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("publish-handler-done", version).await;
            let publisher = client.publisher();
            let (published, accepted) = tokio::join!(
                publisher.publish(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    PublishOption::default(),
                ),
                async {
                    let SessionEvent::Publish(handler) = next_event(&server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    handler.ok(128, FilterType::LargestObject, true).await
                }
            );

            // Act
            publisher
                .publish_done(
                    &published.unwrap(),
                    PublishDoneCode::TrackEnded,
                    0,
                    String::new(),
                )
                .await
                .unwrap();
            let done = within(accepted.unwrap().done()).await;

            // Assert
            assert_eq!(
                done.map(|done| done.status_code()),
                Some(PublishDoneCode::TrackEnded),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_publish_done_read_before_the_publish_ok_ends_the_subscription() {
        // Arrange: draft-14 only, since on draft-18 the sender of PUBLISH_DONE stops reading the request stream, so `ok` can fail
        let (client, server) =
            connected_sessions("publish-handler-early-done", Version::Draft14).await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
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
        client
            .context()
            .connection()
            .control
            .notify(Notification::PublishDone {
                request_id: WireRequestId::new(handler.request_id),
                code: PublishDoneCode::TrackEnded,
                stream_count: 0,
                reason: String::new(),
            })
            .await
            .unwrap();
        let SessionEvent::PublishDone(_) = next_event(&server).await else {
            panic!("expected PUBLISH_DONE");
        };

        // Act
        let accepted = handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .unwrap();
        let done = within(accepted.done()).await;

        // Assert
        assert_eq!(
            done.map(|done| done.status_code()),
            Some(PublishDoneCode::TrackEnded)
        );
        request.abort();
    }

    #[tokio::test]
    async fn exposes_the_track_namespace_fields_as_sent() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("publish-handler-namespace").await;
        let request = tokio::spawn(async move {
            client
                .publisher()
                .publish(
                    TrackNamespace::from(["a", "b", "c"]),
                    TrackName::from("track"),
                    PublishOption::default(),
                )
                .await
        });

        // Act
        let SessionEvent::Publish(handler) = next_event(&server).await else {
            panic!("expected PUBLISH from the client");
        };

        // Assert
        assert_eq!(
            handler.track_namespace,
            TrackNamespace::from(["a", "b", "c"])
        );
        request.abort();
    }

    #[tokio::test]
    async fn publish_error_drops_the_objects_buffered_for_its_track_alias() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("publish-handler-error-buffer", version).await;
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
            let context = server.subscriber().session;
            notify_datagram(&context, handler.track_alias).await;

            // Act
            handler
                .error(RequestErrorCode::InternalError, "uninterested".to_string())
                .await
                .unwrap();
            let notification = notify_datagram(&context, handler.track_alias).await;

            // Assert
            assert!(
                matches!(notification, IncomingObjectNotification::Discarded),
                "{notification:?}"
            );
            let mut receiver =
                register_and_take_data_receiver(&context, OTHER_REQUEST_ID, handler.track_alias)
                    .await;
            let received = receiver.try_recv();
            assert!(
                matches!(&received, Err(TryRecvError::Empty)),
                "{received:?}"
            );
            request.abort();
        }
    }
}
