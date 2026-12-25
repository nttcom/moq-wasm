use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::names::TrackNamespace;
use crate::modules::moqt::version::{OutgoingResponse, RequestSummary};
use std::sync::Arc;

use crate::{
    Redirect,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                namespace_ok::NamespaceOk, parameters::range_filter::RangeFilters,
                subscribe_namespace::SubscribeNamespace,
            },
            error_codes::{RequestErrorCode, RequestKind},
            handler::response_guard::ResponseGuard,
            namespace_interest::NamespaceInterest,
        },
        domains::connection::Connection,
    },
    modules::transport::transport_send_stream::TransportSendError,
};

#[derive(Debug, Clone)]
pub struct SubscribeNamespaceHandler {
    pub track_namespace_prefix: TrackNamespace,
    pub interest: NamespaceInterest,
    /// The Forward State of the PUBLISH requests this subscription leads to:
    /// the FORWARD parameter of a draft-18 SUBSCRIBE_TRACKS (§10.19), always
    /// `true` for draft-14.
    pub forward: bool,
    /// The Range Filters of a draft-23 SUBSCRIBE_TRACKS (§3.6.1), within
    /// this side's `max_filter_ranges`. The application applies them.
    pub range_filters: RangeFilters,
    trace_context: Option<TraceContext>,
    guard: ResponseGuard,
}

impl SubscribeNamespaceHandler {
    /// The Request ID this request arrived under; identifies the subscription.
    pub fn request_id(&self) -> u64 {
        self.guard.request_id()
    }

    pub fn trace_context(&self) -> Option<&TraceContext> {
        self.trace_context.as_ref()
    }

    pub(crate) fn new(
        connection: Arc<Connection>,
        subscribe_namespace: SubscribeNamespace,
    ) -> Self {
        Self::with_interest(
            connection,
            subscribe_namespace,
            NamespaceInterest::NamespacesAndTracks,
            true,
        )
    }

    pub(crate) fn with_interest(
        connection: Arc<Connection>,
        subscribe_namespace: SubscribeNamespace,
        interest: NamespaceInterest,
        forward: bool,
    ) -> Self {
        let guard = ResponseGuard::new(
            connection,
            RequestSummary::new(
                RequestKind::SubscribeNamespace,
                subscribe_namespace.request_id,
                Some(&subscribe_namespace.track_namespace_prefix),
                None,
            ),
        );
        Self {
            guard,
            trace_context: subscribe_namespace.trace_context,
            track_namespace_prefix: subscribe_namespace.track_namespace_prefix,
            interest,
            forward,
            range_filters: RangeFilters::default(),
        }
    }

    pub async fn ok(&self) -> Result<(), TransportSendError> {
        let publish_namespace_ok = NamespaceOk {
            request_id: self.guard.request_id(),
        };
        self.guard
            .accept(OutgoingResponse::SubscribeNamespaceOk(publish_namespace_ok))
            .await?;
        Ok(())
    }

    pub async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.guard.reject(code, reason_phrase).await
    }

    /// Rejects the SUBSCRIBE_NAMESPACE with REDIRECT (draft-18 §10.6.1), sending the
    /// requester to `redirect`, whose `track_name` must stay empty; draft-14
    /// has no REDIRECT and gets INTERNAL_ERROR. Answers at most once like
    /// `error`. A `redirect` this side may not send (see [`Redirect`]) or too
    /// long to encode is answered with INTERNAL_ERROR instead, returning
    /// `TransportSendError::Unencodable`.
    pub async fn redirect(
        &self,
        redirect: Redirect,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.guard.redirect(redirect, reason_phrase).await
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Redirect, RequestErrorCode, SessionEvent, Version,
        modules::test_support::{
            connect_sessions, connected_sessions, next_event, spawn_native_server, within,
        },
        namespace::NamespaceInterest,
    };
    use crate::{TrackName, TrackNamespace};

    #[tokio::test]
    async fn a_redirected_subscribe_namespace_fails_with_the_target_on_draft18() {
        // Arrange
        let (client, server) =
            connected_sessions("subscribe-namespace-handler-redirect", Version::Draft18).await;
        let request = tokio::spawn(async move {
            client
                .subscriber()
                .subscribe_namespace(
                    TrackNamespace::from(["room"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        });
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE from the client");
        };
        let target = Redirect {
            connect_uri: "moqt://relay-b.example".to_string(),
            track_namespace: TrackNamespace::from(["lobby"]),
            track_name: TrackName::from(""),
        };

        // Act
        let sent = handler.redirect(target.clone(), "moved".to_string()).await;
        let Err(failure) = within(request).await.unwrap() else {
            panic!("expected the SUBSCRIBE_NAMESPACE to be redirected");
        };

        // Assert: draft-18 §10.6.1
        sent.unwrap();
        assert_eq!(failure.code(), RequestErrorCode::Redirect, "{failure}");
        assert_eq!(failure.redirect(), Some(&target));
    }

    #[tokio::test]
    async fn exposes_the_track_namespace_prefix_fields_as_sent() {
        // Arrange
        let (port, accept) = spawn_native_server("subscribe-namespace-handler-namespace");
        let (client, server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap();
        let request = tokio::spawn(async move {
            client
                .subscriber()
                .subscribe_namespace(
                    TrackNamespace::from(["a", "b", "c"]),
                    NamespaceInterest::NamespacesAndTracks,
                )
                .await
        });

        // Act
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE from the client");
        };

        // Assert
        assert_eq!(
            handler.track_namespace_prefix,
            TrackNamespace::from(["a", "b", "c"])
        );
        request.abort();
    }

    #[tokio::test]
    async fn a_draft14_subscribe_namespace_asks_for_namespaces_and_tracks_whatever_the_interest() {
        for interest in [NamespaceInterest::Namespaces, NamespaceInterest::Tracks] {
            // Arrange
            let (port, accept) = spawn_native_server("subscribe-namespace-handler-interest");
            let (client, server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
                .await
                .unwrap();
            let request = tokio::spawn(async move {
                client
                    .subscriber()
                    .subscribe_namespace(TrackNamespace::from(["room"]), interest)
                    .await
            });

            // Act
            let SessionEvent::SubscribeNameSpace(handler) = next_event(&server).await else {
                panic!("expected SUBSCRIBE_NAMESPACE from the client");
            };

            // Assert: draft-14 §6.1 has one SUBSCRIBE_NAMESPACE, echoing PUBLISH back too
            assert_eq!(handler.interest, NamespaceInterest::NamespacesAndTracks);
            assert!(handler.forward);
            handler.ok().await.unwrap();
            assert!(request.await.unwrap().is_ok());
        }
    }
}
