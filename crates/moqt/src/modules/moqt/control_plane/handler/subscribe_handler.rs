use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::moqt::version::draft18::served_fill::{Fill, PendingFill};
use crate::modules::moqt::version::{OutgoingResponse, RequestSummary};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use crate::{
    Redirect, SubscriberInitiatedSubscription, Subscription, TrackProperties,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                parameters::content_exists::ContentExists, subscribe::Subscribe,
                subscribe_ok::SubscribeOk,
            },
            error_codes::{RequestErrorCode, RequestKind},
            handler::response_guard::ResponseGuard,
        },
        domains::{
            connection::{Connection, LogicalId, ServedRequest},
            session_context::SessionContext,
        },
    },
    modules::transport::transport_send_stream::TransportSendError,
    object::{GroupOrder, Location},
    subscribe::{FilterType, RangeFilters},
};

#[derive(Debug, Clone)]
pub struct SubscribeHandler {
    pub(crate) session_context: Arc<SessionContext>,
    request_id: u64,
    pub track_namespace: TrackNamespace,
    pub track_name: TrackName,
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub forward: bool,
    pub filter_type: FilterType,
    /// The SUBSCRIBE's NEW_GROUP_REQUEST (draft-18 §10.2.13): the largest
    /// Group ID the subscriber knows plus 1, 0 when it knows none.
    pub new_group_request: Option<u64>,
    /// The SUBSCRIBE's DELIVERY TIMEOUT in milliseconds (draft-14 §9.2.1.2,
    /// draft-18 §10.2.4 OBJECT_DELIVERY_TIMEOUT).
    pub delivery_timeout: Option<u64>,
    pub(crate) rendezvous_timeout: Option<u64>,
    /// The SUBSCRIBE's Range Filters (draft-23 §3.3.2), within this side's
    /// `max_filter_ranges`. The application applies them.
    pub range_filters: RangeFilters,
    /// Sent in the SUBSCRIBE_OK.
    pub track_properties: TrackProperties,
    trace_context: Option<TraceContext>,
    guard: ResponseGuard,
    served: Option<Arc<ServedSubscribe>>,
    /// Boxed to keep `SessionEvent` small.
    fill: Option<Box<PendingFill>>,
}

#[derive(Debug)]
struct ServedSubscribe {
    session_context: Arc<SessionContext>,
    connection: Arc<Connection>,
    request_id: LogicalId,
    accepted: AtomicBool,
}

impl ServedSubscribe {
    fn refused(&self) {
        if !self.accepted.load(Ordering::SeqCst) {
            self.connection.stop_serving(self.request_id);
            self.session_context.note_served_changed();
        }
    }
}

impl Drop for ServedSubscribe {
    fn drop(&mut self) {
        self.refused();
    }
}

impl SubscribeHandler {
    pub fn trace_context(&self) -> Option<&TraceContext> {
        self.trace_context.as_ref()
    }

    /// The SUBSCRIBE's RENDEZVOUS_TIMEOUT (draft-18 §10.2.6), which asks a
    /// relay to hold the subscription for a publisher to appear. `None` when
    /// the subscriber sent none, always so on draft-14; absent means 0.
    pub fn rendezvous_timeout(&self) -> Option<Duration> {
        self.rendezvous_timeout.map(Duration::from_millis)
    }

    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn new(
        session_context: Arc<SessionContext>,
        connection: Arc<Connection>,
        subscribe_message: Subscribe,
    ) -> Self {
        let guard = ResponseGuard::new(
            connection,
            RequestSummary::new(
                RequestKind::Subscribe,
                subscribe_message.request_id,
                Some(&subscribe_message.track_namespace),
                Some(&subscribe_message.track_name),
            ),
        );
        let request_id = guard
            .connection()
            .register_request(subscribe_message.request_id);
        let served = session_context.follows_go_away().then(|| {
            guard
                .connection()
                .serve(request_id, ServedRequest::Subscribe);
            Arc::new(ServedSubscribe {
                session_context: session_context.clone(),
                connection: guard.connection().clone(),
                request_id,
                accepted: AtomicBool::new(false),
            })
        });
        Self {
            served,
            session_context,
            guard,
            request_id: request_id.get(),
            track_namespace: subscribe_message.track_namespace,
            track_name: subscribe_message.track_name,
            subscriber_priority: subscribe_message.subscriber_priority,
            group_order: subscribe_message.group_order,
            forward: subscribe_message.forward,
            filter_type: subscribe_message.filter_type,
            new_group_request: subscribe_message.new_group_request,
            delivery_timeout: subscribe_message.delivery_timeout,
            rendezvous_timeout: subscribe_message.rendezvous_timeout,
            range_filters: subscribe_message.range_filters,
            track_properties: TrackProperties::default(),
            trace_context: subscribe_message.trace_context,
            fill: None,
        }
    }

    pub(crate) fn with_fill(self, fill: Option<PendingFill>) -> Self {
        Self {
            fill: fill.map(Box::new),
            ..self
        }
    }

    /// The fill the SUBSCRIBE's FILL_PARAMETERS ask for (draft-23 §3.4), on a
    /// track whose Largest Object is `largest`. Open it with
    /// `Publisher::create_fetch_stream(fill.request_id)` once the SUBSCRIBE is
    /// accepted, and reset that stream if the range cannot be served. `None`
    /// without FILL_PARAMETERS, on a paused subscription and for an empty
    /// range, which open no stream. A fill counts against the subscription's
    /// open fills until this handler and its clones are dropped without
    /// having taken it, or its stream ends.
    pub fn fill(&self, largest: Option<Location>) -> Option<Fill> {
        self.fill.as_ref()?.resolve(self.request_id, largest)
    }

    /// Returns the track alias to pass to `into_subscription`. Fails like
    /// `ok_with_track_alias`.
    pub async fn ok(&self, expires: u64, content_exists: ContentExists) -> anyhow::Result<u64> {
        let track_alias = self.allocate_track_alias();
        self.ok_with_track_alias(track_alias, expires, content_exists)
            .await?;
        Ok(track_alias)
    }

    /// `track_alias` comes from this handler's `allocate_track_alias`. Fails
    /// when SUBSCRIBE_OK cannot be sent, or when `track_properties` hold a
    /// Mandatory Track Property the peer's draft does not understand: the
    /// SUBSCRIBE is then refused with UNSUPPORTED_EXTENSION, NOT_SUPPORTED
    /// on draft-14 (draft-18 §2.5.1).
    pub async fn ok_with_track_alias(
        &self,
        track_alias: u64,
        expires: u64,
        content_exists: ContentExists,
    ) -> anyhow::Result<()> {
        let answered = self.send_ok(track_alias, expires, content_exists).await;
        if let Some(served) = &self.served {
            match answered {
                Ok(()) => served.accepted.store(true, Ordering::SeqCst),
                Err(_) => served.refused(),
            }
        }
        answered
    }

    async fn send_ok(
        &self,
        track_alias: u64,
        expires: u64,
        content_exists: ContentExists,
    ) -> anyhow::Result<()> {
        self.guard
            .refuse_unless_understood(&self.track_properties)
            .await?;
        let subscribe_ok = SubscribeOk {
            request_id: self.guard.request_id(),
            track_alias,
            expires,
            group_order: delivered_group_order(self.group_order, &self.track_properties),
            content_exists,
            track_properties: self.track_properties.clone(),
        };
        self.guard
            .accept(OutgoingResponse::SubscribeOk(subscribe_ok))
            .await?;
        Ok(())
    }

    /// Whether the subscriber's draft can be sent a track with
    /// `track_properties`; `ok*` refuses the SUBSCRIBE when it cannot
    /// (draft-18 §2.5.1).
    pub fn understands(&self, track_properties: &TrackProperties) -> bool {
        self.guard
            .connection()
            .control
            .version()
            .understands(track_properties)
    }

    /// The track alias to pass to `ok_with_track_alias` and `into_subscription`.
    /// No track served on another connection of the session has it.
    pub fn allocate_track_alias(&self) -> u64 {
        self.guard.connection().allocate_track_alias()
    }

    pub async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        let rejected = self.guard.reject(code, reason_phrase).await;
        if let Some(served) = &self.served {
            served.refused();
        }
        rejected
    }

    /// Rejects the SUBSCRIBE with REDIRECT (draft-18 §10.6.1), sending the
    /// requester to `redirect`; draft-14 has no REDIRECT and gets
    /// INTERNAL_ERROR. Answers at most once like `error`. A `redirect` this
    /// side may not send (see [`Redirect`]) or too long to encode is answered
    /// with INTERNAL_ERROR instead, returning `TransportSendError::Unencodable`.
    pub async fn redirect(
        &self,
        redirect: Redirect,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        let redirected = self.guard.redirect(redirect, reason_phrase).await;
        if let Some(served) = &self.served {
            served.refused();
        }
        redirected
    }

    /// Records that the subscriber cancelled this SUBSCRIBE before it was
    /// answered (UNSUBSCRIBE, or a reset request stream on draft-18 §3.3.2):
    /// `ok*` and `error` then send nothing, and dropping the handler sends no
    /// NOT_SUPPORTED.
    pub fn cancelled(&self) {
        self.guard.mark_responded();
        if let Some(served) = &self.served {
            served.refused();
        }
    }

    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Builds the subscription this handler represents. `track_alias` is the
    /// alias `ok` returned or the one passed to `ok_with_track_alias`.
    /// Receiving a SUBSCRIBE makes it subscriber-initiated.
    pub fn into_subscription(&self, track_alias: u64) -> Subscription {
        Subscription::SubscriberInitiated(SubscriberInitiatedSubscription::from_subscribe_handler(
            track_alias,
            self,
        ))
    }
}

pub(crate) fn delivered_group_order(
    requested: GroupOrder,
    track_properties: &TrackProperties,
) -> GroupOrder {
    match requested {
        GroupOrder::Publisher => track_properties
            .group_order()
            .unwrap_or(GroupOrder::Ascending),
        requested => requested,
    }
}

#[cfg(test)]
mod tests {
    use super::SubscribeHandler;
    use crate::subscribe::SubscribeOption;
    use crate::{
        Redirect, RequestErrorCode, RequestFailure, Session, SessionEvent, Version,
        modules::{
            moqt::{
                control_plane::control_messages::messages::unsubscribe::Unsubscribe,
                version::Notification,
            },
            test_support::{
                DRAFTS, capture_telemetry, connected_sessions,
                connected_sessions_following_go_away, mandatory_track_properties, next_event,
                spawn_connected_native_sessions, subscribe_requested,
            },
            transport::transport_send_stream::TransportSendError,
        },
        object::{ContentExists, GroupOrder},
    };
    use crate::{TrackName, TrackNamespace};

    fn redirect_target() -> Redirect {
        Redirect {
            connect_uri: "moqt://relay-b.example".to_string(),
            track_namespace: TrackNamespace::from(["live", "room-b"]),
            track_name: TrackName::from("video"),
        }
    }

    #[tokio::test]
    async fn a_redirected_subscribe_fails_with_the_target_on_draft18_only() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscribe-handler-redirect", version).await;
            let (request, handler) =
                subscribe_requested(&client, &server, SubscribeOption::default()).await;

            // Act
            let sent = handler
                .redirect(redirect_target(), "moved".to_string())
                .await;
            let failure = request.await.unwrap().unwrap_err();

            // Assert: draft-18 §10.6.1; draft-14 has no REDIRECT
            sent.unwrap();
            match version {
                Version::Draft14 => {
                    assert_eq!(failure.code(), RequestErrorCode::InternalError, "{failure}");
                    assert_eq!(failure.redirect(), None);
                }
                Version::Draft18 | Version::Draft23 => {
                    assert_eq!(failure.code(), RequestErrorCode::Redirect);
                    assert_eq!(failure.reason(), "moved");
                    assert_eq!(failure.redirect(), Some(&redirect_target()));
                }
            }
        }
    }

    #[tokio::test]
    async fn a_client_redirect_naming_a_connect_uri_is_answered_with_internal_error() {
        // Arrange
        let (client, server) =
            connected_sessions("subscribe-handler-client-redirect", Version::Draft18).await;
        let (request, handler) =
            subscribe_requested(&server, &client, SubscribeOption::default()).await;

        // Act
        let sent = handler
            .redirect(redirect_target(), "moved".to_string())
            .await;
        let failure = request.await.unwrap().unwrap_err();
        let (retried, retried_handler) =
            subscribe_requested(&server, &client, SubscribeOption::default()).await;
        retried_handler.ok(0, ContentExists::False).await.unwrap();

        // Assert: a server closes the session over a Connect URI (§10.6.1), so none goes out and the session stays open
        assert!(
            matches!(sent, Err(TransportSendError::Unencodable { .. })),
            "{sent:?}"
        );
        assert_eq!(failure.code(), RequestErrorCode::InternalError, "{failure}");
        retried.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_subscribe_dropped_unanswered_sends_nothing() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("subscribe-handler-cancelled").await;
        let _request = tokio::spawn(async move {
            client
                .subscriber()
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Act
        handler.cancelled();
        let late_ok = handler.ok(0, ContentExists::False).await;
        drop(handler);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Assert: neither the late answer nor the drop auto-reply is sent
        assert!(late_ok.is_ok());
        assert!(telemetry.events("SUBSCRIBE_OK sent").is_empty());
        assert!(telemetry.events("SUBSCRIBE_ERROR sent").is_empty());
    }

    #[tokio::test]
    async fn a_draft14_subscribe_ok_with_a_mandatory_track_property_is_sent_as_a_refusal() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("subscribe-handler-mandatory").await;
        let request = tokio::spawn(async move {
            client
                .subscriber()
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(mut handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };
        handler.track_properties = mandatory_track_properties();

        // Act
        let answered = handler.ok(0, ContentExists::False).await;

        // Assert: draft-18 §2.5.1; draft-14 refuses with NOT_SUPPORTED
        assert!(answered.is_err());
        assert!(matches!(
            request.await.unwrap(),
            Err(RequestFailure::Rejected {
                code: RequestErrorCode::NotSupported,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn a_draft14_subscribe_ok_with_a_value_of_2_62_is_sent_as_an_internal_error() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("subscribe-handler-2-62").await;
        let request = tokio::spawn(async move {
            client
                .subscriber()
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = server.receive_event().await.unwrap() else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Act
        let answered = handler.ok(1 << 62, ContentExists::False).await;

        // Assert
        assert!(answered.is_err());
        assert!(matches!(
            request.await.unwrap(),
            Err(RequestFailure::Rejected {
                code: RequestErrorCode::InternalError,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn a_draft14_refusal_with_unsupported_extension_reaches_the_subscriber_as_not_supported()
    {
        // Arrange
        let (client, server) =
            spawn_connected_native_sessions("subscribe-handler-unsupported-extension").await;
        let request = tokio::spawn(async move {
            client
                .subscriber()
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };

        // Act
        handler
            .error(RequestErrorCode::UnsupportedExtension, String::new())
            .await
            .unwrap();

        // Assert: draft-18 §2.5.1 relays UNSUPPORTED_EXTENSION, which draft-14 SUBSCRIBE_ERROR (§9.9) lacks; NOT_SUPPORTED stands in
        assert!(matches!(
            request.await.unwrap(),
            Err(RequestFailure::Rejected {
                code: RequestErrorCode::NotSupported,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn subscribe_ok_states_ascending_when_the_subscriber_leaves_the_order_to_the_publisher() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscribe-handler-group-order", version).await;
            let request = tokio::spawn(async move {
                client
                    .subscriber()
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        TrackName::from("track"),
                        SubscribeOption {
                            group_order: GroupOrder::Publisher,
                            ..SubscribeOption::default()
                        },
                    )
                    .await
            });
            let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                panic!("expected SUBSCRIBE from the client");
            };

            // Act
            handler.ok(0, ContentExists::False).await.unwrap();

            // Assert
            let subscription = request.await.unwrap().unwrap();
            assert_eq!(subscription.group_order(), GroupOrder::Ascending);
        }
    }

    #[tokio::test]
    async fn subscribe_ok_hands_its_max_cache_duration_to_the_subscriber() {
        for version in DRAFTS {
            // Arrange
            let (client, server) =
                connected_sessions("subscribe-handler-max-cache-duration", version).await;
            let request = tokio::spawn(async move {
                client
                    .subscriber()
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        TrackName::from("track"),
                        SubscribeOption::default(),
                    )
                    .await
            });
            let SessionEvent::Subscribe(mut handler) = next_event(&server).await else {
                panic!("expected SUBSCRIBE from the client");
            };
            handler.track_properties.set_max_cache_duration(Some(2_000));

            // Act
            handler.ok(0, ContentExists::False).await.unwrap();

            // Assert
            let subscription = request.await.unwrap().unwrap();
            assert_eq!(
                subscription.track_properties().max_cache_duration(),
                Some(2_000)
            );
        }
    }

    #[tokio::test]
    async fn exposes_the_track_namespace_fields_as_sent() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("subscribe-handler-namespace", version).await;
            let request = tokio::spawn(async move {
                client
                    .subscriber()
                    .subscribe(
                        TrackNamespace::from(["a", "b", "c"]),
                        TrackName::from("track"),
                        SubscribeOption::default(),
                    )
                    .await
            });

            // Act
            let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                panic!("expected SUBSCRIBE from the client");
            };

            // Assert
            assert_eq!(
                handler.track_namespace,
                TrackNamespace::from(["a", "b", "c"])
            );
            request.abort();
        }
    }

    #[tokio::test]
    async fn exposes_the_rendezvous_timeout_received() {
        for (version, expected) in [
            (
                Version::Draft18,
                Some(std::time::Duration::from_millis(500)),
            ),
            (Version::Draft14, None),
        ] {
            // Arrange
            let (client, server) =
                connected_sessions("subscribe-handler-rendezvous-timeout", version).await;
            let request = tokio::spawn(async move {
                client
                    .subscriber()
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        TrackName::from("track"),
                        SubscribeOption {
                            rendezvous_timeout: Some(500),
                            ..SubscribeOption::default()
                        },
                    )
                    .await
            });

            // Act
            let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                panic!("expected SUBSCRIBE from the client");
            };

            // Assert: §10.2.6, absent on draft-14
            assert_eq!(handler.rendezvous_timeout(), expected);
            request.abort();
        }
    }

    async fn subscribe_received_following_go_away(
        name: &str,
    ) -> (Session, Session, SubscribeHandler) {
        let (client, server) = connected_sessions_following_go_away(name, Version::Draft14).await;
        let mut subscriber = server.subscriber();
        tokio::spawn(async move {
            subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(&client).await else {
            panic!("expected SUBSCRIBE from the server");
        };
        (client, server, handler)
    }

    fn serves(client: &Session) -> bool {
        client.context().serves_on(&client.context().connection())
    }

    #[tokio::test]
    async fn a_subscribe_unsubscribed_before_it_is_accepted_is_not_served() {
        // Arrange
        let (client, server, handler) =
            subscribe_received_following_go_away("subscribe-handler-unsubscribed-first").await;
        server
            .context()
            .connection()
            .control
            .notify(Notification::Unsubscribe(Unsubscribe {
                request_id: handler.request_id(),
            }))
            .await
            .unwrap();
        let SessionEvent::Unsubscribe(_) = next_event(&client).await else {
            panic!("expected UNSUBSCRIBE from the server");
        };

        // Act
        handler.ok(0, ContentExists::False).await.unwrap();

        // Assert: a migration need not wait for an UNSUBSCRIBE that already came
        assert!(!serves(&client));
    }

    #[tokio::test]
    async fn a_subscribe_is_served_from_its_receipt_until_it_is_refused() {
        // Arrange
        let (client, _server, handler) =
            subscribe_received_following_go_away("subscribe-handler-refused").await;
        let served_on_receipt = serves(&client);

        // Act
        handler
            .error(RequestErrorCode::InternalError, String::new())
            .await
            .unwrap();

        // Assert
        assert!(served_on_receipt);
        assert!(!serves(&client));
    }

    #[tokio::test]
    async fn a_subscribe_dropped_unanswered_is_no_longer_served() {
        // Arrange
        let (client, _server, handler) =
            subscribe_received_following_go_away("subscribe-handler-dropped").await;

        // Act
        drop(handler);

        // Assert
        assert!(!serves(&client));
    }
}
