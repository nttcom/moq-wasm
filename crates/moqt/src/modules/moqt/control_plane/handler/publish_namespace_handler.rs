use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::domains::join_namespace;
use crate::modules::moqt::version::{OutgoingResponse, RequestSummary};
use std::sync::Arc;

use crate::{
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                namespace_ok::NamespaceOk, publish_namespace::PublishNamespace,
            },
            error_codes::{RequestErrorCode, RequestKind},
            handler::response_guard::ResponseGuard,
        },
        domains::connection::Connection,
    },
    modules::transport::transport_send_stream::TransportSendError,
};

#[derive(Debug, Clone)]
pub struct PublishNamespaceHandler {
    request_id: u64,
    pub track_namespace: String,
    pub track_namespace_tuple: Vec<String>,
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
            request_id: guard
                .connection()
                .register_request(publish_namespace.request_id)
                .get(),
            guard,
            trace_context: publish_namespace.trace_context,
            track_namespace: join_namespace(&publish_namespace.track_namespace),
            track_namespace_tuple: publish_namespace.track_namespace,
        }
    }

    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    pub async fn ok(&self) -> Result<(), TransportSendError> {
        let publish_namespace_ok = NamespaceOk {
            request_id: self.guard.request_id(),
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
}

fn summary(publish_namespace: &PublishNamespace) -> RequestSummary {
    RequestSummary::new(
        RequestKind::PublishNamespace,
        publish_namespace.request_id,
        Some(&publish_namespace.track_namespace),
        None,
    )
}

#[cfg(test)]
mod tests {
    use crate::{
        SessionEvent,
        modules::test_support::{connect_sessions, next_event, spawn_native_server},
    };

    #[tokio::test]
    async fn exposes_track_namespace_as_tuple_and_joined_string() {
        // Arrange
        let (port, accept) = spawn_native_server("publish-namespace-handler-namespace");
        let (client, server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap();
        let request = tokio::spawn(async move {
            client
                .publisher()
                .publish_namespace("a/b/c".to_string())
                .await
        });

        // Act
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };

        // Assert
        assert_eq!(handler.track_namespace_tuple, vec!["a", "b", "c"]);
        assert_eq!(handler.track_namespace, "a/b/c");
        request.abort();
    }
}
