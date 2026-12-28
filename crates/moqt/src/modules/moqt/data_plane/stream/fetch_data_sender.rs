use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

use crate::modules::executor;
use crate::modules::moqt::control_plane::error_codes::DataStreamResetCode;
use crate::modules::{
    moqt::{
        control_plane::control_messages::messages::parameters::location::Location,
        data_plane::{object::canonical_object::Object, stream::stream_sender::StreamSender},
        domains::{
            connection::{Connection, WireRequestId},
            session_context::SessionContext,
        },
        version::{FetchEncoder, Version},
    },
    transport::{transport_connection::BoxedSendStream, transport_send_stream::TransportSendError},
};
use futures::FutureExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnknownRange {
    /// The response marks the range unknown and goes on.
    Marked,
    /// The response was reset with UNKNOWN_OBJECT_STATUS and has ended.
    Reset,
}

/// Dropped without `close` or `reset`, the response is incomplete, so it is
/// reset with INTERNAL_ERROR.
pub struct FetchDataSender {
    version: Version,
    stream_sender: Arc<StreamSender>,
    encoder: tokio::sync::Mutex<FetchEncoder>,
    session: Weak<SessionContext>,
    connection: Weak<Connection>,
    request_id: WireRequestId,
    ended: AtomicBool,
}

impl FetchDataSender {
    // On wasm32 the browser transport is !Send, but the sender is shared with
    // the native build, where the tasks run on a multi-threaded executor.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) async fn new(
        session: Arc<SessionContext>,
        connection: &Arc<Connection>,
        send_stream: BoxedSendStream,
        request_id: WireRequestId,
    ) -> anyhow::Result<Self> {
        let version = connection.control.version();
        let stream_sender = Arc::new(StreamSender::held_until_acknowledged(
            send_stream,
            &connection.unacknowledged_streams,
        ));
        if !connection
            .control
            .attach_fetch_response(request_id, &stream_sender)
        {
            connection.stop_serving(connection.logical_request_id(request_id));
            session.note_served_changed();
            stream_sender
                .reset(version.data_stream_reset_code(DataStreamResetCode::Cancelled))
                .await?;
            anyhow::bail!("FETCH {} is no longer open", request_id.get());
        }
        let header = version.encode_fetch_header(request_id)?;
        if let Err(error) = stream_sender.send(&header).await {
            connection.control.fetch_response_failed(request_id).await;
            return Err(error.into());
        }
        Ok(Self {
            version,
            stream_sender,
            encoder: tokio::sync::Mutex::new(FetchEncoder::new(version)),
            session: Arc::downgrade(&session),
            connection: Arc::downgrade(connection),
            request_id,
            ended: AtomicBool::new(false),
        })
    }

    /// Sends `object` on this FETCH response. draft-14 sends a datagram
    /// object with its Object ID as the Subgroup ID (§10.4.4) and a
    /// zero-length object as its status; draft-18 carries only Normal
    /// objects and skips the others. Fails with `UnencodableObject` in its
    /// chain, having written nothing, when draft-14 cannot carry one of the
    /// object's fields.
    pub async fn send_object(&self, object: &Object) -> anyhow::Result<()> {
        let mut encoder = self.encoder.lock().await;
        let Some(bytes) = encoder.object(object)? else {
            return Ok(());
        };
        let sent = self.stream_sender.send(&bytes).await;
        drop(encoder);
        if let Err(TransportSendError::Stopped { .. }) = &sent {
            self.stopped_by_peer().await;
        }
        Ok(sent?)
    }

    /// Reports that the objects after the last one sent (or the start of the
    /// range) through `last` have unknown status, so they may exist
    /// (draft-18 §11.4.4.2 End of Unknown Range); objects after `last` can
    /// still be sent. Where the session's draft cannot say so (draft-14, or
    /// a draft-18 range ending in the group of the last object sent), the
    /// response is reset with UNKNOWN_OBJECT_STATUS instead (draft-18
    /// §10.12) and has ended.
    pub async fn report_unknown_range(&self, last: Location) -> anyhow::Result<UnknownRange> {
        let marker = self.encoder.lock().await.end_of_unknown_range(last);
        match marker {
            Some(bytes) => {
                self.stream_sender.send(&bytes).await?;
                Ok(UnknownRange::Marked)
            }
            None => {
                self.reset(DataStreamResetCode::UnknownObjectStatus).await?;
                Ok(UnknownRange::Reset)
            }
        }
    }

    /// Ends the response with FIN: every object of the range this side
    /// knows was sent. Fails when the peer has stopped the stream, which
    /// cancels the FETCH instead.
    pub async fn close(&self) -> anyhow::Result<()> {
        self.ended.store(true, Ordering::Relaxed);
        if let Some(Some(code)) = self.stream_sender.stopped().now_or_never() {
            self.stopped_by_peer().await;
            self.stop_serving();
            return Err(TransportSendError::Stopped { code: Some(code) }.into());
        }
        if let Err(error) = self.stream_sender.close().await {
            self.failed().await;
            return Err(error.into());
        }
        response_ended(&self.connection, &self.session, self.request_id).await
    }

    #[cfg(test)]
    pub(crate) fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    fn stop_serving(&self) {
        stop_serving(&self.connection, &self.session, self.request_id);
    }

    async fn failed(&self) {
        if let Some(connection) = self.connection.upgrade() {
            connection
                .control
                .fetch_response_failed(self.request_id)
                .await;
        }
        self.stop_serving();
    }

    async fn stopped_by_peer(&self) {
        if let Some(connection) = self.connection.upgrade() {
            connection
                .control
                .fetch_response_stopped(&connection, self.request_id)
                .await;
        }
    }

    pub async fn reset(&self, code: DataStreamResetCode) -> anyhow::Result<()> {
        self.ended.store(true, Ordering::Relaxed);
        if let Err(error) = self
            .stream_sender
            .reset(self.version.data_stream_reset_code(code))
            .await
        {
            self.failed().await;
            return Err(error.into());
        }
        response_ended(&self.connection, &self.session, self.request_id).await
    }

    /// Ends the response when the requester cancelled the FETCH. draft-14
    /// §10.4.3 resets the open response with `CANCELLED`; draft-18 §5.2
    /// already reset it when the requester stopped the request stream
    /// (`STOP_SENDING`), so the stream is not reset twice.
    pub async fn cancel(&self) -> anyhow::Result<()> {
        if self.ended.load(Ordering::Relaxed) {
            return Ok(());
        }
        match self.version {
            Version::Draft14 => self.reset(DataStreamResetCode::Cancelled).await,
            Version::Draft18 => {
                self.ended.store(true, Ordering::Relaxed);
                self.stop_serving();
                Ok(())
            }
        }
    }
}

impl Drop for FetchDataSender {
    fn drop(&mut self) {
        if self.ended.load(Ordering::Relaxed) {
            return;
        }
        let stream_sender = self.stream_sender.clone();
        let code = self
            .version
            .data_stream_reset_code(DataStreamResetCode::InternalError);
        let connection = self.connection.clone();
        let session = self.session.clone();
        let request_id = self.request_id;
        let spawned = executor::try_spawn("reset an unfinished FETCH response", async move {
            if let Err(error) = stream_sender.reset(code).await {
                tracing::debug!(%error, "could not reset an unfinished FETCH response");
            }
            if let Err(error) = response_ended(&connection, &session, request_id).await {
                tracing::debug!(%error, "could not end the request of a FETCH response");
            }
        });
        if spawned.is_none() {
            self.stop_serving();
        }
    }
}

fn stop_serving(
    connection: &Weak<Connection>,
    session: &Weak<SessionContext>,
    request_id: WireRequestId,
) {
    if let Some(connection) = connection.upgrade() {
        connection.stop_serving(connection.logical_request_id(request_id));
    }
    if let Some(session) = session.upgrade() {
        session.note_served_changed();
    }
}

async fn response_ended(
    connection: &Weak<Connection>,
    session: &Weak<SessionContext>,
    request_id: WireRequestId,
) -> anyhow::Result<()> {
    let result = match connection.upgrade() {
        Some(connection) => connection.control.fetch_response_ended(request_id).await,
        None => Ok(()),
    };
    stop_serving(connection, session, request_id);
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{TrackName, TrackNamespace};
    use std::time::Duration;

    use bytes::Bytes;

    use super::{FetchDataSender, UnknownRange};
    use crate::{
        Session, SessionEvent,
        fetch::{FetchHandler, FetchOption},
        modules::{
            moqt::{
                control_plane::control_messages::messages::parameters::location::Location,
                data_plane::object::{
                    canonical_object::{ForwardingPreference, Object},
                    object_status::ObjectStatus,
                },
                domains::connection::LogicalRequestId,
                version::Version,
            },
            test_support::{
                next_event, spawn_connected_draft18_sessions, spawn_connected_native_sessions,
            },
            transport::transport_send_stream::MockTransportSendStream,
        },
    };

    fn recording_stream() -> (
        MockTransportSendStream,
        tokio::sync::mpsc::UnboundedReceiver<u64>,
    ) {
        let (reset_sender, reset_receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut stream = MockTransportSendStream::new();
        stream.expect_send().returning(|_| Ok(()));
        stream.expect_reset().returning(move |code| {
            let _ = reset_sender.send(code);
            Ok(())
        });
        (stream, reset_receiver)
    }

    async fn answering_fetch(
        client: &Session,
        server: &Session,
        stream: MockTransportSendStream,
    ) -> (FetchHandler, FetchDataSender) {
        let mut subscriber = client.subscriber();
        tokio::spawn(async move {
            let _ = subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    TrackName::from("track"),
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    Location {
                        group_id: 2,
                        object_id: 0,
                    },
                    FetchOption::default(),
                )
                .await;
        });
        let SessionEvent::Fetch(handler) = next_event(server).await else {
            panic!("expected FETCH");
        };
        let (connection, wire_request_id) = server
            .publisher()
            .session
            .connection_of(LogicalRequestId::new(handler.request_id))
            .unwrap();
        let sender = FetchDataSender::new(
            server.publisher().session.clone(),
            &connection,
            Box::new(stream),
            wire_request_id,
        )
        .await
        .unwrap();
        (handler, sender)
    }

    #[tokio::test]
    async fn a_fetch_sender_dropped_unended_resets_with_internal_error() {
        for (version, (client, server)) in [
            (
                Version::Draft14,
                spawn_connected_native_sessions("fetch-sender-dropped-14").await,
            ),
            (
                Version::Draft18,
                spawn_connected_draft18_sessions("fetch-sender-dropped-18", "moqt").await,
            ),
        ] {
            // Arrange
            assert_eq!(
                server.publisher().session.connection().control.version(),
                version
            );
            let (stream, mut reset_receiver) = recording_stream();
            let (_handler, sender) = answering_fetch(&client, &server, stream).await;

            // Act
            drop(sender);
            let reset = tokio::time::timeout(Duration::from_secs(3), reset_receiver.recv()).await;

            // Assert: INTERNAL_ERROR (0x0) in draft-14 §10.4.3 and draft-18 §3.3.3
            assert_eq!(reset, Ok(Some(0x0)), "{version:?}");
        }
    }

    #[tokio::test]
    async fn cancelling_a_fetch_sender_resets_the_response_with_cancelled() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("fetch-sender-cancel-14").await;
        let (stream, mut reset_receiver) = recording_stream();
        let (_handler, sender) = answering_fetch(&client, &server, stream).await;

        // Act
        sender.cancel().await.unwrap();
        drop(sender);
        tokio::task::yield_now().await;

        // Assert: draft-14 §10.4.3 CANCELLED (0x1), once
        assert_eq!(reset_receiver.try_recv(), Ok(0x1));
        assert!(reset_receiver.try_recv().is_err(), "reset once");
    }

    #[tokio::test]
    async fn cancelling_a_fetch_sender_after_stop_sending_does_not_reset_again() {
        // Arrange: the draft-18 requester stopped its request stream, so the
        // session already reset the response stream with CANCELLED
        let (client, server) =
            spawn_connected_draft18_sessions("fetch-sender-cancel-18", "moqt").await;
        let (stream, mut reset_receiver) = recording_stream();
        let (handler, sender) = answering_fetch(&client, &server, stream).await;
        let (connection, wire_request_id) = server
            .publisher()
            .session
            .connection_of(LogicalRequestId::new(handler.request_id))
            .unwrap();
        connection
            .control
            .fetch_response_stopped(&connection, wire_request_id)
            .await;
        assert_eq!(reset_receiver.try_recv(), Ok(0x1));

        // Act
        sender.cancel().await.unwrap();
        drop(sender);
        tokio::task::yield_now().await;

        // Assert: draft-18 §5.2, the response is not reset twice
        assert!(reset_receiver.try_recv().is_err(), "reset twice");
    }

    #[tokio::test]
    async fn an_unknown_range_the_draft_cannot_express_resets_with_unknown_object_status() {
        // Arrange: draft-14 has no End of Unknown Range; on draft-18 the range
        // ends in the group of the object sent before it
        for (version, (client, server), wire_code) in [
            (
                Version::Draft14,
                spawn_connected_native_sessions("fetch-sender-unknown-14").await,
                0x0,
            ),
            (
                Version::Draft18,
                spawn_connected_draft18_sessions("fetch-sender-unknown-18", "moqt").await,
                0x6,
            ),
        ] {
            let (stream, mut reset_receiver) = recording_stream();
            let (_handler, sender) = answering_fetch(&client, &server, stream).await;
            sender
                .send_object(&Object {
                    location: Location {
                        group_id: 1,
                        object_id: 0,
                    },
                    forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
                    publisher_priority: 128,
                    status: ObjectStatus::Normal,
                    extension_headers: Default::default(),
                    payload: Bytes::from_static(b"o"),
                    ends_group: false,
                })
                .await
                .unwrap();

            // Act
            let reported = sender
                .report_unknown_range(Location {
                    group_id: 1,
                    object_id: 4,
                })
                .await;

            // Assert: draft-18 §10.12, §3.3.3 UNKNOWN_OBJECT_STATUS (0x6);
            // draft-14 §10.4.3 defines no such code and gets INTERNAL_ERROR (0x0)
            assert_eq!(reported.unwrap(), UnknownRange::Reset, "{version:?}");
            assert_eq!(reset_receiver.try_recv(), Ok(wire_code), "{version:?}");
            drop(sender);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                reset_receiver.try_recv().is_err(),
                "reset once: {version:?}"
            );
        }
    }
}
