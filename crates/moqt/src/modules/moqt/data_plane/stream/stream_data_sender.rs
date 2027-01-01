use bytes::{Bytes, BytesMut};

use crate::modules::moqt::control_plane::error_codes::DataStreamResetCode;
use crate::modules::moqt::data_plane::stream::unacknowledged_streams::UnacknowledgedStreams;
use crate::modules::transport::transport_connection::BoxedSendStream;
use crate::modules::transport::transport_send_stream::SHARED_PIECE_MIN_LEN;
use std::marker::PhantomData;

use crate::modules::moqt::{
    data_plane::{
        object::canonical_object::{Object, SubgroupStart},
        stream::stream_sender::StreamSender,
        stream_priority::StreamPriority,
    },
    domains::{connection::WireTrackAlias, send_targets::any_sent},
    version::{SubgroupEncoder, Version},
};

/// Typestate: header not yet sent.
pub struct Uninitialized;
/// Typestate: header has been sent.
pub struct HeaderSent;

/// A payload shorter than this is copied into one buffer with its head.
const SHARED_PAYLOAD_MIN_LEN: usize = 1024;

pub type SubgroupHeaderSender = StreamDataSender<Uninitialized>;
pub type SubgroupObjectSender = StreamDataSender<HeaderSent>;

/// In the `S = Uninitialized` state the header can be sent; `start` consumes
/// the sender and returns it in the `S = HeaderSent` state. Objects can only
/// be sent in the `HeaderSent` state, so the invariant that the header is
/// always sent first is enforced at compile time.
///
/// While a session migrates, one sender writes the same subgroup to a stream
/// on each connection that takes the track (draft-22 §7.6.1). A stream that
/// fails is dropped as long as another one is left; the failure is returned
/// when it was the last.
pub struct StreamDataSender<S = Uninitialized> {
    streams: Vec<WireStream>,
    payload_remaining: usize,
    _state: PhantomData<S>,
}

pub(crate) struct WireStream {
    stream_sender: StreamSender,
    encoder: SubgroupEncoder,
}

impl WireStream {
    pub(crate) fn new(
        version: Version,
        track_alias: WireTrackAlias,
        send_stream: BoxedSendStream,
        unacknowledged: &UnacknowledgedStreams,
    ) -> Self {
        Self {
            stream_sender: StreamSender::held_until_acknowledged(send_stream, unacknowledged),
            encoder: SubgroupEncoder::new(version, track_alias),
        }
    }
}

impl<S> StreamDataSender<S> {
    async fn send_encoded(
        &mut self,
        payload: &Bytes,
        mut encode: impl FnMut(&mut SubgroupEncoder) -> anyhow::Result<BytesMut>,
    ) -> anyhow::Result<()> {
        let mut results = Vec::with_capacity(self.streams.len());
        for stream in &mut self.streams {
            let result = match encode(&mut stream.encoder) {
                Ok(head) if payload.len() >= SHARED_PAYLOAD_MIN_LEN => {
                    let mut chunks = [head.freeze(), payload.clone()];
                    let sent = stream.stream_sender.send_chunks(&mut chunks).await;
                    sent.map_err(Into::into)
                }
                Ok(mut head) => {
                    head.extend_from_slice(payload);
                    let sent = stream.stream_sender.send_chunks(&mut [head.freeze()]).await;
                    sent.map_err(Into::into)
                }
                Err(error) => Err(error),
            };
            results.push(result);
        }
        self.settle(results)
    }

    fn settle(&mut self, results: Vec<anyhow::Result<()>>) -> anyhow::Result<()> {
        if results.iter().all(Result::is_err) {
            return any_sent(results);
        }
        let mut results = results.into_iter();
        self.streams.retain(|_| match results.next() {
            Some(Err(error)) => {
                tracing::debug!(%error, "dropping one stream of a subgroup sent on several connections");
                false
            }
            _ => true,
        });
        Ok(())
    }

    /// Fails while a payload `begin_object` announced is incomplete: end such
    /// a stream with `reset`.
    pub async fn close(&mut self) -> anyhow::Result<()> {
        self.ensure_no_open_payload()?;
        let mut results = Vec::with_capacity(self.streams.len());
        for stream in &self.streams {
            results.push(stream.stream_sender.close().await.map_err(Into::into));
        }
        self.settle(results)
    }

    fn ensure_no_open_payload(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.payload_remaining == 0,
            "the current object's payload lacks {} bytes",
            self.payload_remaining
        );
        Ok(())
    }

    /// Fails only when no stream took the priority. A stream that did not
    /// take it fails at its next send.
    pub async fn set_priority(&self, priority: StreamPriority) -> anyhow::Result<()> {
        let priority = priority.transport_priority();
        let mut results = Vec::with_capacity(self.streams.len());
        for stream in &self.streams {
            results.push(
                stream
                    .stream_sender
                    .set_priority(priority)
                    .await
                    .map_err(Into::into),
            );
        }
        any_sent(results)
    }

    /// Call after `close`. Resolves once each stream's FIN is acknowledged,
    /// the peer stops it (and it is then reset), this side resets it, or the
    /// connection is lost. Until then the closed stream's data stays in the
    /// connection's send buffer, which all streams share; `reset` releases it.
    /// QMux has no acknowledgement: there it resolves once the FIN is written
    /// to the WebSocket, which delivers it ahead of a later close.
    pub async fn acknowledged(&self) {
        for stream in &self.streams {
            if let Some(code) = stream.stream_sender.stopped().await {
                // quinn resends a stopped stream's data until it is reset.
                // Fails only when the stream has already ended.
                let _ = stream.stream_sender.reset(code).await;
            }
        }
    }

    pub async fn reset(&mut self, code: DataStreamResetCode) -> anyhow::Result<()> {
        let mut results = Vec::with_capacity(self.streams.len());
        for stream in &self.streams {
            let code = stream.encoder.version().data_stream_reset_code(code);
            results.push(stream.stream_sender.reset(code).await.map_err(Into::into));
        }
        self.settle(results)
    }
}

impl StreamDataSender<Uninitialized> {
    pub(crate) fn on_streams(streams: Vec<WireStream>) -> Self {
        Self {
            streams,
            payload_remaining: 0,
            _state: PhantomData,
        }
    }

    /// Sends the header of the subgroup `start` describes and returns the
    /// sender for its objects. Fails with `UnencodableObject` in its chain
    /// when the session's draft cannot carry the Group ID or Subgroup ID.
    pub async fn start(
        mut self,
        start: SubgroupStart,
    ) -> anyhow::Result<StreamDataSender<HeaderSent>> {
        tracing::debug!(?start, "Sending new subgroup header");
        self.send_encoded(&Bytes::new(), |encoder| encoder.header(start))
            .await?;
        Ok(self.into_header_sent())
    }

    #[cfg(test)]
    pub(crate) async fn start_raw(
        mut self,
        group_id: u64,
        subgroup_id: crate::modules::moqt::data_plane::object::subgroup::SubgroupId,
        publisher_priority: u8,
    ) -> anyhow::Result<StreamDataSender<HeaderSent>> {
        self.send_encoded(&Bytes::new(), |encoder| {
            let SubgroupEncoder::Draft14(encoder) = encoder else {
                panic!("raw draft-14 fields need a draft-14 session");
            };
            encoder.raw_header(group_id, subgroup_id.clone(), publisher_priority)
        })
        .await?;
        Ok(self.into_header_sent())
    }

    fn into_header_sent(self) -> StreamDataSender<HeaderSent> {
        StreamDataSender {
            streams: self.streams,
            payload_remaining: 0,
            _state: PhantomData,
        }
    }
}

impl StreamDataSender<HeaderSent> {
    /// Fails while a payload `begin_object` announced is incomplete, and with
    /// `UnencodableObject` in its chain, having written nothing, when the
    /// session's draft cannot carry one of the object's fields. A payload of
    /// 1 KiB or more may stay allocated, uncopied, until the peer
    /// acknowledges it.
    pub async fn send_object(&mut self, object: &Object) -> anyhow::Result<()> {
        self.ensure_no_open_payload()?;
        self.send_encoded(&object.payload, |encoder| {
            encoder.object_head(object, object.payload.len())
        })
        .await
    }

    /// Sends `object` up to its payload; `send_payload` then delivers its
    /// `payload_len` bytes. `object.payload` must be empty. Fails while the
    /// previous object's payload is incomplete, when `payload_len` is zero
    /// (send such an object with `send_object`), or like `send_object` when
    /// the session's draft cannot carry one of the object's fields.
    pub async fn begin_object(
        &mut self,
        object: &Object,
        payload_len: usize,
    ) -> anyhow::Result<()> {
        self.ensure_no_open_payload()?;
        anyhow::ensure!(payload_len > 0, "begin_object needs a payload");
        anyhow::ensure!(
            object.payload.is_empty(),
            "begin_object takes the payload through send_payload"
        );
        self.send_encoded(&Bytes::new(), |encoder| {
            encoder.object_head(object, payload_len)
        })
        .await?;
        self.payload_remaining = payload_len;
        Ok(())
    }

    /// Sends the next bytes of the payload `begin_object` announced. Fails
    /// when `data` is longer than what remains of it. `data` of 16 KiB or
    /// more may stay allocated, with the whole buffer it is a slice of, until
    /// the peer acknowledges it.
    pub async fn send_payload(&mut self, data: &Bytes) -> anyhow::Result<()> {
        anyhow::ensure!(
            data.len() <= self.payload_remaining,
            "{} payload bytes exceed the {} the object has left",
            data.len(),
            self.payload_remaining
        );
        // quinn makes even an empty chunk wait for flow control credit.
        if data.is_empty() {
            return Ok(());
        }
        let piece = if data.len() >= SHARED_PIECE_MIN_LEN {
            data.clone()
        } else {
            Bytes::copy_from_slice(data)
        };
        let mut results = Vec::with_capacity(self.streams.len());
        for stream in &self.streams {
            let sent = stream.stream_sender.send_chunks(&mut [piece.clone()]).await;
            results.push(sent.map_err(Into::into));
        }
        self.settle(results)?;
        self.payload_remaining -= data.len();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn send_raw(
        &mut self,
        object_id_delta: u64,
        subgroup_object: crate::modules::moqt::data_plane::object::subgroup::SubgroupObject,
    ) -> anyhow::Result<()> {
        self.send_encoded(&Bytes::new(), |encoder| {
            let SubgroupEncoder::Draft14(encoder) = encoder else {
                panic!("raw draft-14 fields need a draft-14 session");
            };
            Ok(encoder.raw_object_field(object_id_delta, subgroup_object.clone()))
        })
        .await
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod payload_sharing_tests;

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use crate::object::StreamPriority;
    use bytes::Bytes;

    use super::{StreamDataSender, UnacknowledgedStreams, Version, WireStream, WireTrackAlias};
    use crate::{
        modules::moqt::data_plane::object::subgroup::SubgroupId,
        modules::test_support::{
            PublishedTrack, first_subgroup_stream, object_with_extensions, published_track,
            published_track_between, spawn_connected_draft18_sessions, within,
        },
        modules::transport::transport_send_stream::{MockTransportSendStream, TransportSendError},
        object::{
            DataStreamResetCode, ForwardingPreference, Location, Object, ObjectStatus, ReadError,
            StreamReceiveError, Subgroup, SubgroupObjectSender, SubgroupPart, SubgroupPartReceiver,
            SubgroupStart,
        },
    };

    const START: SubgroupStart = SubgroupStart {
        group_id: 3,
        subgroup_id: 1,
        publisher_priority: 9,
        ends_group: true,
        first_object: false,
    };

    fn object(object_id: u64, status: ObjectStatus, payload: &'static [u8]) -> Object {
        Object {
            location: Location {
                group_id: START.group_id,
                object_id,
            },
            forwarding: ForwardingPreference::Subgroup {
                subgroup_id: START.subgroup_id,
            },
            publisher_priority: START.publisher_priority,
            status,
            payload: Bytes::from_static(payload),
            ..object_with_extensions()
        }
    }

    #[tokio::test]
    async fn the_peer_receives_the_subgroup_and_objects_as_sent() {
        // Arrange
        let track = published_track("sender-round-trip").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = factory
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(START)
            .await
            .unwrap();
        let sent = [
            object(63, ObjectStatus::Normal, b"\x00a\xff"),
            object(64, ObjectStatus::Normal, b""),
            object(16_384, ObjectStatus::Normal, b"\x80b\x00"),
            object(16_385, ObjectStatus::EndOfGroup, b""),
        ];

        within(async {
            // Act
            for object in &sent {
                sender.send_object(object).await.unwrap();
            }
            sender.close().await.unwrap();

            // Assert
            let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
            let header = receiver.receive().await.unwrap();
            assert!(matches!(header, Some(Subgroup::Header(start)) if start == START));
            for expected in sent {
                let Some(Subgroup::Object(received)) = receiver.receive().await.unwrap() else {
                    panic!("expected an object before FIN");
                };
                assert_eq!(received, expected);
            }
            assert!(receiver.receive().await.unwrap().is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn an_empty_subgroup_returns_its_header_then_fin() {
        for subgroup_id in [0, START.subgroup_id] {
            // Arrange
            let track = published_track("sender-empty-fin").await;
            let factory = track.client.publisher().create_stream(&track.published);
            let start = SubgroupStart {
                subgroup_id,
                ends_group: false,
                ..START
            };
            let mut sender = factory
                .next(StreamPriority::NEUTRAL)
                .await
                .unwrap()
                .start(start)
                .await
                .unwrap();

            within(async {
                // Act
                sender.close().await.unwrap();
                let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
                let header = receiver.receive().await.unwrap();
                let end = receiver.receive().await.unwrap();

                // Assert
                assert!(matches!(header, Some(Subgroup::Header(received)) if received == start));
                assert!(end.is_none(), "{end:?}");
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_reset_after_an_object_is_not_a_clean_fin() {
        // Arrange
        let track = published_track("sender-reset").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = factory
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(START)
            .await
            .unwrap();
        let sent = object(63, ObjectStatus::Normal, b"\x00before-reset\xff");
        let mut receiver = within(async {
            sender.send_object(&sent).await.unwrap();
            let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
            let Some(Subgroup::Header(_)) = receiver.receive().await.unwrap() else {
                panic!("expected a subgroup header before RESET");
            };
            let Some(Subgroup::Object(_)) = receiver.receive().await.unwrap() else {
                panic!("expected an object before RESET");
            };
            receiver
        })
        .await;

        within(async {
            // Act
            sender
                .reset(DataStreamResetCode::InternalError)
                .await
                .unwrap();
            let result = receiver.receive().await;

            // Assert
            assert!(
                matches!(result, Err(StreamReceiveError::Closed(ReadError::Reset(_)))),
                "{result:?}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn awaiting_the_acknowledgement_resets_only_a_stream_the_peer_stopped() {
        for (stop_code, resets) in [(Some(7), 1), (None, 0)] {
            // Arrange: the mock checks the number of resets when dropped
            let mut stream = MockTransportSendStream::new();
            stream
                .expect_poll_stopped()
                .returning(move |_| Poll::Ready(stop_code));
            stream
                .expect_reset()
                .withf(|code| *code == 7)
                .times(resets)
                .returning(|_| Err(TransportSendError::ClosedStream));
            let sender = StreamDataSender::on_streams(vec![WireStream::new(
                Version::Draft18,
                WireTrackAlias::new(1),
                Box::new(stream),
                &UnacknowledgedStreams::default(),
            )]);

            // Act / Assert
            sender.acknowledged().await;
        }
    }

    #[tokio::test]
    async fn an_object_id_that_does_not_increase_is_rejected() {
        // Arrange
        let track = published_track("sender-decreasing").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = factory
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(START)
            .await
            .unwrap();
        sender
            .send_object(&object(2, ObjectStatus::Normal, b"a"))
            .await
            .unwrap();

        // Act
        let result = sender
            .send_object(&object(2, ObjectStatus::Normal, b"b"))
            .await;

        // Assert
        assert!(result.is_err());
    }

    async fn sender(name: &str) -> (PublishedTrack, SubgroupObjectSender) {
        sender_on(published_track(name).await).await
    }

    async fn sender_on(track: PublishedTrack) -> (PublishedTrack, SubgroupObjectSender) {
        let factory = track.client.publisher().create_stream(&track.published);
        let sender = factory
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(START)
            .await
            .unwrap();
        (track, sender)
    }

    #[tokio::test]
    async fn a_subgroup_on_two_connections_goes_on_without_the_stream_that_fails() {
        // Arrange: the failing stream is past object 5, so it cannot carry object 3
        let (track, mut sender) = sender("sender-two-connections").await;
        let (failing_track, mut failing) = self::sender("sender-two-connections-failing").await;
        let mut failing_receiver = within(async {
            failing
                .send_object(&object(5, ObjectStatus::Normal, b"a"))
                .await
                .unwrap();
            let mut receiver =
                first_subgroup_stream(&failing_track.server, &failing_track.accepted).await;
            receiver.receive().await.unwrap();
            receiver.receive().await.unwrap();
            receiver
        })
        .await;
        sender.streams.append(&mut failing.streams);
        let sent = [
            object(3, ObjectStatus::Normal, b"b"),
            object(6, ObjectStatus::Normal, b"c"),
        ];

        within(async {
            // Act
            for object in &sent {
                sender.send_object(object).await.unwrap();
            }
            sender.close().await.unwrap();

            // Assert: the failing stream ends at object 3 instead of skipping it
            let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
            receiver.receive().await.unwrap();
            for expected in sent {
                let Some(Subgroup::Object(received)) = receiver.receive().await.unwrap() else {
                    panic!("expected an object before FIN");
                };
                assert_eq!(received, expected);
            }
            assert!(receiver.receive().await.unwrap().is_none());
            let failed = failing_receiver.receive().await;
            assert!(
                matches!(failed, Err(StreamReceiveError::Closed(ReadError::Reset(_)))),
                "{failed:?}"
            );
        })
        .await;
    }

    async fn receive_payload_bytes(receiver: &mut SubgroupPartReceiver, expected: &[u8]) -> bool {
        let mut received = Vec::new();
        loop {
            let Some(SubgroupPart::Payload { data, last }) = receiver.receive().await.unwrap()
            else {
                panic!("expected a payload part");
            };
            received.extend_from_slice(&data);
            if received.len() >= expected.len() {
                assert_eq!(received, expected);
                return last;
            }
            assert!(!last, "the payload ended early");
        }
    }

    #[tokio::test]
    async fn a_payload_sent_in_pieces_reaches_the_peer_before_its_last_byte() {
        // Arrange
        let (track, sender) = sender("sender-payload-pieces").await;

        // Act / Assert
        let expected = object(63, ObjectStatus::Normal, b"");
        payload_pieces_reach_the_peer_before_the_last_byte(track, sender, expected).await;
    }

    #[tokio::test]
    async fn a_draft18_payload_sent_in_pieces_reaches_the_peer_before_its_last_byte() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("sender-payload-pieces-d18", "moqt").await;
        let (track, sender) = sender_on(published_track_between(client, server).await).await;

        // Act / Assert: draft-18 §11.4.2; the peer receives the properties
        // sorted by type (§11.2.1.2)
        let mut expected = object(63, ObjectStatus::Normal, b"");
        expected
            .extension_headers
            .key_value_pairs
            .sort_by_key(|pair| pair.key);
        payload_pieces_reach_the_peer_before_the_last_byte(track, sender, expected).await;
    }

    async fn payload_pieces_reach_the_peer_before_the_last_byte(
        track: PublishedTrack,
        mut sender: SubgroupObjectSender,
        expected: Object,
    ) {
        within(async {
            // Act: the receiver reads while the payload's second half is unsent
            sender
                .begin_object(&object(63, ObjectStatus::Normal, b""), 8)
                .await
                .unwrap();
            sender
                .send_payload(&Bytes::from_static(b"keyf"))
                .await
                .unwrap();
            let mut receiver = first_subgroup_stream(&track.server, &track.accepted)
                .await
                .into_parts();
            let header = receiver.receive().await.unwrap();
            let start = receiver.receive().await.unwrap();
            let first_half_was_last = receive_payload_bytes(&mut receiver, b"keyf").await;
            sender
                .send_payload(&Bytes::from_static(b"rame"))
                .await
                .unwrap();
            sender.close().await.unwrap();

            // Assert
            assert!(matches!(header, Some(SubgroupPart::Header(start)) if start == START));
            let Some(SubgroupPart::ObjectStart {
                object: started,
                payload_len: 8,
            }) = start
            else {
                panic!("expected an object start of 8 payload bytes, got {start:?}");
            };
            assert_eq!(started, expected);
            assert!(!first_half_was_last);
            assert!(receive_payload_bytes(&mut receiver, b"rame").await);
            assert!(receiver.receive().await.unwrap().is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn receive_puts_a_payload_sent_in_pieces_back_together() {
        // Arrange
        let (track, mut sender) = sender("sender-payload-whole").await;

        within(async {
            // Act
            sender
                .begin_object(&object(63, ObjectStatus::Normal, b""), 8)
                .await
                .unwrap();
            sender
                .send_payload(&Bytes::from_static(b"keyf"))
                .await
                .unwrap();
            sender
                .send_payload(&Bytes::from_static(b"rame"))
                .await
                .unwrap();
            sender.close().await.unwrap();
            let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
            receiver.receive().await.unwrap();
            let received = receiver.receive().await.unwrap();

            // Assert
            let Some(Subgroup::Object(received)) = received else {
                panic!("expected an object, got {received:?}");
            };
            assert_eq!(received, object(63, ObjectStatus::Normal, b"keyframe"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_header_taking_its_subgroup_id_from_a_streamed_object_comes_with_its_start() {
        // Arrange
        let track = published_track("sender-payload-first-id").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = factory
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start_raw(START.group_id, SubgroupId::FirstObjectIdDelta, 0)
            .await
            .unwrap();

        within(async {
            // Act
            sender
                .begin_object(&object(5, ObjectStatus::Normal, b""), 8)
                .await
                .unwrap();
            sender.send_payload(&Bytes::from_static(b"keyf")).await.unwrap();
            let mut receiver = first_subgroup_stream(&track.server, &track.accepted)
                .await
                .into_parts();
            let header = receiver.receive().await.unwrap();
            let start = receiver.receive().await.unwrap();

            // Assert
            assert!(
                matches!(header, Some(SubgroupPart::Header(start)) if start.subgroup_id == 5),
                "{header:?}"
            );
            assert!(
                matches!(&start, Some(SubgroupPart::ObjectStart { object, .. }) if object.location.object_id == 5),
                "{start:?}"
            );
        }).await;
    }

    #[tokio::test]
    async fn send_payload_beyond_the_announced_length_fails() {
        // Arrange
        let (_track, mut sender) = sender("sender-payload-overrun").await;
        sender
            .begin_object(&object(63, ObjectStatus::Normal, b""), 4)
            .await
            .unwrap();

        // Act
        let result = sender.send_payload(&Bytes::from_static(b"keyframe")).await;

        // Assert
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn an_incomplete_payload_blocks_the_next_object_and_close() {
        // Arrange
        let (_track, mut sender) = sender("sender-payload-incomplete").await;
        sender
            .begin_object(&object(63, ObjectStatus::Normal, b""), 8)
            .await
            .unwrap();
        sender
            .send_payload(&Bytes::from_static(b"keyf"))
            .await
            .unwrap();

        // Act
        let next_object = sender
            .send_object(&object(64, ObjectStatus::Normal, b"delta"))
            .await;
        let next_start = sender
            .begin_object(&object(64, ObjectStatus::Normal, b""), 5)
            .await;
        let close = sender.close().await;

        // Assert
        assert!(next_object.is_err());
        assert!(next_start.is_err());
        assert!(close.is_err());
    }

    #[tokio::test]
    async fn begin_object_needs_a_payload_length_and_no_payload() {
        // Arrange
        let (_track, mut sender) = sender("sender-payload-begin-args").await;

        // Act
        let without_length = sender
            .begin_object(&object(63, ObjectStatus::Normal, b""), 0)
            .await;
        let with_payload = sender
            .begin_object(&object(63, ObjectStatus::Normal, b"frame"), 5)
            .await;

        // Assert
        assert!(without_length.is_err());
        assert!(with_payload.is_err());
    }
}
