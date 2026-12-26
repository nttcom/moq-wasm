use std::sync::Arc;

use bytes::{Bytes, BytesMut};

use crate::modules::moqt::control_plane::error_codes::DataStreamResetCode;
use crate::modules::moqt::{
    data_plane::{
        immutable_properties,
        object::canonical_object::{Object, SubgroupStart},
        object_ledger::{CopySource, ObjectLedger, PayloadHasher},
        stream::{
            open_subgroups::{OpenSubgroup, OpenSubgroups},
            stream_receiver::StreamReceiveError,
        },
    },
    domains::subscription::LastSubscribeUpdate,
    version::{SubgroupReader, Version},
};
use crate::modules::transport::read_error::ReadError;

#[derive(Debug)]
pub enum Subgroup {
    Header(SubgroupStart),
    Object(Object),
}

#[derive(Debug)]
pub enum SubgroupPart {
    Header(SubgroupStart),
    /// An object whose payload arrived with the fields before it, or a
    /// status object.
    Object(Object),
    /// An object whose payload is still arriving: `object.payload` is empty,
    /// and its `payload_len` bytes follow as `Payload` parts. `payload_len`
    /// is the peer's claim, so do not allocate it up front.
    ObjectStart {
        object: Object,
        payload_len: usize,
    },
    /// The next bytes of the current object's payload; `last` ends the
    /// object. `data` shares the stream's read buffer: copy it before keeping
    /// it beyond the object.
    Payload {
        data: Bytes,
        last: bool,
    },
}

#[derive(Debug)]
pub struct StreamDataReceiver {
    pub track_alias: u64,
    /// Boxed to keep the enums holding this receiver small.
    reader: Box<SubgroupReader>,
    header_returned: bool,
    first_part: Option<Box<SubgroupPart>>,
    open: Option<OpenSubgroup>,
    ledger: Option<Arc<ObjectLedger>>,
    arriving: Option<Box<(Object, PayloadHasher)>>,
    /// The object `receive` is completing and its payload bytes received so
    /// far. It lives on the receiver so a dropped `receive` future resumes the
    /// same object.
    pending: Option<Box<(Object, BytesMut)>>,
    /// An error ended the read. A later read returns the same error instead
    /// of reading whatever remains of the object the reader stopped inside.
    failed: Option<StreamReceiveError>,
    /// The subscription the stream serves, when this side reads one.
    subscription: Option<LastSubscribeUpdate>,
}

impl StreamDataReceiver {
    pub(crate) fn new(track_alias: u64, reader: SubgroupReader) -> Self {
        Self {
            track_alias,
            reader: Box::new(reader),
            header_returned: false,
            first_part: None,
            open: None,
            ledger: None,
            arriving: None,
            pending: None,
            failed: None,
            subscription: None,
        }
    }

    pub(crate) fn version(&self) -> Version {
        self.reader.version()
    }

    pub(crate) fn check_with(&mut self, ledger: Arc<ObjectLedger>) {
        self.ledger = Some(ledger);
    }

    pub(crate) fn group_id(&self) -> u64 {
        self.reader.group_id()
    }

    pub(crate) fn inherit_priority(&mut self, default_publisher_priority: u8) {
        self.reader.inherit_priority(default_publisher_priority);
    }

    pub(crate) fn filtered_by(&mut self, subscription: LastSubscribeUpdate) {
        self.subscription = Some(subscription);
    }

    /// A publisher resets, with CANCELLED, a subgroup stream it left filtered
    /// objects out of (draft-23 §11.3.2): between two objects that is the
    /// subgroup's end for this subscription.
    fn ends_filtered_subgroup(&self, error: &StreamReceiveError) -> bool {
        let StreamReceiveError::Closed(ReadError::Reset(code)) = error else {
            return false;
        };
        self.pending.is_none()
            && self
                .subscription
                .as_ref()
                .is_some_and(LastSubscribeUpdate::was_filtered)
            && self.version().data_stream_reset_code_from_wire(*code)
                == DataStreamResetCode::Cancelled
    }

    pub(crate) fn count_in(&mut self, open_subgroups: &OpenSubgroups) {
        self.open = Some(open_subgroups.open());
    }

    /// Returns the header first, then each object with absolute ids and its
    /// whole payload. `Ok(None)` means the peer finished the stream (FIN), or,
    /// on a subscription with Range Filters, reset it with CANCELLED between
    /// two objects. A
    /// header whose subgroup id comes from the first object is returned only
    /// after that object starts to arrive, so a stream that ends before it
    /// returns `Ok(None)` without a header. An object that repeats one
    /// received before with other properties is
    /// `StreamReceiveError::MalformedTrack`.
    ///
    /// Cancel-safe: dropping the future leaves the receiver usable. The
    /// in-progress object and its partial payload stay on the receiver, so the
    /// next `receive` resumes it and returns the whole object. Any error ends
    /// the receiver, and a later `receive` returns the same error.
    pub async fn receive(&mut self) -> Result<Option<Subgroup>, StreamReceiveError> {
        match self.receive_whole().await {
            Err(error) if self.ends_filtered_subgroup(&error) => Ok(None),
            received => received,
        }
    }

    async fn receive_whole(&mut self) -> Result<Option<Subgroup>, StreamReceiveError> {
        if let Some(error) = self.failed.clone() {
            return Err(error);
        }
        if self.pending.is_some() {
            return Ok(Some(Subgroup::Object(self.finish_pending().await?)));
        }
        let Some(part) = self.receive_part().await? else {
            return Ok(None);
        };
        Ok(match part {
            SubgroupPart::Header(start) => Some(Subgroup::Header(start)),
            SubgroupPart::Object(object) => Some(Subgroup::Object(object)),
            SubgroupPart::ObjectStart { object, .. } => {
                self.pending = Some(Box::new((object, BytesMut::new())));
                Some(Subgroup::Object(self.finish_pending().await?))
            }
            // `finish_pending` reads every payload of an object start up to
            // its last part, and `into_parts` consumes the receiver.
            SubgroupPart::Payload { .. } => unreachable!("a payload part outside an object"),
        })
    }

    /// Must be called only when no `receive` was cancelled mid-object: the
    /// pending object would be dropped and the parts receiver would return
    /// `Payload` parts without a preceding `ObjectStart`.
    pub fn into_parts(self) -> SubgroupPartReceiver {
        SubgroupPartReceiver { receiver: self }
    }

    async fn finish_pending(&mut self) -> Result<Object, StreamReceiveError> {
        loop {
            match self.receive_part().await? {
                Some(SubgroupPart::Payload { data, last }) => {
                    let pending = self
                        .pending
                        .as_mut()
                        .expect("a payload part follows its object's start");
                    pending.1.extend_from_slice(&data);
                    if last {
                        let (object, payload) = *self
                            .pending
                            .take()
                            .expect("a payload part follows its object's start");
                        return Ok(Object {
                            payload: payload.freeze(),
                            ..object
                        });
                    }
                }
                // The decoder fails a stream that ends inside a payload, and
                // yields nothing else before the payload's last part.
                other => unreachable!("expected a payload part, got {other:?}"),
            }
        }
    }

    async fn receive_part(&mut self) -> Result<Option<SubgroupPart>, StreamReceiveError> {
        if let Some(error) = self.failed.clone() {
            return Err(error);
        }
        let received = self
            .receive_next()
            .await
            .and_then(|received| self.check(received));
        if let Err(error) = &received {
            self.failed = Some(error.clone());
        }
        if !matches!(received, Ok(Some(_))) {
            self.open = None;
        }
        received
    }

    fn check(
        &mut self,
        received: Option<SubgroupPart>,
    ) -> Result<Option<SubgroupPart>, StreamReceiveError> {
        let version = self.reader.version();
        if let Some(SubgroupPart::Object(object) | SubgroupPart::ObjectStart { object, .. }) =
            &received
            && let Err(error) = immutable_properties::check(version, object)
        {
            return Err(StreamReceiveError::MalformedTrack(error));
        }
        let Some(ledger) = &self.ledger else {
            return Ok(received);
        };
        let source = CopySource::Subscription(version);
        let checked = match &received {
            Some(SubgroupPart::Object(object)) => ledger.check(object, source),
            Some(SubgroupPart::ObjectStart { object, .. }) => {
                self.arriving = Some(Box::new((object.clone(), ledger.payload_hasher())));
                Ok(())
            }
            Some(SubgroupPart::Payload { data, last }) => {
                // The decoder yields payload parts only after an object start.
                let arriving = self
                    .arriving
                    .as_mut()
                    .expect("a payload part follows its object's start");
                arriving.1.update(data);
                match self.arriving.take_if(|_| *last) {
                    Some(arrived) => {
                        let (object, hasher) = *arrived;
                        ledger.check_hashed(&object, hasher, source)
                    }
                    None => Ok(()),
                }
            }
            Some(SubgroupPart::Header(_)) | None => Ok(()),
        };
        checked.map_err(StreamReceiveError::MalformedTrack)?;
        Ok(received)
    }

    async fn receive_next(&mut self) -> Result<Option<SubgroupPart>, StreamReceiveError> {
        if !self.header_returned {
            if self.reader.start().is_none() {
                let Some(first) = self.reader.next_part().await? else {
                    return Ok(None);
                };
                self.first_part = Some(Box::new(first));
            }
            self.header_returned = true;
            let start = self
                .reader
                .start()
                .expect("the first object has fixed the subgroup id");
            return Ok(Some(SubgroupPart::Header(start)));
        }
        if let Some(first) = self.first_part.take() {
            return Ok(Some(*first));
        }
        self.reader.next_part().await
    }
}

/// Reads a subgroup stream with each object's payload handed over as it
/// arrives, so the object can be forwarded before its last byte.
#[derive(Debug)]
pub struct SubgroupPartReceiver {
    receiver: StreamDataReceiver,
}

impl SubgroupPartReceiver {
    /// Returns the header first, then objects, and for an object whose
    /// payload had not arrived with it, its `ObjectStart` and `Payload` parts
    /// up to the `last` one. `Ok(None)` means the peer finished the stream
    /// (FIN); a stream that ends inside a payload is an error.
    ///
    /// Cancel-safe: dropping the future keeps the stream position. Any error
    /// ends the receiver, and a later `receive` returns the same error.
    pub async fn receive(&mut self) -> Result<Option<SubgroupPart>, StreamReceiveError> {
        self.receiver.receive_part().await
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::{Future, poll_fn},
        pin::pin,
        sync::{Arc, Mutex, Weak},
        task::Poll,
    };

    use bytes::Bytes;

    use super::{StreamDataReceiver, Subgroup};
    use crate::{
        Version,
        modules::{
            moqt::{
                data_plane::{
                    object::subgroup::{SubgroupHeader, SubgroupId, SubgroupObject},
                    object_ledger::ObjectLedger,
                },
                version::{IncomingStream, SubgroupEncoder},
            },
            test_support::{
                first_subgroup_stream, object_with_extensions, open_raw_subgroup, published_track,
                within,
            },
            transport::{
                transport_connection::BoxedReceiveStream,
                transport_receive_stream::MockTransportReceiveStream,
            },
        },
        object::{
            ForwardingPreference, Location, MalformedTrackError, Object, ObjectStatus,
            StreamPriority, StreamReceiveError, SubgroupObjectSender, SubgroupStart,
        },
    };

    async fn send_raw(sender: &mut SubgroupObjectSender, delta: u64, object: SubgroupObject) {
        sender.send_raw(delta, object).await.unwrap();
    }

    fn payload(bytes: &'static [u8]) -> SubgroupObject {
        SubgroupObject::Payload(Bytes::from_static(bytes))
    }

    async fn receive(receiver: &mut StreamDataReceiver) -> Option<Subgroup> {
        within(receiver.receive()).await.unwrap()
    }

    struct ScriptedWriter {
        chunks: Arc<Mutex<VecDeque<Vec<u8>>>>,
    }

    impl ScriptedWriter {
        fn push(&self, bytes: &[u8]) {
            self.chunks.lock().unwrap().push_back(bytes.to_vec());
        }
    }

    fn scripted_stream() -> (BoxedReceiveStream, ScriptedWriter) {
        let chunks: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let poll_chunks = chunks.clone();
        let mut stream = MockTransportReceiveStream::new();
        stream.expect_poll_read().returning(move |_, buf| {
            let Some(chunk) = poll_chunks.lock().unwrap().pop_front() else {
                return Poll::Pending;
            };
            buf.put_slice(&chunk);
            Poll::Ready(Ok(()))
        });
        (Box::new(stream), ScriptedWriter { chunks })
    }

    async fn scripted_receiver(
        version: Version,
        chunks: Vec<Vec<u8>>,
        ledger: Option<Arc<ObjectLedger>>,
    ) -> (StreamDataReceiver, ScriptedWriter) {
        let (stream, writer) = scripted_stream();
        for chunk in chunks {
            writer.push(&chunk);
        }
        let incoming = version
            .accept_uni_stream(stream, Weak::new())
            .await
            .unwrap()
            .expect("a stream header");
        let IncomingStream::Subgroup(mut receiver) = incoming else {
            panic!("expected a subgroup stream");
        };
        if let Some(ledger) = ledger {
            receiver.check_with(ledger);
        }
        (receiver, writer)
    }

    fn subgroup_start(object: &Object) -> SubgroupStart {
        let ForwardingPreference::Subgroup { subgroup_id } = object.forwarding else {
            panic!("expected a subgroup object");
        };
        SubgroupStart {
            group_id: object.location.group_id,
            subgroup_id,
            publisher_priority: object.publisher_priority,
            ends_group: false,
        }
    }

    fn subgroup_head_bytes(version: Version, object: &Object, payload_len: usize) -> Vec<u8> {
        let mut encoder = SubgroupEncoder::new(version, 1);
        let mut bytes = encoder.header(subgroup_start(object)).unwrap();
        bytes.extend_from_slice(&encoder.object_head(object, payload_len).unwrap());
        bytes.to_vec()
    }

    fn subgroup_objects_bytes(version: Version, objects: &[Object]) -> Vec<u8> {
        let mut encoder = SubgroupEncoder::new(version, 1);
        let mut bytes = encoder.header(subgroup_start(&objects[0])).unwrap();
        for object in objects {
            bytes.extend_from_slice(&encoder.object(object).unwrap());
        }
        bytes.to_vec()
    }

    fn subgroup_object_bytes(version: Version, object: &Object) -> Vec<u8> {
        subgroup_objects_bytes(version, std::slice::from_ref(object))
    }

    async fn poll_once_pending<F: Future>(future: F) {
        let mut future = pin!(future);
        let polled = poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await;
        assert!(polled.is_pending(), "the cancelled receive should wait");
    }

    enum CancelAt {
        ObjectStart,
        NonFinalPayload,
        FinalPayload,
    }

    async fn assert_cancelled_receive_resumes(cancel_at: CancelAt) {
        // Arrange
        let mut head = object_with_extensions();
        head.payload = Bytes::new();
        let expected = Object {
            payload: Bytes::from_static(b"firstsecond"),
            ..head.clone()
        };
        let ledger = Arc::new(ObjectLedger::new());
        let (mut receiver, writer) = scripted_receiver(
            Version::Draft14,
            vec![subgroup_head_bytes(Version::Draft14, &head, 11)],
            Some(ledger.clone()),
        )
        .await;
        assert!(matches!(
            receive(&mut receiver).await,
            Some(Subgroup::Header(_))
        ));

        // Act: cancel the receive future at the chosen point, then resume
        let resumed = match cancel_at {
            CancelAt::ObjectStart => {
                poll_once_pending(receiver.receive()).await;
                writer.push(b"firstsecond");
                receive(&mut receiver).await
            }
            CancelAt::NonFinalPayload => {
                writer.push(b"first");
                poll_once_pending(receiver.receive()).await;
                writer.push(b"second");
                receive(&mut receiver).await
            }
            CancelAt::FinalPayload => {
                writer.push(b"first");
                let mut receiving = Box::pin(receiver.receive());
                let polled = poll_fn(|cx| Poll::Ready(receiving.as_mut().poll(cx))).await;
                assert!(polled.is_pending(), "the receive should wait for payload");
                writer.push(b"second");
                drop(receiving);
                receive(&mut receiver).await
            }
        };

        // Assert: the whole object returns, and a duplicate copy through the
        // same ledger does not conflict
        let Some(Subgroup::Object(received)) = resumed else {
            panic!("expected the whole object, got {resumed:?}");
        };
        assert_eq!(received, expected);
        let (mut duplicate, _) = scripted_receiver(
            Version::Draft14,
            vec![subgroup_object_bytes(Version::Draft14, &expected)],
            Some(ledger),
        )
        .await;
        assert!(matches!(
            receive(&mut duplicate).await,
            Some(Subgroup::Header(_))
        ));
        let duplicate = receive(&mut duplicate).await;
        assert!(
            matches!(&duplicate, Some(Subgroup::Object(object)) if object == &expected),
            "{duplicate:?}"
        );
    }

    #[tokio::test]
    async fn a_receive_cancelled_after_object_start_resumes_the_whole_object() {
        // Arrange / Act / Assert: see `assert_cancelled_receive_resumes`
        assert_cancelled_receive_resumes(CancelAt::ObjectStart).await;
    }

    #[tokio::test]
    async fn a_receive_cancelled_after_a_non_final_payload_resumes_the_whole_object() {
        // Arrange / Act / Assert: see `assert_cancelled_receive_resumes`
        assert_cancelled_receive_resumes(CancelAt::NonFinalPayload).await;
    }

    #[tokio::test]
    async fn a_receive_cancelled_after_the_final_payload_arrives_resumes_the_whole_object() {
        // Arrange / Act / Assert: see `assert_cancelled_receive_resumes`
        assert_cancelled_receive_resumes(CancelAt::FinalPayload).await;
    }

    #[tokio::test]
    async fn object_ids_are_resolved_from_their_deltas() {
        // Arrange: deltas 0, 0, 1 mean ids 0, 1, 3
        let track = published_track("receiver-deltas").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = open_raw_subgroup(&factory, 4, SubgroupId::Value(2)).await;
        send_raw(&mut sender, 0, payload(b"a")).await;
        send_raw(&mut sender, 0, payload(b"b")).await;
        send_raw(&mut sender, 1, payload(b"c")).await;
        let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;

        // Act
        let header = receive(&mut receiver).await;
        let mut ids = Vec::new();
        for _ in 0..3 {
            let Some(Subgroup::Object(object)) = receive(&mut receiver).await else {
                panic!("expected an object");
            };
            assert_eq!(
                object.forwarding,
                ForwardingPreference::Subgroup { subgroup_id: 2 }
            );
            ids.push(object.location);
        }

        // Assert
        assert!(
            matches!(
                header,
                Some(Subgroup::Header(SubgroupStart {
                    group_id: 4,
                    subgroup_id: 2,
                    ends_group: false,
                    ..
                }))
            ),
            "{header:?}"
        );
        assert_eq!(
            ids,
            [0, 1, 3].map(|object_id| Location {
                group_id: 4,
                object_id
            })
        );
    }

    #[tokio::test]
    async fn a_first_object_header_is_returned_with_the_first_object_id() {
        // Arrange
        let track = published_track("receiver-first-object").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = open_raw_subgroup(&factory, 0, SubgroupId::FirstObjectIdDelta).await;
        send_raw(&mut sender, 5, payload(b"a")).await;
        let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;

        // Act
        let header = receive(&mut receiver).await;
        let object = receive(&mut receiver).await;

        // Assert
        assert!(
            matches!(
                header,
                Some(Subgroup::Header(SubgroupStart { subgroup_id: 5, .. }))
            ),
            "{header:?}"
        );
        assert!(
            matches!(&object, Some(Subgroup::Object(object)) if object.location.object_id == 5),
            "{object:?}"
        );
    }

    #[tokio::test]
    async fn a_first_object_stream_that_ends_empty_returns_no_header() {
        // Arrange
        let track = published_track("receiver-first-object-empty").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = open_raw_subgroup(&factory, 0, SubgroupId::FirstObjectIdDelta).await;
        let receiver = first_subgroup_stream(&track.server, &track.accepted);
        sender.close().await.unwrap();
        let mut receiver = receiver.await;

        // Act / Assert
        assert!(receive(&mut receiver).await.is_none());
    }

    #[tokio::test]
    async fn a_status_object_carries_its_status_and_no_payload() {
        // Arrange
        let track = published_track("receiver-status").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = open_raw_subgroup(&factory, 0, SubgroupId::None).await;
        send_raw(
            &mut sender,
            0,
            SubgroupObject::Status(ObjectStatus::EndOfGroup as u64),
        )
        .await;
        let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
        receive(&mut receiver).await;

        // Act
        let object = receive(&mut receiver).await;

        // Assert
        assert!(
            matches!(&object, Some(Subgroup::Object(object))
                if object.status == ObjectStatus::EndOfGroup && object.payload.is_empty()),
            "{object:?}"
        );
    }

    #[tokio::test]
    async fn an_unknown_object_status_is_a_protocol_violation() {
        // Arrange: draft-14 §10.2.1.1 defines no status 0x2
        let track = published_track("receiver-unknown-status").await;
        let factory = track.client.publisher().create_stream(&track.published);
        let mut sender = open_raw_subgroup(&factory, 0, SubgroupId::None).await;
        send_raw(&mut sender, 0, SubgroupObject::Status(0x2)).await;
        let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
        receive(&mut receiver).await;

        // Act
        let result = within(receiver.receive()).await;

        // Assert
        assert!(
            matches!(result, Err(StreamReceiveError::ProtocolViolation(_))),
            "{result:?}"
        );
    }

    fn is_malformed_at(
        result: &Result<Option<Subgroup>, StreamReceiveError>,
        at: Location,
    ) -> bool {
        matches!(
            result,
            Err(StreamReceiveError::MalformedTrack(
                MalformedTrackError::MalformedImmutableProperties { location }
            )) if *location == at
        )
    }

    #[tokio::test]
    async fn a_malformed_object_start_stays_failed_on_the_next_receive() {
        // Arrange: the payload is still arriving, so the malformed Immutable
        // Properties are checked on an ObjectStart (draft-14 §11.2)
        let track = published_track("receiver-malformed-object-start").await;
        let mut sender = track
            .client
            .publisher()
            .create_stream(&track.published)
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(SubgroupStart {
                group_id: 1,
                subgroup_id: 0,
                publisher_priority: 1,
                ends_group: false,
            })
            .await
            .unwrap();
        let mut object = object_with_extensions();
        object.location = Location {
            group_id: 1,
            object_id: 0,
        };
        object.forwarding = ForwardingPreference::Subgroup { subgroup_id: 0 };
        object.publisher_priority = 1;
        object.payload = Bytes::new();
        object
            .extension_headers
            .push_immutable_extension(Bytes::from_static(&[0x0B, 0x00]));
        sender.begin_object(&object, 8).await.unwrap();
        sender
            .send_payload(&Bytes::from_static(b"half"))
            .await
            .unwrap();
        let mut receiver = first_subgroup_stream(&track.server, &track.accepted).await;
        receive(&mut receiver).await;

        // Act
        let first = within(receiver.receive()).await;
        let second = within(receiver.receive()).await;

        // Assert: the second read returns the same error
        assert!(is_malformed_at(&first, object.location), "{first:?}");
        assert!(is_malformed_at(&second, object.location), "{second:?}");
    }

    #[tokio::test]
    async fn a_malformed_object_start_without_a_ledger_stays_failed() {
        // Arrange: no ledger, so the object start is not recorded anywhere
        let mut head = object_with_extensions();
        head.location = Location {
            group_id: 1,
            object_id: 0,
        };
        head.forwarding = ForwardingPreference::Subgroup { subgroup_id: 0 };
        head.publisher_priority = 1;
        head.payload = Bytes::new();
        head.extension_headers
            .push_immutable_extension(Bytes::from_static(&[0x0B, 0x00]));
        let (mut receiver, writer) = scripted_receiver(
            Version::Draft14,
            vec![subgroup_head_bytes(Version::Draft14, &head, 8)],
            None,
        )
        .await;
        writer.push(b"half");
        assert!(matches!(
            receive(&mut receiver).await,
            Some(Subgroup::Header(_))
        ));

        // Act
        let first = within(receiver.receive()).await;
        let second = within(receiver.receive()).await;

        // Assert
        assert!(is_malformed_at(&first, head.location), "{first:?}");
        assert!(is_malformed_at(&second, head.location), "{second:?}");
    }

    #[tokio::test]
    async fn a_malformed_inline_object_stays_failed_on_the_next_receive() {
        // Arrange: the whole object arrives with its head, so its malformed
        // Immutable Properties are checked on an inline object (draft-14 §11.2)
        let mut malformed = object_with_extensions();
        malformed.location = Location {
            group_id: 1,
            object_id: 0,
        };
        malformed.forwarding = ForwardingPreference::Subgroup { subgroup_id: 0 };
        malformed.publisher_priority = 1;
        malformed
            .extension_headers
            .push_immutable_extension(Bytes::from_static(&[0x0B, 0x00]));
        let later = Object {
            location: Location {
                group_id: 1,
                object_id: 1,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 1,
            ..object_with_extensions()
        };
        let (mut receiver, _) = scripted_receiver(
            Version::Draft14,
            vec![subgroup_objects_bytes(
                Version::Draft14,
                &[malformed.clone(), later],
            )],
            None,
        )
        .await;
        assert!(matches!(
            receive(&mut receiver).await,
            Some(Subgroup::Header(_))
        ));

        // Act
        let first = within(receiver.receive()).await;
        let second = within(receiver.receive()).await;

        // Assert: the second read returns the same error instead of the later
        // object
        assert!(is_malformed_at(&first, malformed.location), "{first:?}");
        assert!(is_malformed_at(&second, malformed.location), "{second:?}");
    }

    fn is_conflicting_at(
        result: &Result<Option<Subgroup>, StreamReceiveError>,
        at: Location,
    ) -> bool {
        matches!(
            result,
            Err(StreamReceiveError::MalformedTrack(
                MalformedTrackError::ConflictingDuplicate { location }
            )) if *location == at
        )
    }

    #[tokio::test]
    async fn a_conflicting_inline_object_stays_failed_on_the_next_receive() {
        // Arrange: two inline copies of the same Location reach one ledger,
        // the second with another payload
        let ledger = Arc::new(ObjectLedger::new());
        let first_object = Object {
            location: Location {
                group_id: 1,
                object_id: 0,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 1,
            ..object_with_extensions()
        };
        let (mut earlier, _) = scripted_receiver(
            Version::Draft14,
            vec![subgroup_object_bytes(Version::Draft14, &first_object)],
            Some(ledger.clone()),
        )
        .await;
        assert!(matches!(
            receive(&mut earlier).await,
            Some(Subgroup::Header(_))
        ));
        assert!(matches!(
            receive(&mut earlier).await,
            Some(Subgroup::Object(object)) if object == first_object
        ));
        let conflict = Object {
            payload: Bytes::from_static(b"other"),
            ..first_object
        };
        let later = Object {
            location: Location {
                group_id: 1,
                object_id: 1,
            },
            ..conflict.clone()
        };
        let (mut receiver, _) = scripted_receiver(
            Version::Draft14,
            vec![subgroup_objects_bytes(
                Version::Draft14,
                &[conflict.clone(), later],
            )],
            Some(ledger),
        )
        .await;
        assert!(matches!(
            receive(&mut receiver).await,
            Some(Subgroup::Header(_))
        ));

        // Act
        let first = within(receiver.receive()).await;
        let second = within(receiver.receive()).await;

        // Assert: the second read returns the same error instead of the later
        // object
        assert!(is_conflicting_at(&first, conflict.location), "{first:?}");
        assert!(is_conflicting_at(&second, conflict.location), "{second:?}");
    }

    #[tokio::test]
    async fn a_reader_error_after_an_object_head_stays_failed() {
        for version in [Version::Draft14, Version::Draft18] {
            // Arrange: four objects reach Object ID u64::MAX; a fifth object
            // head overflows after the reader consumed it, with its payload
            // still to come on the stream
            let header = SubgroupHeader::new(1, 0, SubgroupId::None, 0, false, false);
            let mut head_and_objects = header.encode().unwrap().to_vec();
            let largest_delta: &[u8] = match version {
                Version::Draft14 => &[0xff; 8],
                Version::Draft18 | Version::Draft23 => {
                    &[0xff, 0x3f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
                }
            };
            for _ in 0..4 {
                head_and_objects.extend_from_slice(largest_delta);
                head_and_objects.extend_from_slice(&[0x01, 0xaa]);
            }
            head_and_objects.extend_from_slice(&[0x00, 0x01]);
            let (mut receiver, _) =
                scripted_receiver(version, vec![head_and_objects, vec![0xaa]], None).await;
            assert!(matches!(
                receive(&mut receiver).await,
                Some(Subgroup::Header(_))
            ));
            for _ in 0..4 {
                assert!(matches!(
                    receive(&mut receiver).await,
                    Some(Subgroup::Object(_))
                ));
            }

            // Act
            let first = within(receiver.receive()).await;
            let second = within(receiver.receive()).await;

            // Assert: the second read returns the same error instead of
            // reading the leftover payload
            assert!(
                matches!(first, Err(StreamReceiveError::ProtocolViolation(_))),
                "{version:?}: {first:?}"
            );
            assert!(
                matches!(second, Err(StreamReceiveError::ProtocolViolation(_))),
                "{version:?}: {second:?}"
            );
        }
    }
}
