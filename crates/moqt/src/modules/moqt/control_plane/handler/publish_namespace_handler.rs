use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::names::TrackNamespace;
use crate::modules::moqt::version::{OutgoingResponse, RequestSummary};
use std::sync::Arc;

use crate::{
    Redirect,
    modules::{
        moqt::{
            control_plane::{
                control_messages::messages::{
                    namespace_ok::NamespaceOk, publish_namespace::PublishNamespace,
                },
                error_codes::{RequestErrorCode, RequestKind},
                handler::response_guard::ResponseGuard,
            },
            domains::connection::{Connection, LogicalRequestId, WireRequestId},
        },
        transport::transport_send_stream::TransportSendError,
    },
};

#[derive(Debug, Clone)]
pub struct PublishNamespaceHandler {
    request_id: LogicalRequestId,
    pub track_namespace: TrackNamespace,
    trace_context: Option<TraceContext>,
    pub(super) guard: ResponseGuard,
}

impl PublishNamespaceHandler {
    pub fn trace_context(&self) -> Option<&TraceContext> {
        self.trace_context.as_ref()
    }

    pub(crate) fn new(connection: Arc<Connection>, publish_namespace: PublishNamespace) -> Self {
        let guard = ResponseGuard::new(connection, summary(&publish_namespace));
        Self::with_guard(guard, publish_namespace)
    }

    /// A draft-18 NAMESPACE (§10.16), raised under the made-up `request_id`
    /// of `publish_namespace`. NAMESPACE takes no response, so `ok` and
    /// `error` send nothing.
    pub(crate) fn without_response(
        connection: Arc<Connection>,
        publish_namespace: PublishNamespace,
    ) -> Self {
        let guard = ResponseGuard::without_response(connection, summary(&publish_namespace));
        Self::with_guard(guard, publish_namespace)
    }

    fn with_guard(guard: ResponseGuard, publish_namespace: PublishNamespace) -> Self {
        Self {
            request_id: guard.connection().register_request(guard.request_id()),
            guard,
            trace_context: publish_namespace.trace_context,
            track_namespace: publish_namespace.track_namespace,
        }
    }

    pub fn request_id(&self) -> u64 {
        self.request_id.get()
    }

    pub async fn ok(&self) -> Result<(), TransportSendError> {
        let publish_namespace_ok = NamespaceOk {
            request_id: self.guard.request_id().get(),
        };
        self.guard
            .accept(OutgoingResponse::PublishNamespaceOk(publish_namespace_ok))
            .await
    }

    pub async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.guard.reject(code, reason_phrase).await
    }

    /// Rejects the PUBLISH_NAMESPACE with REDIRECT (draft-18 §10.6.1), sending the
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

fn summary(publish_namespace: &PublishNamespace) -> RequestSummary {
    RequestSummary::new(
        RequestKind::PublishNamespace,
        WireRequestId::new(publish_namespace.request_id),
        Some(&publish_namespace.track_namespace),
        None,
    )
}

#[cfg(test)]
mod tests {
    use crate::{
        Redirect, RequestErrorCode, RequestFailure, SessionEvent, Version,
        modules::{
            test_support::{connect_sessions, connected_sessions, next_event, spawn_native_server},
            transport::transport_send_stream::TransportSendError,
        },
    };
    use crate::{TrackName, TrackNamespace};

    /// Answers a draft-18 PUBLISH_NAMESPACE with a REDIRECT naming
    /// `track_name` and returns what each side got.
    async fn redirected(track_name: &str) -> (Result<(), TransportSendError>, RequestFailure) {
        let (client, server) =
            connected_sessions("publish-namespace-handler-redirect", Version::Draft18).await;
        let request = tokio::spawn(async move {
            client
                .publisher()
                .publish_namespace(TrackNamespace::from(["a", "b"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };
        let sent = handler
            .redirect(redirect_target(track_name), "moved".to_string())
            .await;
        (sent, request.await.unwrap().unwrap_err())
    }

    fn redirect_target(track_name: &str) -> Redirect {
        Redirect {
            connect_uri: "moqt://relay-b.example".to_string(),
            track_namespace: TrackNamespace::from(["c"]),
            track_name: TrackName::from(track_name),
        }
    }

    #[tokio::test]
    async fn a_redirect_reaches_the_publisher_with_its_namespace() {
        // Act
        let (sent, failure) = redirected("").await;

        // Assert
        sent.unwrap();
        assert_eq!(failure.code(), RequestErrorCode::Redirect, "{failure}");
        assert_eq!(failure.redirect(), Some(&redirect_target("")));
    }

    #[tokio::test]
    async fn a_redirect_naming_a_track_is_answered_with_internal_error() {
        // Act
        let (sent, failure) = redirected("video").await;

        // Assert: §10.6.1, a namespace-scoped request's Redirect names no Track Name
        assert!(
            matches!(sent, Err(TransportSendError::Unencodable { .. })),
            "{sent:?}"
        );
        assert_eq!(failure.code(), RequestErrorCode::InternalError, "{failure}");
    }

    #[tokio::test]
    async fn exposes_the_track_namespace_fields_as_sent() {
        // Arrange
        let (port, accept) = spawn_native_server("publish-namespace-handler-namespace");
        let (client, server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap();
        let request = tokio::spawn(async move {
            client
                .publisher()
                .publish_namespace(TrackNamespace::from(["a", "b", "c"]))
                .await
        });

        // Act
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };

        // Assert
        assert_eq!(
            handler.track_namespace,
            TrackNamespace::from(["a", "b", "c"])
        );
        request.abort();
    }
}
