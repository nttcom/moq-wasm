use std::sync::Arc;

use crate::{
    Subscriber,
    fetch::FetchOption,
    modules::moqt::{
        control_plane::error_codes::DataStreamResetCode,
        data_plane::{
            immutable_properties,
            object::canonical_object::Object,
            object_ledger::{CopySource, ObjectLedger},
            stream::stream_receiver::StreamReceiveError,
        },
        domains::{fetch_handle::FetchRemainder, session_context::SessionContext},
        version::{FetchReader, Version, draft18::sent_requests::FetchRequestEnd},
    },
    object::{GroupOrder, Location},
};

#[derive(Debug, Clone, PartialEq)]
pub enum Fetch {
    Object(Object),
    /// draft-18 §11.4.4.2 End of Unknown Range: the objects after the
    /// previous one (or the range start) through `last` have unknown status
    /// and may exist. draft-14 never yields it.
    UnknownRange {
        last: Location,
    },
    /// The publisher finished the stream (FIN): every object of the range
    /// the publisher knows was delivered; an object missing outside the
    /// unknown ranges does not exist.
    End,
}

#[derive(Debug)]
pub struct FetchDataReceiver {
    pub request_id: u64,
    reader: FetchReader,
    arrival_generation: u64,
    /// Set for a FETCH a session that follows GOAWAY can send again.
    carry: Option<FetchCarry>,
    request_end: Option<FetchRequestEnd>,
    ledger: Option<Arc<ObjectLedger>>,
}

#[derive(Debug)]
struct FetchCarry {
    session: Arc<SessionContext>,
    remainder: FetchRemainder,
    end: Location,
}

impl FetchCarry {
    fn delivered(&mut self, location: Location) {
        match location.next() {
            Some(next) => self.remainder.start = next,
            // Nothing follows the last Location: a range from it to itself is empty.
            None => (self.remainder.start, self.end) = (location, location),
        }
    }

    fn rest_is_empty(&self) -> bool {
        let start = self.remainder.start;
        if self.end.object_id == 0 {
            start.group_id > self.end.group_id
        } else {
            (start.group_id, start.object_id) >= (self.end.group_id, self.end.object_id)
        }
    }

    /// The stream of the part not delivered yet, FETCHed on the current
    /// connection. Returns `None` if the session is still on `generation`.
    async fn rest(&mut self, generation: u64) -> anyhow::Result<Option<FetchDataReceiver>> {
        if self.session.connection().generation == generation || self.rest_is_empty() {
            return Ok(None);
        }
        let mut subscriber = Subscriber {
            session: self.session.clone(),
        };
        let handle = subscriber
            .fetch(
                self.remainder.track_namespace.clone(),
                self.remainder.track_name.clone(),
                self.remainder.start,
                self.end,
                FetchOption {
                    subscriber_priority: self.remainder.subscriber_priority,
                    group_order: GroupOrder::Ascending,
                    fill_timeout: self.remainder.fill_timeout_left(),
                },
            )
            .await?;
        let receiver = subscriber.accept_fetch_receiver(&handle).await?;
        tracing::info!(start_location = ?self.remainder.start, "FETCH sent again on the new connection");
        Ok(Some(receiver))
    }
}

impl FetchDataReceiver {
    pub(crate) fn new(request_id: u64, reader: FetchReader) -> Self {
        Self {
            request_id,
            reader,
            arrival_generation: 0,
            carry: None,
            request_end: None,
            ledger: None,
        }
    }

    pub(crate) fn check_with(&mut self, ledger: Arc<ObjectLedger>) {
        self.ledger = Some(ledger);
    }

    pub(crate) fn arrived_on(&mut self, generation: u64, request_end: Option<FetchRequestEnd>) {
        self.request_end = request_end;
        self.arrival_generation = generation;
    }

    #[cfg(test)]
    pub(crate) fn arrival_generation(&self) -> u64 {
        self.arrival_generation
    }

    pub(crate) fn carry_with(
        &mut self,
        session: Arc<SessionContext>,
        remainder: FetchRemainder,
        end: Location,
    ) {
        self.carry = Some(FetchCarry {
            session,
            remainder,
            end,
        });
    }

    pub(crate) fn set_group_order(&mut self, group_order: GroupOrder) {
        self.reader.set_group_order(group_order);
    }

    pub(crate) fn version(&self) -> Version {
        self.reader.version()
    }

    /// Stops the stream with STOP_SENDING (CANCELLED) instead of leaving it
    /// to `Drop`, which does not stop a browser transport's stream.
    pub(crate) fn stop(&mut self) {
        let version = self.reader.version();
        self.reader
            .stop(version.data_stream_reset_code(DataStreamResetCode::Cancelled));
    }

    /// Whether the objects carry their forwarding preference: draft-18 marks
    /// a datagram object (§11.4.4), while draft-14 sends it in the subgroup
    /// of its Object ID (§10.4.4).
    pub fn carries_forwarding_preference(&self) -> bool {
        self.reader.version().fetch_carries_forwarding_preference()
    }

    /// Whether a duplicate object whose status differs from an earlier copy
    /// makes the track malformed on this session: draft-14 §8.1 compares the
    /// status, draft-18 §9.1 does not.
    pub fn compares_duplicate_status(&self) -> bool {
        self.reader.version().compares_duplicate_status()
    }

    /// The next object or range of the response. An object that repeats one
    /// the session received before with other properties fails with
    /// `StreamReceiveError::MalformedTrack` and is not returned; a stream
    /// that cannot be read on, a reset one included, fails with its
    /// `StreamReceiveError`.
    pub async fn receive(&mut self) -> Result<Fetch, StreamReceiveError> {
        loop {
            let error = match self.reader.next().await {
                Ok(fetched) => {
                    if let Fetch::Object(object) = &fetched {
                        let version = self.reader.version();
                        immutable_properties::check(version, object)
                            .map_err(StreamReceiveError::MalformedTrack)?;
                        if let Some(ledger) = &self.ledger {
                            ledger
                                .check(object, CopySource::Fetch(version))
                                .map_err(StreamReceiveError::MalformedTrack)?;
                        }
                    }
                    match (&fetched, &mut self.carry) {
                        (Fetch::Object(object), Some(carry)) => carry.delivered(object.location),
                        (Fetch::End, _) => {
                            self.response_ended();
                            self.ledger = None;
                        }
                        _ => {}
                    }
                    return Ok(fetched);
                }
                Err(error) => error,
            };
            self.response_ended();
            match &error {
                StreamReceiveError::Decode(_) | StreamReceiveError::ProtocolViolation(_) => {
                    tracing::error!(%error, "Failed to decode the fetch stream")
                }
                StreamReceiveError::MalformedTrack(_) => {
                    tracing::warn!(%error, "the fetch stream made its track malformed")
                }
                StreamReceiveError::Closed(_) => tracing::debug!(%error, "Fetch stream ended"),
            }
            if let Some(carry) = &mut self.carry
                && matches!(error, StreamReceiveError::Closed(_))
            {
                match carry.rest(self.arrival_generation).await {
                    Ok(Some(rest)) => {
                        self.reader = rest.reader;
                        self.arrival_generation = rest.arrival_generation;
                        self.request_end = rest.request_end;
                        continue;
                    }
                    Ok(None) => {}
                    Err(rest_error) => {
                        tracing::warn!(
                            error = format!("{rest_error:#}"),
                            "the rest of the FETCH was not sent again"
                        );
                    }
                }
            }
            self.ledger = None;
            return Err(error);
        }
    }

    fn response_ended(&mut self) {
        if let Some(request_end) = self.request_end.take() {
            request_end.response_ended();
        }
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use tokio::time::timeout;

    use super::{Fetch, FetchCarry};
    use crate::{
        modules::{
            moqt::{
                control_plane::{error_codes::DataStreamResetCode, options::FetchOption},
                domains::fetch_handle::FetchRemainder,
                names::TrackNamespace,
            },
            test_support::{
                HANDSHAKE_TIMEOUT, fetched_draft18_stream, fetched_stream,
                in_memory_draft18_sessions, location, object_with_extensions, read_fetch_objects,
                within,
            },
        },
        object::{ExtensionHeaders, Location, Object, ObjectStatus, ReadError, StreamReceiveError},
    };

    #[tokio::test]
    async fn fetch_preserves_objects_and_reports_fin_after_the_last_object() {
        // Arrange
        let mut stream = fetched_stream("fetch-object-roundtrip").await;
        let expected = [
            object_with_extensions(),
            Object {
                location: location(16_384, 16_386),
                status: ObjectStatus::DoesNotExist,
                extension_headers: ExtensionHeaders::default(),
                payload: Bytes::new(),
                ..object_with_extensions()
            },
            Object {
                location: location(16_384, 16_387),
                payload: Bytes::new(),
                ..object_with_extensions()
            },
            Object {
                location: location(16_384, 16_388),
                status: ObjectStatus::EndOfGroup,
                payload: Bytes::new(),
                ..object_with_extensions()
            },
            Object {
                location: location(16_385, 0),
                status: ObjectStatus::EndOfTrack,
                payload: Bytes::new(),
                ..object_with_extensions()
            },
        ];

        // Act
        within(async {
            for object in &expected {
                stream.sender.send_object(object).await.unwrap();
            }
            stream.sender.close().await.unwrap();
        })
        .await;

        // Assert
        assert_eq!(
            within(read_fetch_objects(&mut stream.receiver)).await,
            expected
        );
    }

    #[tokio::test]
    async fn fetch_reports_reset_as_an_error_after_a_delivered_object() {
        // Arrange
        let mut stream = fetched_stream("fetch-object-reset").await;
        let expected = object_with_extensions();
        within(stream.sender.send_object(&expected)).await.unwrap();
        let Fetch::Object(_) = within(stream.receiver.receive()).await.unwrap() else {
            panic!("expected an object before RESET");
        };

        // Act
        timeout(
            HANDSHAKE_TIMEOUT,
            stream.sender.reset(DataStreamResetCode::InternalError),
        )
        .await
        .unwrap()
        .unwrap();
        let result = within(stream.receiver.receive()).await;

        // Assert: the reset stays typed so `client::Fetch` can name its code
        assert!(
            matches!(result, Err(StreamReceiveError::Closed(ReadError::Reset(0)))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn the_remainder_of_a_fetch_follows_the_largest_object_id() {
        // Arrange
        let (client, _server) = in_memory_draft18_sessions().await;
        let mut carry = FetchCarry {
            session: client.context().clone(),
            remainder: FetchRemainder::new(
                TrackNamespace::from(["ns"]),
                "track".into(),
                location(0, 0),
                &FetchOption::default(),
            ),
            end: Location::MAX,
        };

        // Act: the last object of group 0, then the last Location
        carry.delivered(location(0, u64::MAX));
        let after_group = carry.remainder.start;
        carry.delivered(Location::MAX);

        // Assert: the next group follows, and nothing follows the last Location
        assert_eq!(after_group, location(1, 0));
        assert!(carry.rest_is_empty());
    }

    #[tokio::test]
    async fn a_draft14_fetch_compares_the_status_of_duplicates() {
        // Act
        let stream = fetched_stream("fetch-draft14-duplicate-status").await;
        // Assert: draft-14 §8.1
        assert!(stream.receiver.compares_duplicate_status());
    }

    #[tokio::test]
    async fn a_draft18_fetch_does_not_compare_the_status_of_duplicates() {
        // Act
        let stream = fetched_draft18_stream("fetch-draft18-duplicate-status").await;
        // Assert: draft-18 §9.1 compares only the forwarding preference,
        // subgroup, priority and payload
        assert!(!stream.receiver.compares_duplicate_status());
    }
}
