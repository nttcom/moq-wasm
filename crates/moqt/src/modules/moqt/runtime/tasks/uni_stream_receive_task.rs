use crate::modules::moqt::control_plane::constants::TerminationErrorCode;
use crate::modules::moqt::version::draft18::codec::CloseCode;
use std::sync::Arc;

use futures::{StreamExt, stream};
use tracing::{Instrument, Span};

use crate::{
    modules::executor::{self, JoinHandle},
    modules::moqt::{
        data_plane::stream::stream_receiver::StreamReceiveError,
        domains::connection::Connection,
        runtime::dispatch::{
            fetch_notifier, incoming_object::IncomingObject, subscription_notifier,
        },
        version::IncomingStream,
    },
    modules::transport::transport_connection::BoxedReceiveStream,
};

pub(crate) struct UniStreamReceiveTask;

impl UniStreamReceiveTask {
    /// Reads `early_streams`, accepted during setup, and every stream after.
    pub(crate) fn run(
        connection: Arc<Connection>,
        early_streams: Vec<BoxedReceiveStream>,
        session_span: Span,
    ) -> JoinHandle {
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
                stream::iter(early_streams)
                    .chain(accepted_streams)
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
        let version = connection.control.version();
        let accepted = version
            .accept_uni_stream(stream, Arc::downgrade(connection))
            .await;
        let incoming = match accepted {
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
                connection.close_for_violation(
                    Some(CloseCode::InvalidStreamHeader),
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
            IncomingStream::Subgroup(receiver) => {
                tracing::debug!(
                    track_alias = receiver.track_alias,
                    "received subgroup header"
                );
                subscription_notifier::notify(
                    connection,
                    receiver.track_alias,
                    IncomingObject::Subgroup(receiver),
                )
                .await;
            }
            IncomingStream::Fetch(receiver) => {
                fetch_notifier::notify(connection, receiver.request_id, receiver).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::object::StreamPriority;
    use bytes::{Bytes, BytesMut};

    use crate::{
        SessionEvent, TrackNamespace, Version,
        fetch::FetchOption,
        modules::{
            moqt::{domains::connection::LogicalId, version::draft18::codec},
            test_support::{
                DISCONNECT_TIMEOUT, DRAFTS, HANDSHAKE_TIMEOUT, PublishedTrack, connected_sessions,
                data_receiver, location, next_event, next_subgroup, published_track,
                published_track_between, send_subgroup_object, spawn_connected_draft18_sessions,
                subscribed_track_reader, within,
            },
            transport::transport_connection::BoxedSendStream,
        },
        object::{DataReceiver, ExtensionHeaders, ForwardingPreference, Object, ObjectStatus},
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

    /// The client's subscription to the server's track, a stream the server
    /// writes by hand, and its SUBGROUP_HEADER with properties (0x11) of
    /// Group 0, Priority 0.
    async fn raw_subgroup_stream(
        name: &str,
        version: Version,
    ) -> (PublishedTrack, DataReceiver, BoxedSendStream, BytesMut) {
        let (client, server) = connected_sessions(name, version).await;
        let track = published_track_between(server, client).await;
        let receiver = data_receiver(&track.server, &track.accepted).await;
        let mut header = BytesMut::from(&[0x11][..]);
        codec::put_vi64(&mut header, track.published.track_alias());
        header.extend_from_slice(&[0, 0]);
        let stream = track
            .client
            .publisher()
            .session
            .connection()
            .transport
            .open_uni()
            .await
            .unwrap();
        (track, receiver, stream, header)
    }

    /// Reads the next subgroup stream to its end, and whether that was an error.
    async fn fails(receiver: &mut DataReceiver) -> bool {
        let mut subgroup = next_subgroup(receiver).await;
        loop {
            match subgroup.receive().await {
                Ok(Some(_)) => {}
                ended => break ended.is_err(),
            }
        }
    }

    #[tokio::test]
    async fn a_draft18_object_that_breaks_no_must_leaves_the_receiving_session_open() {
        let mut over_limit = BytesMut::from(&[0, 0][..]);
        codec::put_vi64(&mut over_limit, 16 * 1024 * 1024 + 1);
        for (case, object, finished) in [
            // ID Delta 0, no properties, 1 byte of a 2-byte Payload
            (
                "a FIN inside the Object, SHOULD in §11.4",
                vec![0, 0, 2, b'x'],
                true,
            ),
            (
                "a Payload Length over the local limit",
                over_limit.to_vec(),
                false,
            ),
            (
                "Object Status 0x7, SHOULD in §11.2.1.1",
                vec![0, 0, 0, 7],
                false,
            ),
        ] {
            // Arrange
            let (track, mut receiver, mut stream, header) =
                raw_subgroup_stream("uni-object-no-violation", Version::Draft18).await;
            let bytes = [&header[..], &object].concat();

            // Act
            stream.send(&BytesMut::from(&bytes[..])).await.unwrap();
            if finished {
                stream.close().unwrap();
            }
            let failed = within(fails(&mut receiver)).await;

            // Assert
            assert!(failed, "{case}");
            // `track.server` is the subscribing side here
            let subscriber = track.server.subscriber();
            assert!(!subscriber.session.connection().closed_locally(), "{case}");
        }
    }

    #[tokio::test]
    async fn a_draft18_subgroup_object_breaking_a_must_closes_the_receiving_session() {
        // Each Object: ID Delta, Properties Length, Properties, Payload Length,
        // then Payload or Object Status
        const MAX: [u8; 9] = [0xFF; 9];
        let past_u64 = [&[0, 1, b'x'][..], &[0, 0, 1, b'y']].concat();
        for (rule, objects) in [
            (
                "properties on an End of Group, §11.2.1.2",
                vec![0, 2, 0x0C, 1, 0, 3],
            ),
            (
                "properties on an unknown Object Status, §11.2.1.2",
                vec![0, 2, 0x0C, 1, 0, 7],
            ),
            (
                "an Object ID above 2^64-1, §11.4.2",
                [&MAX[..], &past_u64[..]].concat(),
            ),
            (
                "a property type above 2^64-1, §1.4.3",
                [&[0, 12, 0x0C, 1][..], &MAX, &[1, 1, b'x']].concat(),
            ),
            // Type 0x0B, Length 65536
            (
                "a property value over 2^16-1 bytes, §1.4.3",
                vec![0, 4, 0x0B, 0xC1, 0, 0],
            ),
        ] {
            // Arrange
            let (track, mut receiver, mut stream, header) =
                raw_subgroup_stream("uni-object-violation", Version::Draft18).await;
            let bytes = [&header[..], &objects].concat();

            // Act
            stream.send(&BytesMut::from(&bytes[..])).await.unwrap();
            let failed = within(fails(&mut receiver)).await;
            let closed = within(track.client.closed()).await.code;

            // Assert: PROTOCOL_VIOLATION (0x3), §3.5
            assert!(failed, "{rule}");
            assert_eq!(closed, Some(0x3), "{rule}");
        }
    }

    #[tokio::test]
    async fn a_draft18_fetch_object_breaking_a_must_closes_the_receiving_session() {
        for (rule, object) in [
            // Flags 0x10, Priority 0, an empty Payload
            (
                "a first Object that refers to a prior one, §11.4.4.1",
                vec![0x10, 0, 0],
            ),
            // Flags 0x80 as a two-byte integer
            ("unknown Serialization Flags, §11.4.4", vec![0x80, 0x80]),
        ] {
            // Arrange: the client fetches from the server
            let (client, server) =
                connected_sessions("uni-fetch-violation", Version::Draft18).await;
            let mut subscriber = client.subscriber();
            let fetch = tokio::spawn(async move {
                let handle = subscriber
                    .fetch(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        location(0, 0),
                        location(1, 0),
                        FetchOption::default(),
                    )
                    .await
                    .unwrap();
                subscriber.accept_fetch_receiver(&handle).await.unwrap()
            });
            let SessionEvent::Fetch(handler) = next_event(&server).await else {
                panic!("expected FETCH from the client");
            };
            handler.ok(false, location(1, 0)).await.unwrap();
            let (connection, request_id) = server
                .publisher()
                .session
                .connection_of(LogicalId::new(handler.request_id))
                .unwrap();
            // FETCH_HEADER, then the Object
            let mut bytes = BytesMut::from(&[0x05][..]);
            codec::put_vi64(&mut bytes, request_id);
            bytes.extend_from_slice(&object);
            let mut stream = connection.transport.open_uni().await.unwrap();

            // Act
            stream.send(&bytes).await.unwrap();
            let mut receiver = within(fetch).await.unwrap();
            let fetched = within(receiver.receive()).await;
            let closed = within(server.closed()).await.code;

            // Assert: PROTOCOL_VIOLATION (0x3), §3.5
            assert!(fetched.is_err(), "{rule}: {fetched:?}");
            assert_eq!(closed, Some(0x3), "{rule}");
        }
    }

    #[tokio::test]
    async fn a_draft23_object_that_breaks_no_must_leaves_the_receiving_session_open() {
        let mut over_limit = BytesMut::from(&[0, 0][..]);
        codec::put_vi64(&mut over_limit, 16 * 1024 * 1024 + 1);
        for (case, object, finished) in [
            // ID Delta 0, no properties, 1 byte of a 2-byte Payload
            ("a FIN inside the Object", vec![0, 0, 2, b'x'], true),
            (
                "a Payload Length over the local limit",
                over_limit.to_vec(),
                false,
            ),
        ] {
            // Arrange
            let (track, mut receiver, mut stream, header) =
                raw_subgroup_stream("uni-object-no-violation", Version::Draft23).await;
            let bytes = [&header[..], &object].concat();

            // Act
            stream.send(&BytesMut::from(&bytes[..])).await.unwrap();
            if finished {
                stream.close().unwrap();
            }
            let failed = within(fails(&mut receiver)).await;

            // Assert: §11.3 only says SHOULD for the FIN
            assert!(failed, "{case}");
            // `track.server` is the subscribing side here
            let subscriber = track.server.subscriber();
            assert!(!subscriber.session.connection().closed_locally(), "{case}");
        }
    }

    #[tokio::test]
    async fn a_draft23_subgroup_object_breaking_a_rule_closes_the_receiving_session() {
        // Each Object: ID Delta, Properties Length, Properties, Payload Length,
        // then Payload or Object Status
        const MAX: [u8; 9] = [0xFF; 9];
        let past_u64 = [&[0, 1, b'x'][..], &[0, 0, 1, b'y']].concat();
        for (rule, objects, code) in [
            ("Object Status 0x7, §11.1.1", vec![0, 0, 0, 7], 0x202),
            (
                "End of Group with a property, §11.1.2",
                vec![0, 2, 0x0C, 1, 0, 3],
                0x202,
            ),
            (
                "an Object ID above 2^64-1, §11.3.1",
                [&MAX[..], &past_u64[..]].concat(),
                0x400,
            ),
            (
                "a property type above 2^64-1, §8.3",
                [&[0, 12, 0x0C, 1][..], &MAX, &[1, 1, b'x']].concat(),
                0x400,
            ),
        ] {
            // Arrange
            let (track, mut receiver, mut stream, header) =
                raw_subgroup_stream("uni-object-violation", Version::Draft23).await;
            let bytes = [&header[..], &objects].concat();

            // Act
            stream.send(&BytesMut::from(&bytes[..])).await.unwrap();
            let failed = within(fails(&mut receiver)).await;
            let closed = within(track.client.closed()).await.code;

            // Assert
            assert!(failed, "{rule}");
            assert_eq!(closed, Some(code), "{rule}");
        }
    }

    #[tokio::test]
    async fn a_draft23_fetch_object_breaking_a_rule_closes_the_receiving_session() {
        // Arrange: the client fetches from the server
        let (client, server) = connected_sessions("uni-fetch-violation", Version::Draft23).await;
        let mut subscriber = client.subscriber();
        let fetch = tokio::spawn(async move {
            let handle = subscriber
                .fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(0, 0),
                    location(1, 0),
                    FetchOption::default(),
                )
                .await
                .unwrap();
            subscriber.accept_fetch_receiver(&handle).await.unwrap()
        });
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH from the client");
        };
        handler.ok(false, location(1, 0)).await.unwrap();
        let (connection, request_id) = server
            .publisher()
            .session
            .connection_of(LogicalId::new(handler.request_id))
            .unwrap();
        // FETCH_HEADER, then an Object that takes its Object ID from a prior one
        let mut bytes = BytesMut::from(&[0x05][..]);
        codec::put_vi64(&mut bytes, request_id);
        bytes.extend_from_slice(&[0x10, 0, 0]);
        let mut stream = connection.transport.open_uni().await.unwrap();

        // Act
        stream.send(&bytes).await.unwrap();
        let mut receiver = within(fetch).await.unwrap();
        let fetched = within(receiver.receive()).await;
        let closed = within(server.closed()).await.code;

        // Assert: MALFORMED_OBJECT, §11.4.1.1
        assert!(fetched.is_err(), "{fetched:?}");
        assert_eq!(closed, Some(0x201));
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
