use std::sync::{Arc, Mutex};

use crate::{
    TrackProperties,
    modules::{
        executor,
        moqt::{
            control_plane::{
                error_codes::{RequestErrorCode, RequestKind},
                redirect::Redirect,
            },
            domains::connection::{Connection, WireRequestId},
            version::{OutgoingResponse, RequestSummary},
        },
        transport::transport_send_stream::TransportSendError,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Unanswered,
    Answered,
    /// The request takes no answer: a draft-18 NAMESPACE raised as
    /// PUBLISH_NAMESPACE (§10.16).
    NotExpected,
}

#[derive(Debug, Clone)]
pub(crate) struct ResponseGuard {
    inner: Arc<Request>,
}

#[derive(Debug)]
struct Request {
    connection: Arc<Connection>,
    summary: RequestSummary,
    answer: Mutex<Answer>,
}

impl ResponseGuard {
    pub(crate) fn new(connection: Arc<Connection>, request: RequestSummary) -> Self {
        Self::with_answer(connection, request, Answer::Unanswered)
    }

    /// A guard whose `accept` and `reject` send nothing, and that sends no
    /// NOT_SUPPORTED when dropped.
    pub(crate) fn without_response(connection: Arc<Connection>, request: RequestSummary) -> Self {
        Self::with_answer(connection, request, Answer::NotExpected)
    }

    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    fn with_answer(connection: Arc<Connection>, request: RequestSummary, answer: Answer) -> Self {
        Self {
            inner: Arc::new(Request {
                connection,
                summary: request,
                answer: Mutex::new(answer),
            }),
        }
    }

    pub(crate) fn connection(&self) -> &Arc<Connection> {
        &self.inner.connection
    }

    pub(crate) fn request_id(&self) -> WireRequestId {
        self.inner.summary.request_id()
    }

    pub(crate) fn mark_responded(&self) -> bool {
        let mut answer = self.inner.answer.lock().expect("answer lock");
        match *answer {
            Answer::Unanswered => {
                *answer = Answer::Answered;
                true
            }
            Answer::Answered => {
                tracing::debug!(
                    request_id = self.request_id().get(),
                    "request already answered; response not sent"
                );
                false
            }
            Answer::NotExpected => false,
        }
    }

    pub(crate) async fn refuse_unless_understood(
        &self,
        properties: &TrackProperties,
    ) -> anyhow::Result<()> {
        if self.connection().control.version().understands(properties) {
            return Ok(());
        }
        self.reject(
            RequestErrorCode::UnsupportedExtension,
            "mandatory track property not understood".to_string(),
        )
        .await?;
        anyhow::bail!("the peer's draft cannot carry the track's properties")
    }

    pub(crate) async fn accept(
        &self,
        response: OutgoingResponse,
    ) -> Result<(), TransportSendError> {
        if !self.mark_responded() {
            return Ok(());
        }
        match self.inner.connection.control.respond(response).await {
            Ok(()) => {
                self.inner.summary.log_ok_sent();
                Ok(())
            }
            Err(unencodable @ TransportSendError::Unencodable { .. }) => {
                self.refuse_unencodable(unencodable, "response cannot be encoded")
                    .await
            }
            Err(error) => Err(error),
        }
    }

    /// Answers REDIRECT, INTERNAL_ERROR on draft-14, at most once like
    /// `reject`. A `redirect` the requester would close the session over
    /// (draft-18 §10.6.1) or that its draft cannot carry is answered with
    /// INTERNAL_ERROR instead, and the returned `Unencodable` says so.
    pub(crate) async fn redirect(
        &self,
        redirect: Redirect,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        if !self.mark_responded() {
            return Ok(());
        }
        let connection = &self.inner.connection;
        let namespace_scoped = matches!(
            self.inner.summary.kind(),
            RequestKind::PublishNamespace | RequestKind::SubscribeNamespace
        );
        let sent = match redirect.violation(!connection.is_server(), namespace_scoped) {
            Some(violation) => Err(TransportSendError::Unencodable {
                source: anyhow::anyhow!(violation),
            }),
            None => {
                send_request_error(
                    connection,
                    &self.inner.summary,
                    RequestErrorCode::Redirect,
                    reason_phrase,
                    Some(redirect),
                )
                .await
            }
        };
        match sent {
            Err(unencodable @ TransportSendError::Unencodable { .. }) => {
                self.refuse_unencodable(unencodable, "redirect cannot be sent")
                    .await
            }
            sent => sent,
        }
    }

    /// Answers INTERNAL_ERROR in place of an answer that could not be
    /// encoded, so the requester does not wait for its timeout, and returns
    /// `unencodable`.
    async fn refuse_unencodable(
        &self,
        unencodable: TransportSendError,
        reason_phrase: &str,
    ) -> Result<(), TransportSendError> {
        send_request_error(
            &self.inner.connection,
            &self.inner.summary,
            RequestErrorCode::InternalError,
            reason_phrase.to_string(),
            None,
        )
        .await?;
        Err(unencodable)
    }

    pub(crate) async fn reject(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        if !self.mark_responded() {
            return Ok(());
        }
        send_request_error(
            &self.inner.connection,
            &self.inner.summary,
            code,
            reason_phrase,
            None,
        )
        .await
    }
}

async fn send_request_error(
    connection: &Connection,
    request: &RequestSummary,
    code: RequestErrorCode,
    reason_phrase: String,
    redirect: Option<Redirect>,
) -> Result<(), TransportSendError> {
    connection
        .control
        .respond(OutgoingResponse::Error {
            kind: request.kind(),
            request_id: request.request_id(),
            code,
            reason_phrase: reason_phrase.clone(),
            redirect,
        })
        .await?;
    request.log_error_sent(code, &reason_phrase);
    Ok(())
}

impl Drop for Request {
    fn drop(&mut self) {
        if *self.answer.get_mut().expect("answer lock") != Answer::Unanswered {
            return;
        }
        let connection = self.connection.clone();
        let request = self.summary.clone();
        executor::try_spawn("Unhandled Request Rejecter", async move {
            if let Err(error) = send_request_error(
                &connection,
                &request,
                RequestErrorCode::NotSupported,
                "request not handled by application".to_string(),
                None,
            )
            .await
            {
                tracing::warn!(
                    ?error,
                    request_id = request.request_id().get(),
                    message_type = ?request.kind(),
                    "failed to auto-reject unhandled request"
                );
            }
        });
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use crate::TrackNamespace;
    use crate::{
        RequestErrorCode, SessionEvent,
        modules::test_support::{capture_telemetry, next_event, spawn_connected_native_sessions},
    };

    #[tokio::test]
    async fn ok_is_logged_with_the_request_id_and_track_namespace_the_peer_sent() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("response-guard-ok-log").await;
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
        let sent = telemetry.events("PUBLISH_NAMESPACE_OK sent");
        let received = telemetry.events("PUBLISH_NAMESPACE_OK received");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].field("track_namespace"), Some("a-b"));
        assert_eq!(sent[0].field("request_id"), received[0].field("request_id"));
    }

    #[tokio::test]
    async fn error_is_logged_with_its_code_and_reason() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("response-guard-error-log").await;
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
        handler
            .error(RequestErrorCode::Unauthorized, "denied".to_string())
            .await
            .unwrap();
        let _ = request.await.unwrap();

        // Assert
        let sent = telemetry.events("PUBLISH_NAMESPACE_ERROR sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].field("track_namespace"), Some("a-b"));
        assert_eq!(sent[0].field("error_code"), Some("Unauthorized"));
        assert_eq!(sent[0].field("error_reason"), Some("denied"));
    }

    #[tokio::test]
    async fn a_second_answer_sends_nothing() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("response-guard-answer-once").await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["a", "b"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };
        handler
            .error(RequestErrorCode::Unauthorized, "denied".to_string())
            .await
            .unwrap();

        // Act
        let second = handler.ok().await;
        let _ = request.await.unwrap();

        // Assert: the first answer wins; the second returns Ok without sending
        assert!(second.is_ok());
        assert_eq!(telemetry.events("PUBLISH_NAMESPACE_ERROR sent").len(), 1);
        assert!(telemetry.events("PUBLISH_NAMESPACE_OK sent").is_empty());
    }

    #[tokio::test]
    async fn dropping_a_clone_while_another_lives_does_not_auto_reject() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) = spawn_connected_native_sessions("response-guard-clone-drop").await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["a", "b"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };
        let clone = handler.clone();

        // Act
        drop(handler);
        clone.ok().await.unwrap();
        request.await.unwrap().unwrap();

        // Assert
        assert_eq!(telemetry.events("PUBLISH_NAMESPACE_OK sent").len(), 1);
        assert!(telemetry.events("PUBLISH_NAMESPACE_ERROR sent").is_empty());
    }

    #[tokio::test]
    async fn dropping_every_clone_unanswered_auto_rejects_once() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) =
            spawn_connected_native_sessions("response-guard-auto-reject-once").await;
        let publisher = client.publisher();
        let request = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["a", "b"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };
        let clone = handler.clone();

        // Act
        drop(handler);
        drop(clone);
        let _ = request.await.unwrap();

        // Assert
        let sent = telemetry.events("PUBLISH_NAMESPACE_ERROR sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].field("error_code"), Some("NotSupported"));
    }

    #[tokio::test]
    async fn auto_reject_of_a_dropped_handler_is_logged() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) =
            spawn_connected_native_sessions("response-guard-auto-reject-log").await;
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
        drop(handler);
        let _ = request.await.unwrap();

        // Assert
        let sent = telemetry.events("PUBLISH_NAMESPACE_ERROR sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].field("error_code"), Some("NotSupported"));
    }
}
