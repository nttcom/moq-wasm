use std::sync::Arc;

use crate::modules::moqt::{
    data_plane::stream::fetch_data_receiver::FetchDataReceiver, domains::connection::Connection,
    version::ControlChannel,
};
#[cfg(test)]
use crate::modules::test_support::pending_fetch_steps::PendingFetchStep;

#[tracing::instrument(
    level = "debug",
    name = "moqt.fetch_notifier.notify",
    skip_all,
    fields(request_id = request_id)
)]
pub(crate) async fn notify(
    connection: &Arc<Connection>,
    request_id: u64,
    mut fetch_data_receiver: FetchDataReceiver,
) {
    let sender = connection
        .fetch_notification_map
        .lock()
        .expect("fetch_notification_map poisoned")
        .remove(&request_id);
    if let Some(sender) = sender {
        #[cfg(test)]
        connection
            .pending_fetch_steps
            .before(PendingFetchStep::Notify)
            .await;
        fetch_data_receiver.arrived_on(
            connection.generation,
            ControlChannel::fetch_request_end(connection, request_id),
        );
        if let Err(e) = sender.send(fetch_data_receiver) {
            tracing::warn!(error = %e, "failed to notify a fetch stream");
        }
    } else {
        if connection.control.wrote_request_id(request_id) {
            tracing::debug!(request_id, "stopping the stream of a FETCH no longer open");
        } else {
            tracing::error!(request_id, "no fetch stream sender for the request");
        }
        fetch_data_receiver.stop();
    }
}

#[cfg(test)]
mod tests {
    use crate::TrackNamespace;
    use crate::{
        Session, SessionEvent, Version,
        fetch::{FetchHandle, FetchHandler, FetchOption},
        modules::{
            moqt::{
                control_plane::error_codes::DataStreamResetCode,
                data_plane::stream::stream_sender::StreamSender,
                version::draft18::objects::encode_fetch_header,
            },
            test_support::{
                DRAFTS, capture_telemetry, connected_sessions, location, next_event, within,
            },
            transport::transport_send_stream::TransportSendError,
        },
    };
    use bytes::BytesMut;

    const NO_SENDER: &str = "no fetch stream sender for the request";
    const NO_LONGER_OPEN: &str = "stopping the stream of a FETCH no longer open";

    /// Dropping a quinn stream stops it with 0, so CANCELLED tells an
    /// explicit stop.
    fn stop_code(error: &anyhow::Error) -> Option<u64> {
        match TransportSendError::in_chain(error) {
            Some(TransportSendError::Stopped { code }) => *code,
            _ => None,
        }
    }

    fn cancelled() -> Option<u64> {
        Some(Version::Draft18.data_stream_reset_code(DataStreamResetCode::Cancelled))
    }

    /// The error that ends a fetch stream opened without the request open, as
    /// a publisher that has not seen the cancellation would.
    async fn stopped_fetch_stream(server: &Session, request_id: u64) -> anyhow::Error {
        let connection = server.context().connection();
        let stream = StreamSender::new(connection.open_uni(0).await.unwrap());
        stream.send(&encode_fetch_header(request_id)).await.unwrap();
        loop {
            if let Err(error) = stream.send(&BytesMut::from(&b"\0"[..])).await {
                return error.into();
            }
            tokio::task::yield_now().await;
        }
    }

    async fn answered_fetch(client: &Session, server: &Session) -> (FetchHandle, FetchHandler) {
        let mut subscriber = client.subscriber();
        let (handle, handler) = within(async {
            tokio::join!(
                subscriber.fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    location(1, 0),
                    FetchOption::default(),
                ),
                async {
                    let SessionEvent::Fetch(handler) = next_event(server).await else {
                        panic!("expected FETCH from the client");
                    };
                    handler.ok(false, location(1, 0)).await.unwrap();
                    handler
                }
            )
        })
        .await;
        (handle.unwrap(), handler)
    }

    #[tokio::test]
    async fn the_stream_of_a_cancelled_fetch_is_stopped_without_an_error() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (client, server) =
            connected_sessions("fetch-notifier-cancelled", Version::Draft18).await;
        let (handle, handler) = answered_fetch(&client, &server).await;
        client.subscriber().fetch_cancel(&handle).await.unwrap();
        let SessionEvent::FetchCancel(_) = next_event(&server).await else {
            panic!("expected FETCH_CANCEL from the client");
        };

        // Act
        let stopped = within(stopped_fetch_stream(&server, handler.request_id)).await;

        // Assert
        assert!(telemetry.events(NO_SENDER).is_empty());
        let request_id = handler.request_id.to_string();
        let no_longer_open = telemetry.events(NO_LONGER_OPEN);
        assert_eq!(no_longer_open.len(), 1);
        assert_eq!(no_longer_open[0].field("request_id"), Some(&*request_id));
        assert_eq!(stop_code(&stopped), cancelled(), "{stopped:#}");
    }

    #[tokio::test]
    async fn the_stream_of_a_fetch_never_sent_is_stopped_with_an_error() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let (_client, server) =
            connected_sessions("fetch-notifier-never-sent", Version::Draft18).await;
        let never_sent = 1_000;

        // Act
        let stopped = within(stopped_fetch_stream(&server, never_sent)).await;

        // Assert
        let no_sender = telemetry.events(NO_SENDER);
        assert_eq!(no_sender.len(), 1);
        assert_eq!(no_sender[0].field("request_id"), Some("1000"));
        assert_eq!(stop_code(&stopped), cancelled(), "{stopped:#}");
    }

    #[tokio::test]
    async fn only_a_request_id_this_side_wrote_counts_as_written() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("fetch-notifier-written", version).await;
            let (_handle, handler) = answered_fetch(&client, &server).await;
            let control = &client.subscriber().session.connection().control;
            let written = handler.request_id;

            // Act / Assert
            assert!(control.wrote_request_id(written));
            assert!(!control.wrote_request_id(written + 1));
            assert!(!control.wrote_request_id(written + 2));
        }
    }
}
