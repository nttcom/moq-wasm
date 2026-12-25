use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::version::{OutgoingResponse, RequestSummary};
use std::{sync::Arc, time::Duration};

use thiserror::Error;

use crate::{
    Redirect, TrackProperties, Version,
    modules::{
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::{
                    fetch::{Fetch, FetchParams},
                    fetch_ok::FetchOk,
                    parameters::{filter_type::FilterType, location::Location},
                },
                error_codes::RequestErrorCode,
                handler::response_guard::ResponseGuard,
            },
            domains::{
                connection::{Connection, LogicalId, ServedRequest},
                fetch_range::JoiningStart,
                session_context::SessionContext,
            },
        },
        transport::transport_send_stream::TransportSendError,
    },
    object::GroupOrder,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JoinedSubscription {
    pub filter_type: FilterType,
    pub forward: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum JoiningFetchRefusal {
    /// draft-18 §10.12.2: the publisher answers REQUEST_ERROR INVALID_RANGE.
    #[error("the joined subscription has Forward State 0")]
    NotForwarding,
}

#[derive(Debug, Clone)]
pub struct FetchHandler {
    pub(crate) session_context: Arc<SessionContext>,
    pub request_id: u64,
    pub group_order: GroupOrder,
    pub fetch: Fetch,
    /// Sent in the FETCH_OK.
    pub track_properties: TrackProperties,
    /// The track's Largest Object. Set it before `ok`, so that a draft-23
    /// FETCH_OK names it when the requested range holds it (§3.2).
    pub largest_object: Option<Location>,
    guard: ResponseGuard,
}

impl FetchHandler {
    pub fn trace_context(&self) -> Option<&TraceContext> {
        self.fetch.trace_context.as_ref()
    }

    pub(crate) fn new(
        session_context: Arc<SessionContext>,
        connection: Arc<Connection>,
        fetch: Fetch,
    ) -> Self {
        let group_order = fetch.group_order;
        let guard = ResponseGuard::new(connection, RequestSummary::of_fetch(&fetch));
        let request_id = guard.connection().register_request(fetch.request_id).get();
        Self {
            session_context,
            request_id,
            group_order,
            fetch,
            track_properties: TrackProperties::default(),
            largest_object: None,
            guard,
        }
    }

    /// draft-18 §10.2.5 FILL_TIMEOUT: how long a relay may wait for objects
    /// it must fetch upstream before reporting them unknown; `ZERO` forbids
    /// waiting. Always `None` on draft-14.
    pub fn fill_timeout(&self) -> Option<Duration> {
        self.fetch.fill_timeout.map(Duration::from_millis)
    }

    /// The draft of the fetcher's session, as `can_mark_unknown_range` takes.
    pub fn version(&self) -> Version {
        self.guard.connection().control.version()
    }
    /// Whether this Joining FETCH may join `subscription` under the session's
    /// draft (draft-18 §10.12.2); the refusal names the answer the
    /// draft requires. Not meaningful for a Standalone FETCH.
    pub fn check_joining(
        &self,
        subscription: JoinedSubscription,
    ) -> Result<(), JoiningFetchRefusal> {
        if !subscription.forward {
            return Err(JoiningFetchRefusal::NotForwarding);
        }
        Ok(())
    }

    /// Fails when FETCH_OK cannot be sent, or when `track_properties` hold a
    /// Mandatory Track Property the peer's draft does not understand: the
    /// FETCH is then refused with UNSUPPORTED_EXTENSION, NOT_SUPPORTED on
    /// draft-14 (draft-18 §2.5.1).
    pub async fn ok(&self, end_of_track: bool, end_location: Location) -> anyhow::Result<()> {
        let fetch_ok = FetchOk {
            request_id: self.guard.request_id(),
            group_order: self.group_order.delivered(),
            end_of_track,
            end_location,
            track_properties: self.track_properties.clone(),
        };
        self.guard
            .accept(OutgoingResponse::FetchOk(fetch_ok, self.largest_object))
            .await?;
        if self.session_context.follows_go_away() {
            self.guard
                .connection()
                .serve(LogicalId::new(self.request_id), ServedRequest::Fetch);
        }
        Ok(())
    }

    pub async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.guard.reject(code, reason_phrase).await
    }

    /// Rejects the FETCH with REDIRECT (draft-18 §10.6.1), sending the
    /// requester to `redirect`; draft-14 has no REDIRECT and gets
    /// INTERNAL_ERROR. Answers at most once like `error`. A `redirect` this
    /// side may not send (see [`Redirect`]) or too long to encode is answered
    /// with INTERNAL_ERROR instead, returning `TransportSendError::Unencodable`.
    pub async fn redirect(
        &self,
        redirect: Redirect,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.guard.redirect(redirect, reason_phrase).await
    }

    pub(crate) fn logical_request_id(&self, wire_id: u64) -> u64 {
        self.guard.connection().logical_request_id(wire_id).get()
    }

    /// The SUBSCRIBE a Joining Fetch joins, by the request id
    /// `SubscribeHandler::request_id` gave it, with the fetch's Joining Start
    /// (draft-14 §9.16.2); `None` for a Standalone Fetch.
    pub fn joining(&self) -> Option<(u64, JoiningStart)> {
        let (joining_request_id, joining_start) = match &self.fetch.fetch_params {
            FetchParams::Standalone { .. } => return None,
            FetchParams::RelativeJoining {
                joining_request_id,
                joining_start,
            } => (*joining_request_id, JoiningStart::Relative(*joining_start)),
            FetchParams::AbsoluteJoining {
                joining_request_id,
                joining_start,
            } => (*joining_request_id, JoiningStart::Absolute(*joining_start)),
        };
        Some((self.logical_request_id(joining_request_id), joining_start))
    }

    pub(crate) fn close_for_protocol_violation(&self, reason: &str) {
        self.guard.mark_responded();
        self.guard
            .connection()
            .close_with_error(TerminationErrorCode::ProtocolViolation, reason);
    }
}

#[cfg(test)]
mod tests {
    use crate::{TrackName, TrackNamespace};
    use std::time::Duration;

    use super::{FetchHandler, JoinedSubscription, JoiningFetchRefusal};
    use crate::{
        Redirect, RequestErrorCode, RequestFailure, Session, SessionEvent,
        fetch::{FetchOption, JoiningStart},
        modules::moqt::version::Version,
        modules::test_support::{
            DRAFTS, connect_sessions, connected_sessions, next_event,
            spawn_connected_draft18_sessions, spawn_native_server, within,
        },
        object::{ContentExists, GroupOrder, Location},
        subscribe::{FilterType, SubscribeOption},
    };

    const START: Location = Location {
        group_id: 0,
        object_id: 0,
    };
    const END: Location = Location {
        group_id: 1,
        object_id: 0,
    };

    #[tokio::test]
    async fn fetch_ok_states_ascending_when_the_subscriber_leaves_the_order_to_the_publisher() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("fetch-handler-group-order", version).await;
            let mut subscriber = client.subscriber();
            let request = tokio::spawn(async move {
                subscriber
                    .fetch(
                        TrackNamespace::from(["ns"]),
                        TrackName::from("track"),
                        START,
                        END,
                        FetchOption {
                            group_order: GroupOrder::Publisher,
                            ..FetchOption::default()
                        },
                    )
                    .await
            });
            let SessionEvent::Fetch(handler) = next_event(&server).await else {
                panic!("expected FETCH from the client");
            };

            // Act
            handler.ok(false, END).await.unwrap();

            // Assert
            let fetch_handle = request.await.unwrap().unwrap();
            assert_eq!(fetch_handle.group_order, GroupOrder::Ascending);
        }
    }

    async fn received_fetch(client: &Session, server: &Session) -> FetchHandler {
        received_fetch_with(client, server, FetchOption::default()).await
    }

    async fn received_fetch_with(
        client: &Session,
        server: &Session,
        option: FetchOption,
    ) -> FetchHandler {
        let mut subscriber = client.subscriber();
        tokio::spawn(async move {
            let _ = subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    START,
                    END,
                    option,
                )
                .await;
        });
        let SessionEvent::Fetch(handler) = next_event(server).await else {
            panic!("expected FETCH from the client");
        };
        handler
    }

    #[tokio::test]
    async fn a_fetch_option_fill_timeout_is_sent() {
        // Arrange
        let (client, server) = spawn_connected_draft18_sessions("fetch-option-fill", "moqt").await;
        let fill_timeout = Duration::from_millis(1500);

        // Act
        let handler = received_fetch_with(
            &client,
            &server,
            FetchOption {
                fill_timeout: Some(fill_timeout),
                ..FetchOption::default()
            },
        )
        .await;

        // Assert: draft-18 §10.2.5 FILL_TIMEOUT
        assert_eq!(handler.fill_timeout(), Some(fill_timeout));
    }

    #[tokio::test]
    async fn a_redirected_fetch_fails_with_the_target_on_draft18() {
        // Arrange
        let (client, server) = connected_sessions("fetch-handler-redirect", Version::Draft18).await;
        let mut subscriber = client.subscriber();
        let request = tokio::spawn(async move {
            subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    START,
                    END,
                    FetchOption::default(),
                )
                .await
        });
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH from the client");
        };
        let target = Redirect {
            connect_uri: "moqt://relay-b.example".to_string(),
            track_namespace: TrackNamespace::from(["live"]),
            track_name: TrackName::from("video"),
        };

        // Act
        let sent = handler.redirect(target.clone(), "moved".to_string()).await;
        let Err(failure) = within(request).await.unwrap() else {
            panic!("expected the FETCH to be redirected");
        };

        // Assert: draft-18 §10.6.1
        sent.unwrap();
        assert_eq!(failure.code(), RequestErrorCode::Redirect, "{failure}");
        assert_eq!(failure.redirect(), Some(&target));
    }

    #[tokio::test]
    async fn a_fetch_refused_with_malformed_track_fails_as_malformed_track() {
        for (version, name) in DRAFTS
            .into_iter()
            .zip(["fetch-malformed-18", "fetch-malformed-23"])
        {
            let (client, server) = connected_sessions(name, version).await;
            // Arrange
            let mut subscriber = client.subscriber();
            let request = tokio::spawn(async move {
                subscriber
                    .fetch(
                        TrackNamespace::from(["ns"]),
                        TrackName::from("track"),
                        START,
                        END,
                        FetchOption::default(),
                    )
                    .await
            });
            let SessionEvent::Fetch(handler) = next_event(&server).await else {
                panic!("expected FETCH from the client");
            };

            // Act: the publisher, e.g. a relay that latched the track, refuses it
            handler
                .error(RequestErrorCode::MalformedTrack, "malformed".to_string())
                .await
                .unwrap();

            // Assert: draft-18 §10.6 MALFORMED_TRACK (0x12)
            let result = request.await.unwrap();
            assert!(
                matches!(
                    &result,
                    Err(RequestFailure::Rejected {
                        code: RequestErrorCode::MalformedTrack,
                        ..
                    })
                ),
                "{version:?}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_draft18_joining_fetch_joins_only_a_forwarding_subscription() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("fetch-handler-join-18", "moqt").await;
        let handler = received_fetch(&client, &server).await;

        // Act
        let not_forwarding = handler.check_joining(JoinedSubscription {
            filter_type: FilterType::LargestObject,
            forward: false,
        });
        let next_group_start = handler.check_joining(JoinedSubscription {
            filter_type: FilterType::NextGroupStart,
            forward: true,
        });

        // Assert: draft-18 §10.12.2 sets no filter condition
        assert_eq!(not_forwarding, Err(JoiningFetchRefusal::NotForwarding));
        assert_eq!(next_group_start, Ok(()));
    }

    #[tokio::test]
    async fn a_joining_fetch_names_the_request_id_its_subscribe_handler_gave() {
        // Arrange
        let (port, accept) = spawn_native_server("fetch-handler-joining");
        let (client, server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap();
        let mut subscriber = client.subscriber();
        let subscribing = tokio::spawn(async move {
            let subscription = subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    SubscribeOption {
                        filter_type: FilterType::LargestObject,
                        ..SubscribeOption::default()
                    },
                )
                .await
                .unwrap();
            let _ = subscriber
                .fetch_relative_joining(&subscription, 2, FetchOption::default())
                .await;
        });
        let SessionEvent::Subscribe(subscribe) = next_event(&server).await else {
            panic!("expected SUBSCRIBE from the client");
        };
        subscribe
            .ok(0, ContentExists::True { location: END })
            .await
            .unwrap();

        // Act
        let SessionEvent::Fetch(fetch) = next_event(&server).await else {
            panic!("expected FETCH from the client");
        };

        // Assert
        assert_eq!(
            fetch.joining(),
            Some((subscribe.request_id(), JoiningStart::Relative(2)))
        );
        fetch.ok(true, END).await.unwrap();
        subscribing.await.unwrap();
    }
}
