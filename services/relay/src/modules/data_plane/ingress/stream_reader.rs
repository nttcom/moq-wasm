use std::time::Duration;

use moqt::object::{ObjectStatus, SubgroupPart, SubgroupStart};
use tokio::sync::mpsc;
use tracing::Span;

use crate::modules::{
    data_plane::{
        cache::{
            cached_object::{CachedObject, object_memory_len},
            subgroup_key::SubgroupKey,
            track_cache::{
                OpenSubgroupGuard, PIECE_OVERHEAD_BYTES, PartialObjectWriter, TrackCache,
            },
            unfinished_bytes::UnfinishedObject,
        },
        ingress::ingest_task::TrackIngest,
    },
    domain::{session_peer::SessionPeer, track_key::TrackKey},
    session::{data_receiver::stream_receiver::StreamReceiver, session_event::SessionEvent},
};

const STALLED_PAYLOAD_TIMEOUT: Duration = Duration::from_secs(10);

struct ReceivedHeader {
    start: SubgroupStart,
    prev_object_id: Option<u64>,
}

pub(crate) async fn read_stream(
    ingest: TrackIngest,
    mut receiver: Box<dyn StreamReceiver>,
    span: Span,
) {
    let TrackIngest {
        track_key,
        cache,
        publisher_peer,
        publisher_mailbox_sender,
        mut stop_receiver,
        stamp,
        unfinished,
    } = ingest;
    let mut header: Option<ReceivedHeader> = None;
    let mut ingest: Option<OpenSubgroupGuard<'_>> = None;
    let mut partial: Option<(PartialObjectWriter<'_>, UnfinishedObject<'_>)> = None;
    loop {
        let receive_result = tokio::select! {
            _ = stop_receiver.changed() => {
                span.record("end_reason", "stopped");
                tracing::debug!("stream reader stopped");
                return;
            }
            result = receiver.receive_object() => result,
            () = tokio::time::sleep(STALLED_PAYLOAD_TIMEOUT), if partial.is_some() => {
                // Dropping `receiver` sends STOP_SENDING.
                span.record("end_reason", "stalled_payload");
                tracing::warn!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "object payload stalled; stopping the stream");
                return;
            }
        };

        match receive_result {
            Ok(Some(SubgroupPart::Header(start))) => {
                span.record("group_id", start.group_id);
                let Some(opened) = open_subgroup(&cache, publisher_peer, &span, &start) else {
                    // Dropping `receiver` sends STOP_SENDING.
                    span.record("end_reason", "subgroup_limit");
                    tracing::warn!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "the group tracks too many subgroups; stopping the stream");
                    return;
                };
                ingest = Some(opened);
                header = Some(ReceivedHeader {
                    start,
                    prev_object_id: None,
                });
            }
            Ok(Some(SubgroupPart::Object(object))) => {
                let (Some(header), Some(current)) = (header.as_mut(), ingest.as_mut()) else {
                    span.record("end_reason", "object_before_header");
                    tracing::error!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "subgroup object received before its header");
                    return;
                };
                header.prev_object_id = Some(object.location.object_id);
                let end_reason = match object.status {
                    ObjectStatus::EndOfGroup => Some("end_of_group"),
                    ObjectStatus::EndOfTrack => Some("end_of_track"),
                    _ => None,
                };
                let object = stamp.apply(CachedObject::from_object(object));
                if current.insert(object).is_err() {
                    report_malformed_track(&span, &publisher_mailbox_sender, &track_key);
                    return;
                }
                if let Some(end_reason) = end_reason {
                    span.record("end_reason", end_reason);
                    if let Some(ingest) = ingest.take() {
                        ingest.finish();
                    }
                    return;
                }
            }
            Ok(Some(SubgroupPart::ObjectStart {
                object,
                payload_len,
            })) => {
                let (Some(header), Some(current)) = (header.as_mut(), ingest.as_ref()) else {
                    span.record("end_reason", "object_before_header");
                    tracing::error!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "subgroup object received before its header");
                    return;
                };
                header.prev_object_id = Some(object.location.object_id);
                let mut bytes = unfinished.object();
                if !count_unfinished(&mut bytes, object_memory_len(&object, 0), &span, &track_key) {
                    return;
                }
                partial = Some((current.begin_object(object, payload_len), bytes));
            }
            Ok(Some(SubgroupPart::Payload { data, last })) => {
                let (Some((writer, bytes)), Some(current)) = (partial.as_mut(), ingest.as_ref())
                else {
                    span.record("end_reason", "payload_outside_object");
                    tracing::error!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "payload received outside an object");
                    return;
                };
                if !count_unfinished(bytes, data.len() + PIECE_OVERHEAD_BYTES, &span, &track_key) {
                    return;
                }
                writer.append(data);
                if !last {
                    continue;
                }
                let object = stamp.apply(CachedObject::from_object(writer.assemble()));
                if current.insert(object).is_err() {
                    report_malformed_track(&span, &publisher_mailbox_sender, &track_key);
                    return;
                }
                if let Some((writer, _)) = partial.take() {
                    writer.finish();
                }
            }
            Ok(None) if partial.is_some() => {
                span.record("end_reason", "fin_inside_payload");
                tracing::error!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "stream finished inside an object's payload");
                return;
            }
            Ok(None) => {
                span.record("end_reason", "fin");
                // draft-18 §2.4.2: the final object is the last one received before
                // the FIN. A stream without one ends a group whose objects the
                // subscription's filter left out, so they stay unknown.
                if let (Some(header), Some(ingest)) = (&header, &ingest)
                    && header.start.ends_group
                    && let Some(last_object_id) = header.prev_object_id
                    && let Some(end_of_group_id) = last_object_id.checked_add(1)
                {
                    let end_of_group =
                        stamp.apply(CachedObject::end_of_group(&header.start, end_of_group_id));
                    if ingest.insert(end_of_group).is_err() {
                        report_malformed_track(&span, &publisher_mailbox_sender, &track_key);
                        return;
                    }
                }
                if let Some(ingest) = ingest.take() {
                    ingest.finish();
                }
                tracing::debug!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "stream finished");
                return;
            }
            Err(moqt::object::StreamReceiveError::Closed(error)) => {
                span.record("end_reason", "transport_closed");
                tracing::debug!(%error, "stream transport closed");
                return;
            }
            Err(moqt::object::StreamReceiveError::Decode(error)) => {
                span.record("end_reason", "decode_error");
                tracing::error!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, %error, "failed to decode stream data");
                return;
            }
            Err(moqt::object::StreamReceiveError::MalformedTrack(error)) => {
                tracing::warn!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, %error, "malformed track on the stream");
                cache.mark_malformed();
                report_malformed_track(&span, &publisher_mailbox_sender, &track_key);
                return;
            }
            Err(moqt::object::StreamReceiveError::ProtocolViolation(error)) => {
                span.record("end_reason", "protocol_violation");
                tracing::error!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, %error, "protocol violation on the stream");
                let _ = publisher_mailbox_sender
                    .send(SessionEvent::ProtocolViolationDetected { reason: error });
                return;
            }
            Err(error) => {
                span.record("end_reason", "receive_error");
                tracing::error!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, %error, "failed to receive stream data");
                return;
            }
        }
    }
}

/// Counts `len` more bytes of an arriving object. On false the caller drops
/// the stream's receiver, which sends STOP_SENDING.
fn count_unfinished(
    object: &mut UnfinishedObject<'_>,
    len: usize,
    span: &Span,
    track_key: &TrackKey,
) -> bool {
    let counted = object.add(len);
    if !counted {
        span.record("end_reason", "unfinished_bytes_limit");
        tracing::warn!(publisher_session_id = object.publisher_session_id().as_u64(), track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "too many bytes of unfinished objects; stopping the stream");
    }
    counted
}

pub(crate) fn report_malformed_track(
    span: &Span,
    publisher_mailbox_sender: &mpsc::UnboundedSender<SessionEvent>,
    track_key: &TrackKey,
) {
    span.record("end_reason", "malformed_track");
    tracing::warn!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "malformed track detected; stopping stream ingest");
    let _ = publisher_mailbox_sender.send(SessionEvent::MalformedTrackDetected(track_key.clone()));
}

fn open_subgroup<'a>(
    cache: &'a TrackCache,
    publisher_peer: SessionPeer,
    span: &Span,
    start: &SubgroupStart,
) -> Option<OpenSubgroupGuard<'a>> {
    span.record("subgroup_id", start.subgroup_id);
    let key = SubgroupKey::Stream {
        group_id: start.group_id,
        subgroup_id: start.subgroup_id,
    };
    cache
        .open_stream_subgroup(key, publisher_peer)
        .map(|guard| guard.with_first_object(start.first_object))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use moqt::object::{
        ExtensionHeaders, KeyValuePair, MalformedTrackError, ObjectStatus, VariantType,
    };

    use super::*;
    use crate::modules::{
        data_plane::cache::{
            cached_object::OBJECT_OVERHEAD_BYTES,
            track_cache::{
                FetchContext, FetchRangeResolution, MAX_SUBGROUPS_PER_GROUP, NextObject,
            },
        },
        session::session_event::SessionEvent,
        test_support::mock_session::wait_until,
        test_support::relay_harness::{
            RelayHarness, UpstreamSubgroupStream,
            fixtures::{
                cached_object::{fill_group_with_subgroups, stream_key, subgroup_key},
                data_object::{
                    make_header, make_header_with, make_object_in_subgroup, make_object_start,
                    make_payload_object, make_payload_piece, make_status_object,
                },
                location,
            },
        },
    };

    fn payload(object_id: u64) -> SubgroupPart {
        make_payload_object(0, object_id, Bytes::from_static(b"payload"))
    }

    fn send_all(upstream_stream: &UpstreamSubgroupStream, objects: Vec<SubgroupPart>) {
        for object in objects {
            upstream_stream.send(object);
        }
    }

    #[tokio::test]
    async fn objects_expire_after_the_upstream_max_cache_duration() {
        // Arrange
        let max_cache_duration = Duration::from_millis(50);
        let harness = RelayHarness::with_max_cache_duration(Some(max_cache_duration));
        let mut upstream_stream = harness.open_upstream_stream();
        send_all(
            &upstream_stream,
            vec![
                make_header(0),
                payload(0),
                make_status_object(0, 1, ObjectStatus::EndOfGroup),
            ],
        );
        upstream_stream.wait_reader_end().await;
        tokio::time::sleep(max_cache_duration).await;

        // Act
        let resolution = harness.cache().resolve_fetch_range(
            location(0, 0),
            location(0, 2),
            FetchContext::default(),
        );

        // Assert: both objects, the End of Group included, expired
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    #[tokio::test]
    async fn end_of_group_status_closes_subgroup_and_notifies() {
        // Arrange
        let harness = RelayHarness::new();
        let mut subgroup_opened_receiver = harness.subscribe_subgroup_opened();
        let mut upstream_stream = harness.open_upstream_stream();
        // Act
        send_all(
            &upstream_stream,
            vec![
                make_header(0),
                payload(0),
                make_status_object(0, 1, ObjectStatus::EndOfGroup),
            ],
        );
        upstream_stream.wait_reader_end().await;
        // Assert
        assert_eq!(
            subgroup_opened_receiver.try_recv().map(|run| run.key),
            Ok(stream_key(0))
        );
        assert_eq!(
            harness.cached_object_ids(stream_key(0)).await,
            vec![(0, ObjectStatus::Normal), (1, ObjectStatus::EndOfGroup)]
        );
        assert!(matches!(
            harness.subgroup_end_after(stream_key(0), 1).await,
            NextObject::Finished
        ));
    }

    async fn assert_open_subgroup_ends_on(
        terminate: impl FnOnce(&UpstreamSubgroupStream),
        finished: bool,
    ) {
        // Arrange
        let harness = RelayHarness::new();
        let mut subgroup_opened_receiver = harness.subscribe_subgroup_opened();
        let mut upstream_stream = harness.open_upstream_stream();
        send_all(&upstream_stream, vec![make_header(0), payload(0)]);
        // Act
        terminate(&upstream_stream);
        upstream_stream.wait_reader_end().await;
        // Assert
        assert_eq!(
            subgroup_opened_receiver.try_recv().map(|run| run.key),
            Ok(stream_key(0))
        );
        let end = harness.subgroup_end_after(stream_key(0), 0).await;
        assert_eq!(
            matches!(end, NextObject::Finished),
            finished,
            "unexpected end: {end:?}"
        );
    }

    #[tokio::test]
    async fn a_stream_for_a_new_subgroup_of_a_full_group_is_stopped_uncached() {
        // Arrange
        let harness = RelayHarness::new();
        fill_group_with_subgroups(harness.cache(), 0);
        let subgroup_id = MAX_SUBGROUPS_PER_GROUP as u64;
        let mut upstream_stream = harness.open_upstream_stream();

        // Act
        send_all(
            &upstream_stream,
            vec![
                make_header_with(0, subgroup_id, false),
                make_object_in_subgroup(0, subgroup_id, 0),
            ],
        );
        upstream_stream.wait_reader_end().await;

        // Assert
        assert!(
            harness
                .cached_object_ids(subgroup_key(0, subgroup_id))
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn fin_finishes_the_open_subgroup() {
        assert_open_subgroup_ends_on(UpstreamSubgroupStream::fin, true).await;
    }

    #[tokio::test]
    async fn transport_close_aborts_the_open_subgroup() {
        assert_open_subgroup_ends_on(UpstreamSubgroupStream::reset, false).await;
    }

    #[tokio::test]
    async fn decode_failure_aborts_the_open_subgroup() {
        assert_open_subgroup_ends_on(UpstreamSubgroupStream::decode_error, false).await;
    }

    #[tokio::test]
    async fn stop_signal_closes_open_subgroup() {
        // Arrange: the stream stays open after two objects
        let harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();
        send_all(&upstream_stream, vec![make_header(0), payload(0)]);
        harness.wait_largest_location(location(0, 0)).await;
        // Act
        harness.stop_ingest();
        upstream_stream.wait_reader_end().await;
        // Assert: a stopped reader cannot vouch for the subgroup's tail
        assert!(matches!(
            harness.subgroup_end_after(stream_key(0), 0).await,
            NextObject::Aborted
        ));
    }

    #[tokio::test]
    async fn a_stalled_payload_stops_the_stream_and_aborts_its_object() {
        // Arrange
        let harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();
        send_all(
            &upstream_stream,
            vec![
                make_header(0),
                payload(0),
                make_object_start(0, 1, 100),
                make_payload_piece(b"part", false),
            ],
        );
        harness.wait_largest_location(location(0, 0)).await;
        let next = harness.subgroup_end_after(stream_key(0), 0).await;
        let NextObject::Partial(_) = next else {
            panic!("object 1 should be arriving, got {next:?}");
        };
        tokio::time::pause();

        // Act
        tokio::time::advance(STALLED_PAYLOAD_TIMEOUT).await;
        upstream_stream.wait_reader_end().await;

        // Assert
        assert!(matches!(
            harness.subgroup_end_after(stream_key(0), 0).await,
            NextObject::Aborted
        ));
    }

    /// An object stopped one byte into its payload, with `pairs` extension headers.
    fn arriving_with_headers(group_id: u64, pairs: usize) -> Vec<SubgroupPart> {
        let SubgroupPart::ObjectStart {
            mut object,
            payload_len,
        } = make_object_start(group_id, 0, 8)
        else {
            unreachable!("make_object_start starts an object")
        };
        object.extension_headers = ExtensionHeaders::new(vec![
            KeyValuePair {
                key: 2,
                value: VariantType::Even(0),
            };
            pairs
        ]);
        vec![
            make_header(group_id),
            SubgroupPart::ObjectStart {
                object,
                payload_len,
            },
            make_payload_piece(b"x", false),
        ]
    }

    #[tokio::test]
    async fn the_extension_headers_of_an_arriving_object_count_against_the_limit() {
        // Arrange: room for one object with 100 header pairs, not for two
        let headers = 100 * size_of::<KeyValuePair>() as u64;
        let held = OBJECT_OVERHEAD_BYTES + headers + PIECE + 1;
        let mut harness = RelayHarness::new();
        harness.limit_unfinished_bytes(2 * held - PIECE - 2);
        let first = harness.open_upstream_stream();
        send_all(&first, arriving_with_headers(0, 100));
        wait_until(|| harness.unfinished_bytes() == held)
            .await
            .unwrap();

        // Act: the second object's headers alone take the session over
        let mut second = harness.open_upstream_stream();
        send_all(&second, arriving_with_headers(1, 100));
        second.wait_reader_end().await;

        // Assert
        assert_eq!(harness.unfinished_bytes(), held);
    }

    const PIECE: u64 = PIECE_OVERHEAD_BYTES as u64;

    fn arriving(subgroup_id: u64, piece: &'static [u8]) -> Vec<SubgroupPart> {
        vec![
            make_header_with(0, subgroup_id, false),
            make_object_start(0, subgroup_id, 8),
            make_payload_piece(piece, false),
        ]
    }

    #[tokio::test]
    async fn a_stream_over_the_unfinished_bytes_limit_is_stopped_and_the_others_finish() {
        // Arrange: two objects arriving, room for a third whose piece has 8 bytes
        let mut harness = RelayHarness::new();
        harness.limit_unfinished_bytes(3 * (OBJECT_OVERHEAD_BYTES + PIECE) + 16);
        let mut first = harness.open_upstream_stream();
        send_all(&first, arriving(0, b"keyf"));
        let mut second = harness.open_upstream_stream();
        send_all(&second, arriving(1, b"keyf"));
        let held = 2 * (OBJECT_OVERHEAD_BYTES + PIECE + 4);
        wait_until(|| harness.unfinished_bytes() == held)
            .await
            .unwrap();

        // Act: the newest stream's next piece takes the session over
        let mut newest = harness.open_upstream_stream();
        send_all(&newest, arriving(2, b"keyframe!"));
        newest.wait_reader_end().await;
        let held_after_the_stop = harness.unfinished_bytes();
        for stream in [&mut first, &mut second] {
            stream.send(make_payload_piece(b"rame", true));
            stream.fin();
            stream.wait_reader_end().await;
        }

        // Assert
        assert_eq!(held_after_the_stop, held);
        assert_eq!(harness.unfinished_bytes(), 0);
        // The mock's objects are all of subgroup 0; the newest one's is not cached.
        assert_eq!(
            harness.cached_object_ids(stream_key(0)).await,
            vec![(0, ObjectStatus::Normal), (1, ObjectStatus::Normal)]
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum ObjectEnd {
        Complete,
        FinInsidePayload,
        Stalled,
        Reset,
        SessionEnded,
    }

    #[tokio::test]
    async fn every_end_of_an_arriving_object_gives_its_bytes_back() {
        for end in [
            ObjectEnd::Complete,
            ObjectEnd::FinInsidePayload,
            ObjectEnd::Stalled,
            ObjectEnd::Reset,
            ObjectEnd::SessionEnded,
        ] {
            // Arrange
            let harness = RelayHarness::new();
            let mut stream = harness.open_upstream_stream();
            send_all(&stream, arriving(0, b"keyf"));
            wait_until(|| harness.unfinished_bytes() == OBJECT_OVERHEAD_BYTES + PIECE + 4)
                .await
                .unwrap();

            // Act
            match end {
                ObjectEnd::Complete => {
                    stream.send(make_payload_piece(b"rame", true));
                    stream.fin();
                }
                ObjectEnd::FinInsidePayload => stream.fin(),
                ObjectEnd::Stalled => {
                    tokio::time::pause();
                    tokio::time::advance(STALLED_PAYLOAD_TIMEOUT).await;
                }
                ObjectEnd::Reset => stream.reset(),
                ObjectEnd::SessionEnded => harness.stop_ingest(),
            }
            stream.wait_reader_end().await;
            if matches!(end, ObjectEnd::Stalled) {
                tokio::time::resume();
            }

            // Assert
            assert_eq!(harness.unfinished_bytes(), 0, "{end:?}");
        }
    }

    #[tokio::test]
    async fn a_stream_idle_between_objects_stays_open() {
        // Arrange
        let harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();
        send_all(&upstream_stream, vec![make_header(0), payload(0)]);
        harness.wait_largest_location(location(0, 0)).await;
        tokio::time::pause();

        // Act
        let reading = upstream_stream
            .reader_runs_for(STALLED_PAYLOAD_TIMEOUT * 2)
            .await;

        // Assert
        assert!(reading, "the reader stopped an idle stream");
        upstream_stream.send(payload(1));
        assert_eq!(
            harness.wait_largest_location(location(0, 1)).await,
            location(0, 1)
        );
    }

    #[tokio::test]
    async fn end_of_group_header_type_synthesizes_status_object_on_fin() {
        // Arrange: Type 0x18 header (last object before FIN ends the group)
        let harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();
        // Act
        send_all(
            &upstream_stream,
            vec![make_header_with(0, 0, true), payload(0), payload(1)],
        );
        upstream_stream.fin();
        upstream_stream.wait_reader_end().await;
        // Assert: the End of Group becomes canonical data at last_id + 1
        assert_eq!(
            harness.cached_object_ids(stream_key(0)).await,
            vec![
                (0, ObjectStatus::Normal),
                (1, ObjectStatus::Normal),
                (2, ObjectStatus::EndOfGroup)
            ]
        );
    }

    #[tokio::test]
    async fn a_stream_that_ends_the_group_without_an_object_leaves_its_objects_unknown() {
        // Arrange
        let harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();

        // Act
        send_all(&upstream_stream, vec![make_header_with(0, 0, true)]);
        upstream_stream.fin();
        upstream_stream.wait_reader_end().await;

        // Assert: a FETCH of object 0 goes upstream
        assert_eq!(
            harness.cache().resolve_fetch_range(
                location(0, 0),
                location(0, 1),
                FetchContext {
                    known_largest: Some(location(0, 0)),
                    ..Default::default()
                }
            ),
            FetchRangeResolution::NotCovered
        );
    }

    #[tokio::test]
    async fn conflicting_synthesized_end_of_group_reports_the_malformed_track() {
        // Arrange: subgroup 0 already holds a Normal object 1; a Type 0x1C stream
        // for subgroup 1 ends after object 0, so its End of Group lands on id 1
        let mut harness = RelayHarness::new();
        let mut first_stream = harness.open_upstream_stream();
        send_all(&first_stream, vec![make_header(0), payload(0), payload(1)]);
        first_stream.fin();
        first_stream.wait_reader_end().await;
        let mut second_stream = harness.open_upstream_stream();
        // Act
        send_all(
            &second_stream,
            vec![
                make_header_with(0, 1, true),
                make_object_in_subgroup(0, 1, 0),
            ],
        );
        second_stream.fin();
        second_stream.wait_reader_end().await;
        // Assert
        harness.wait_track_malformed().await;
        let event = harness.expect_session_event().await;
        assert!(matches!(event, SessionEvent::MalformedTrackDetected(_)));
    }

    #[tokio::test]
    async fn a_malformed_track_on_the_stream_marks_the_track_malformed() {
        // Arrange
        let mut harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();
        send_all(&upstream_stream, vec![make_header(0), payload(0)]);
        // Act
        upstream_stream.malformed_track(MalformedTrackError::ConflictingDuplicate {
            location: location(0, 0),
        });
        upstream_stream.wait_reader_end().await;
        // Assert
        harness.wait_track_malformed().await;
        let event = harness.expect_session_event().await;
        assert!(matches!(event, SessionEvent::MalformedTrackDetected(_)));
    }

    #[tokio::test]
    async fn unknown_object_status_terminates_the_publisher_session() {
        // Arrange: moqt rejects a status draft-14 §10.2.1.1 does not define
        let mut harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();
        // Act
        send_all(&upstream_stream, vec![make_header(0), payload(0)]);
        upstream_stream.protocol_violation();
        upstream_stream.wait_reader_end().await;
        // Assert: the object is not cached and the session is reported for termination
        assert_eq!(
            harness.cached_object_ids(stream_key(0)).await,
            vec![(0, ObjectStatus::Normal)]
        );
        let event = harness.expect_session_event().await;
        assert!(matches!(
            event,
            SessionEvent::ProtocolViolationDetected { .. }
        ));
    }

    #[tokio::test]
    async fn end_of_group_header_type_does_not_synthesize_on_reset() {
        // Arrange: a reset stream cannot tell where the group ended (§10.4.2)
        let harness = RelayHarness::new();
        let mut upstream_stream = harness.open_upstream_stream();
        // Act
        send_all(
            &upstream_stream,
            vec![make_header_with(0, 0, true), payload(0)],
        );
        upstream_stream.reset();
        upstream_stream.wait_reader_end().await;
        // Assert
        assert_eq!(
            harness.cached_object_ids(stream_key(0)).await,
            vec![(0, ObjectStatus::Normal)]
        );
    }
}
