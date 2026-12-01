use tokio::{
    sync::oneshot,
    task::JoinSet,
    time::{Instant, sleep_until},
};
use tracing::{Instrument, Span};

use crate::modules::{
    data_plane::{
        PUBLISH_DONE_GRACE_PERIOD,
        cache::cached_object::CachedObject,
        ingress::{
            datagram_reader::DatagramGroup,
            ingest_task::{TrackIngest, UpstreamEnd},
            stream_reader::{read_stream, report_malformed_track},
        },
    },
    session::data_receiver::receiver::{DataReceiver, UpstreamData},
};

#[derive(Debug)]
pub(crate) enum TrackReadExit {
    /// The ingest's stop signal fired.
    Stopped,
    /// Every stream accepted was read, and the upstream subscription ended:
    /// with the PUBLISH_DONE that ended it, if one was handed over.
    Finished(Option<UpstreamEnd>),
}

/// Ingests one upstream subscription: each subgroup stream is read in a task
/// of its own, the datagrams here, in arrival order. The track counts as live
/// in the cache from its first data on.
///
/// Once `end_receiver` hands over the subscription's PUBLISH_DONE, the
/// streams it counts may still be inbound (draft-18 §10.11): reading goes on
/// until that many streams have been accepted and read, or the data receiver
/// ended and every accepted stream was read, or `PUBLISH_DONE_GRACE_PERIOD`
/// passed.
pub(crate) async fn read_track(
    mut ingest: TrackIngest,
    mut receiver: Box<dyn DataReceiver>,
    track_span: Span,
    mut end_receiver: oneshot::Receiver<UpstreamEnd>,
) -> TrackReadExit {
    ingest.stamp.status_may_change = !receiver.compares_duplicate_status();
    let cache = ingest.cache.clone();
    let mut datagram_group = DatagramGroup::new(&cache);
    let mut readers = JoinSet::new();
    let mut live = false;
    let mut receiving = true;
    let mut accepted_streams: u64 = 0;
    let mut end_open = true;
    let mut ending: Option<(UpstreamEnd, Instant)> = None;
    let stopped = loop {
        let counted_streams_read = readers.is_empty()
            && (!receiving
                || ending
                    .as_ref()
                    .is_some_and(|(end, _)| accepted_streams >= end.stream_count));
        if counted_streams_read {
            break false;
        }
        let grace_deadline = ending.as_ref().map(|(_, deadline)| *deadline);
        tokio::select! {
            _ = ingest.stop_receiver.changed() => {
                tracing::debug!("track ingress stopped");
                break true;
            }
            end = &mut end_receiver, if end_open => {
                end_open = false;
                if let Ok(end) = end {
                    tracing::debug!(accepted_streams, stream_count = end.stream_count, "upstream subscription ended; reading its inbound streams");
                    ending = Some((end, Instant::now() + PUBLISH_DONE_GRACE_PERIOD));
                }
            }
            () = sleep_until(grace_deadline.unwrap_or_else(Instant::now)), if grace_deadline.is_some() => {
                tracing::debug!(accepted_streams, "streams still inbound when the PUBLISH_DONE grace period ended");
                break false;
            }
            data = receiver.next(), if receiving => {
                if data.is_ok() && !live {
                    live = true;
                    cache.begin_live_ingest();
                }
                match data {
                Ok(UpstreamData::Subgroup(stream)) => {
                    accepted_streams += 1;
                    let span = tracing::debug_span!(
                        parent: &track_span,
                        "relay.dataplane.ingress.stream",
                        track_namespace = %ingest.track_key.track_namespace, track_name = %ingest.track_key.track_name,
                        group_id = tracing::field::Empty,
                        subgroup_id = tracing::field::Empty,
                        end_reason = tracing::field::Empty,
                    );
                    // Also instrument with the track span, so the task stays inside it
                    // when the debug stream span is disabled.
                    readers.spawn(
                        read_stream(ingest.clone(), stream, span.clone())
                            .instrument(span)
                            .instrument(track_span.clone()),
                    );
                }
                Ok(UpstreamData::Datagram(object)) => {
                    let object = ingest.stamp.apply(CachedObject::from_object(object));
                    if datagram_group.insert(object).is_err() {
                        report_malformed_track(
                            &Span::current(),
                            &ingest.publisher_mailbox_sender,
                            &ingest.track_key,
                        );
                        break false;
                    }
                }
                Err(error) => {
                    if error.is::<moqt::object::MalformedTrackError>() {
                        cache.mark_malformed();
                        report_malformed_track(
                            &Span::current(),
                            &ingest.publisher_mailbox_sender,
                            &ingest.track_key,
                        );
                        break false;
                    }
                    // The accepted streams are still read.
                    tracing::debug!(track_namespace = %ingest.track_key.track_namespace, track_name = %ingest.track_key.track_name, %error, "upstream subscription ended");
                    receiving = false;
                }
                }
            },
            Some(result) = readers.join_next() => {
                if let Err(e) = result {
                    tracing::error!(error = ?e, "stream read task panicked");
                }
            }
        }
    };
    readers.detach_all();
    if live {
        cache.end_live_ingest();
    }
    if stopped {
        return TrackReadExit::Stopped;
    }
    TrackReadExit::Finished(match ending {
        Some((end, _)) => Some(end),
        // A PUBLISH_DONE handed over while the reading finished.
        None if end_open => {
            end_receiver.close();
            end_receiver.try_recv().ok()
        }
        None => None,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::TrackReadExit;
    use crate::modules::{
        data_plane::{PUBLISH_DONE_GRACE_PERIOD, ingress::ingest_task::UpstreamEnd},
        domain::{delivery_stats::UNKNOWN_STREAM_COUNT, publish_done_reason::PublishDoneReason},
        session::session_event::SessionEvent,
        test_support::relay_harness::{
            FailingUpstream, RelayHarness, fixtures::cached_object::stream_key,
        },
    };

    fn publish_done(stream_count: u64) -> UpstreamEnd {
        UpstreamEnd {
            reason: PublishDoneReason::publisher_session_closed(),
            stream_count,
        }
    }

    fn ended_with_publish_done(exit: TrackReadExit) -> bool {
        matches!(
            exit,
            TrackReadExit::Finished(Some(UpstreamEnd { reason, .. }))
                if reason == PublishDoneReason::publisher_session_closed()
        )
    }

    #[tokio::test]
    async fn a_stream_arriving_after_publish_done_is_read_before_the_ingest_ends() {
        // Arrange
        let harness = RelayHarness::new();
        let (upstream, end_sender, ingest) = harness.start_ending_track_ingest();

        // Act
        end_sender.send(publish_done(1)).unwrap();
        let stream = upstream.open_stream();
        stream.header(0);
        stream.object(0);
        stream.fin();
        let exit = ingest.await.unwrap();

        // Assert
        assert!(ended_with_publish_done(exit));
        assert_eq!(harness.cached_object_ids(stream_key(0)).await.len(), 1);
    }

    #[tokio::test]
    async fn publish_done_counting_no_stream_ends_the_ingest_at_once() {
        // Arrange
        let harness = RelayHarness::new();
        let (_upstream, end_sender, ingest) = harness.start_ending_track_ingest();

        // Act
        end_sender.send(publish_done(0)).unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(1), ingest).await;

        // Assert
        assert!(ended_with_publish_done(exit.unwrap().unwrap()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_grace_period_ends_the_wait_for_counted_streams_that_never_arrive() {
        // Arrange
        let harness = RelayHarness::new();
        let (_upstream, end_sender, ingest) = harness.start_ending_track_ingest();
        let ended_at = Instant::now();

        // Act
        end_sender.send(publish_done(1)).unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(60), ingest).await;

        // Assert
        assert!(ended_with_publish_done(exit.unwrap().unwrap()));
        assert_eq!(ended_at.elapsed(), PUBLISH_DONE_GRACE_PERIOD);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_stream_count_reads_streams_until_the_data_receiver_ends() {
        // Arrange
        let harness = RelayHarness::new();
        let (upstream, end_sender, mut ingest) = harness.start_ending_track_ingest();
        end_sender.send(publish_done(UNKNOWN_STREAM_COUNT)).unwrap();
        let stream = upstream.open_stream();
        stream.header(0);
        stream.object(0);
        stream.fin();
        let running = tokio::time::timeout(Duration::from_secs(1), &mut ingest).await;

        // Act
        drop(upstream);
        let exit = ingest.await.unwrap();

        // Assert
        assert!(
            running.is_err(),
            "the ingest ended while streams could still arrive"
        );
        assert!(ended_with_publish_done(exit));
        assert_eq!(harness.cached_object_ids(stream_key(0)).await.len(), 1);
    }

    #[tokio::test]
    async fn a_malformed_upstream_reports_the_malformed_track() {
        // Arrange
        let mut harness = RelayHarness::new();
        // Act
        harness
            .run_ingest(FailingUpstream(|| {
                moqt::object::MalformedTrackError::MixedForwardingPreference.into()
            }))
            .await;
        // Assert
        harness.wait_track_malformed().await;
        let event = harness.expect_session_event().await;
        assert!(matches!(event, SessionEvent::MalformedTrackDetected(_)));
    }

    #[tokio::test]
    async fn an_ended_upstream_subscription_does_not_mark_the_track_malformed() {
        // Arrange
        let harness = RelayHarness::new();
        // Act
        harness
            .run_ingest(FailingUpstream(|| {
                anyhow::anyhow!("the subscription ended")
            }))
            .await;
        // Assert
        assert!(!harness.is_track_malformed());
    }
}
