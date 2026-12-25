use std::sync::Arc;

use futures::{StreamExt, stream};
use tracing::{Instrument, Span};

use crate::modules::{
    executor::{self, JoinHandle},
    moqt::{
        control_plane::constants::TerminationErrorCode,
        data_plane::stream::stream_receiver::StreamReceiveError,
        domains::connection::{Connection, WireRequestId},
        runtime::dispatch::{
            fetch_notifier, incoming_object::IncomingObject, subscription_notifier,
        },
        version::IncomingStream,
    },
    transport::transport_connection::BoxedReceiveStream,
};

pub(crate) struct UniStreamReceiveTask;

impl UniStreamReceiveTask {
    pub(crate) fn run(connection: Arc<Connection>, session_span: Span) -> JoinHandle {
        executor::spawn(
            "Uni Stream Receiver",
            async move {
                tracing::debug!("Uni Stream Receiver started");
                let accepted_streams = stream::unfold(&connection, |connection| async move {
                    match connection.transport.accept_uni().await {
                        Ok(stream) => {
                            tracing::debug!("accepted incoming uni stream");
                            Some((stream, connection))
                        }
                        Err(error) => {
                            tracing::debug!(%error, "Uni Stream Receiver stopped: the session ended");
                            None
                        }
                    }
                });
                // A peer can send a stream's header after data on higher-priority
                // streams, so a missing header must not block the streams accepted
                // after it. accept_uni is not cancel-safe on the browser transport, so
                // its future must never be dropped before it resolves, as a select!
                // loop would do.
                accepted_streams
                    .for_each_concurrent(None, |stream| async {
                        Self::on_stream_received(&connection, stream).await;
                    })
                    .await;
            }
            .instrument(session_span),
        )
    }

    #[tracing::instrument(level = "debug", name = "on_stream_received", skip_all)]
    async fn on_stream_received(connection: &Arc<Connection>, stream: BoxedReceiveStream) {
        let incoming = match connection.control.version().accept_uni_stream(stream).await {
            Ok(Some(incoming)) => incoming,
            Ok(None) => {
                tracing::debug!("Stream finished before its header");
                return;
            }
            Err(error @ StreamReceiveError::Closed(_)) => {
                tracing::debug!(%error, "Stream ended before its header");
                return;
            }
            Err(
                error @ (StreamReceiveError::Decode(_) | StreamReceiveError::ProtocolViolation(_)),
            ) => {
                tracing::error!(%error, "Failed to decode the stream header");
                // An unknown stream type is a protocol violation (draft-14 §10,
                // draft-18 §3.4), as is any other header that does not decode.
                connection.close_with_error(
                    TerminationErrorCode::ProtocolViolation,
                    "malformed stream header",
                );
                return;
            }
            Err(StreamReceiveError::MalformedTrack(_)) => {
                unreachable!("only the objects after the header are checked for a malformed track")
            }
        };

        match incoming {
            IncomingStream::Subgroup(track_alias, receiver) => {
                tracing::debug!(track_alias = track_alias.get(), "received subgroup header");
                subscription_notifier::notify(
                    connection,
                    track_alias,
                    IncomingObject::Subgroup(receiver),
                )
                .await;
            }
            IncomingStream::Fetch(receiver) => {
                fetch_notifier::notify(
                    connection,
                    WireRequestId::new(receiver.request_id),
                    receiver,
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::object::StreamPriority;
    use bytes::{Bytes, BytesMut};

    use crate::{
        SessionEvent,
        modules::test_support::{
            DISCONNECT_TIMEOUT, DRAFTS, HANDSHAKE_TIMEOUT, PublishedTrack, connected_sessions,
            location, published_track, published_track_between, send_subgroup_object,
            spawn_connected_draft18_sessions, subscribed_track_reader,
        },
        object::{ExtensionHeaders, ForwardingPreference, Object, ObjectStatus},
    };

    async fn a_later_stream_is_read_while_an_earlier_one_has_no_header(track: PublishedTrack) {
        // Arrange
        let factory = track.client.publisher().create_stream(&track.published);
        let _headerless = factory.next(StreamPriority::NEUTRAL).await.unwrap();
        let object = Object {
            location: location(1, 0),
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::from_static(b"g1-o0"),
            ends_group: false,
        };

        // Act
        send_subgroup_object(&track.client, &track.published, &object).await;
        let object = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let mut reader = subscribed_track_reader(&track.server, &track.accepted).await;
            reader.next_object().await
        })
        .await;

        // Assert
        let object = object
            .expect("the later stream is read within the timeout")
            .unwrap()
            .expect("track still open");
        assert_eq!(object.payload, Bytes::from_static(b"g1-o0"));
    }

    #[tokio::test]
    async fn a_stream_without_its_header_does_not_hold_back_later_streams() {
        a_later_stream_is_read_while_an_earlier_one_has_no_header(
            published_track("uni-header-pending").await,
        )
        .await;
    }

    #[tokio::test]
    async fn a_draft18_stream_without_its_header_does_not_hold_back_later_streams() {
        let (client, server) =
            spawn_connected_draft18_sessions("uni-header-pending-draft18", "moqt").await;
        a_later_stream_is_read_while_an_earlier_one_has_no_header(
            published_track_between(client, server).await,
        )
        .await;
    }

    #[tokio::test]
    async fn a_stream_of_an_unknown_type_closes_the_session() {
        for version in DRAFTS {
            // Arrange: neither draft defines stream type 0x02
            let (client, server) = connected_sessions("uni-unknown-type", version).await;
            let mut stream = client
                .subscriber()
                .session
                .connection()
                .transport
                .open_uni()
                .await
                .unwrap();

            // Act
            stream.send(&BytesMut::from(&[0x02, 0][..])).await.unwrap();

            // Assert
            let event = tokio::time::timeout(DISCONNECT_TIMEOUT, server.receive_event())
                .await
                .expect("no session event")
                .unwrap();
            assert!(
                matches!(event, SessionEvent::ProtocolViolation()),
                "{event:?}"
            );
        }
    }
}
