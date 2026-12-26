use moqt::{
    fetch::RangeStatus,
    object::{DataStreamResetCode, StreamReceiveError},
};
use std::{ops::Range, sync::Arc, time::Duration};

use tokio::{task::JoinHandle, time::Instant};
use tracing::{Instrument, Span};

use crate::modules::{
    data_plane::{
        cache::{
            cached_object::{CacheStamp, CachedObject},
            track_cache::TrackCache,
        },
        egress::{
            fetch_delivery::{EgressFetchRequest, FetchDeliveryTask, FetchWait},
            gap_split::ReportedGaps,
        },
    },
    domain::{location_cursor::LocationCursor, session_id::SessionId, track_key::TrackKey},
    session::{
        running_fetches::RunningFetch, session_event::SessionEvent,
        session_repository::SessionRepository,
    },
};

pub(crate) struct FetchIngestStart {
    pub(crate) track_key: TrackKey,
    pub(crate) upstream_publisher_session_id: SessionId,
    pub(crate) fetch_handle: moqt::fetch::FetchHandle,
    pub(crate) egress_start: EgressFetchRequest,
    pub(crate) fill_budget: FillBudget,
    pub(crate) running_fetch: RunningFetch,
}

enum FillOutcome {
    Finished(anyhow::Result<()>),
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FillBudget {
    requested: Option<Duration>,
    deadline: Instant,
}

impl FillBudget {
    /// The relay waits at most `relay_limit`, even for a longer FILL_TIMEOUT
    /// (§10.2.5 MAY).
    pub(crate) fn new(requested: Option<Duration>, relay_limit: Duration) -> Self {
        let wait = requested.map_or(relay_limit, |requested| requested.min(relay_limit));
        Self {
            requested,
            deadline: Instant::now() + wait,
        }
    }

    /// FILL_TIMEOUT 0: the FETCH wants only what is at hand (§10.2.5 MUST NOT
    /// wait).
    pub(crate) fn forbids_waiting(&self) -> bool {
        self.requested == Some(Duration::ZERO)
    }

    pub(crate) fn delivery_wait(&self, marks_unknown_ranges: bool) -> FetchWait {
        match self.requested {
            Some(Duration::ZERO) => FetchWait::Never,
            Some(_) => FetchWait::Until(self.deadline),
            None if marks_unknown_ranges => FetchWait::Until(self.deadline),
            None => FetchWait::Unlimited,
        }
    }

    fn fill_deadline(&self) -> Instant {
        self.deadline
    }
}

struct FillProgress {
    known: Vec<Range<LocationCursor>>,
    known_from: LocationCursor,
    next: LocationCursor,
    reported: ReportedGaps,
}

impl FillProgress {
    fn new(start: moqt::object::Location) -> Self {
        Self {
            known: Vec::new(),
            known_from: LocationCursor::At(start),
            next: LocationCursor::At(start),
            reported: Vec::new(),
        }
    }

    fn object(&mut self, at: moqt::object::Location) {
        self.next = self.next.max(LocationCursor::after(at));
    }

    /// draft-23 §11.4.2: the positions from `next` through `last` may hold
    /// objects.
    fn unknown(&mut self, last: moqt::object::Location, status: RangeStatus) {
        self.known.push(self.known_from..self.next);
        let from = self.next;
        self.next = self.next.max(LocationCursor::after(last));
        self.known_from = self.next;
        self.reported.push((from..self.next, status));
    }

    fn into_known(mut self, end: Option<LocationCursor>) -> Vec<Range<LocationCursor>> {
        self.known.push(self.known_from..end.unwrap_or(self.next));
        self.known
    }
}

pub(crate) struct FetchIngest {
    _join_handle: JoinHandle<()>,
}

impl FetchIngest {
    pub(crate) fn run(
        session_repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        start: FetchIngestStart,
    ) -> Self {
        let downstream_subscriber_session_id = start.egress_start.subscriber_session_id;
        let request_id = start.egress_start.request_id;
        let upstream_publisher_session_id = start.upstream_publisher_session_id;
        let upstream_fetch = start.fetch_handle.clone();
        let track_key = start.track_key.clone();
        let cache = start.egress_start.cache.clone();
        let running_fetch = start.running_fetch.clone();
        let join_handle = tokio::spawn(
            async move {
                let filled = match Self::run_inner(session_repo.clone(), start).await {
                    Ok(Some(egress_start)) => {
                        Self::deliver(&session_repo, egress_start, running_fetch).await
                    }
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                };
                if let Err(error) = filled {
                    tracing::error!(error = %format!("{error:#}"), "fetch ingest failed");
                    let error_code = if cache.is_malformed() {
                        session_repo.lock().await.send_event(
                            upstream_publisher_session_id,
                            SessionEvent::MalformedTrackDetected(track_key),
                        );
                        Self::cancel_upstream_fetch(
                            session_repo.clone(),
                            upstream_publisher_session_id,
                            &upstream_fetch,
                        )
                        .await;
                        DataStreamResetCode::MalformedTrack
                    } else {
                        DataStreamResetCode::InternalError
                    };
                    Self::reset_downstream_fetch(
                        session_repo,
                        downstream_subscriber_session_id,
                        request_id,
                        error_code,
                    )
                    .await;
                }
            }
            .instrument(Span::current()),
        );
        Self {
            _join_handle: join_handle,
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait(self) {
        let _ = self._join_handle.await;
    }

    async fn deliver(
        session_repo: &tokio::sync::Mutex<SessionRepository>,
        egress_start: EgressFetchRequest,
        running_fetch: RunningFetch,
    ) -> anyhow::Result<()> {
        let publisher = session_repo
            .lock()
            .await
            .publisher(egress_start.subscriber_session_id)
            .ok_or_else(|| anyhow::anyhow!("downstream subscriber session not found"))?;
        let _delivery = FetchDeliveryTask::run(publisher, egress_start, running_fetch);
        Ok(())
    }

    fn record_known_ranges(
        cache: &TrackCache,
        progress: FillProgress,
        start_eviction_generation: u64,
        end: Option<LocationCursor>,
    ) -> bool {
        if cache.eviction_generation() != start_eviction_generation {
            return false;
        }
        for known in progress.into_known(end) {
            cache.insert_known_until(known.start, known.end);
        }
        true
    }

    async fn run_inner(
        session_repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        start: FetchIngestStart,
    ) -> anyhow::Result<Option<EgressFetchRequest>> {
        let cache = start.egress_start.cache.clone();
        let start_eviction_generation = cache.eviction_generation();
        let mut progress = FillProgress::new(start.egress_start.start_location);
        let cancellation = start.running_fetch.cancellation();
        let filled = tokio::select! {
            biased;
            _ = cancellation.cancelled() => FillOutcome::Cancelled,
            filled = tokio::time::timeout_at(
                start.fill_budget.fill_deadline(),
                Self::ingest_fetch_stream(session_repo.clone(), &start, &cache, &mut progress),
            ) => match filled {
                Ok(result) => FillOutcome::Finished(result),
                Err(_) => FillOutcome::TimedOut,
            },
        };
        let end = match filled {
            FillOutcome::Finished(result) => {
                result?;
                // draft-14 §9.17: End Of Track says the track has no object
                // past the End Location.
                Some(if start.fetch_handle.end_of_track {
                    LocationCursor::PastLast
                } else {
                    LocationCursor::fetch_end(start.egress_start.end_location)
                })
            }
            FillOutcome::TimedOut => {
                tracing::info!(
                    request_id = start.egress_start.request_id,
                    "fill timeout ran out; serving the fetch with what arrived"
                );
                Self::cancel_upstream_fetch(
                    session_repo.clone(),
                    start.upstream_publisher_session_id,
                    &start.fetch_handle,
                )
                .await;
                None
            }
            FillOutcome::Cancelled => {
                tracing::debug!(
                    request_id = start.egress_start.request_id,
                    "fetch cancelled while filling; keeping what arrived"
                );
                Self::cancel_upstream_fetch(
                    session_repo.clone(),
                    start.upstream_publisher_session_id,
                    &start.fetch_handle,
                )
                .await;
                if !Self::record_known_ranges(&cache, progress, start_eviction_generation, None) {
                    tracing::warn!(
                        request_id = start.egress_start.request_id,
                        "cancelled fetch fill crossed cache eviction; not marking the arrived ranges known"
                    );
                }
                return Ok(None);
            }
        };
        let mut egress_start = start.egress_start;
        if end.is_none() {
            egress_start.wait = FetchWait::Never;
        } else if !progress.reported.is_empty() {
            egress_start.wait = FetchWait::UpstreamEnded;
        }
        egress_start.upstream_gaps = std::mem::take(&mut progress.reported);
        if !Self::record_known_ranges(&cache, progress, start_eviction_generation, end) {
            tracing::warn!(
                request_id = egress_start.request_id,
                "fetch fill crossed cache eviction; resetting downstream fetch"
            );
            anyhow::bail!("fetch fill crossed cache eviction");
        }
        Ok(Some(egress_start))
    }

    async fn ingest_fetch_stream(
        session_repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        start: &FetchIngestStart,
        cache: &TrackCache,
        progress: &mut FillProgress,
    ) -> anyhow::Result<()> {
        let (mut subscriber, persist) = {
            let session_repo = session_repo.lock().await;
            let subscriber = session_repo
                .subscriber(start.upstream_publisher_session_id)
                .ok_or_else(|| anyhow::anyhow!("upstream publisher session not found"))?;
            (
                subscriber,
                session_repo.is_client_session(start.upstream_publisher_session_id),
            )
        };
        let mut receiver = subscriber
            .create_fetch_receiver(&start.fetch_handle)
            .await?;
        cache.fetched_track_properties(start.fetch_handle.track_properties.clone());
        let stamp = CacheStamp {
            max_cache_duration: start
                .fetch_handle
                .track_properties
                .max_cache_duration()
                .map(Duration::from_millis),
            persist,
            status_may_change: !receiver.compares_duplicate_status(),
        };

        loop {
            let received = tokio::select! {
                received = receiver.receive() => received.inspect_err(|error| {
                    if matches!(error, StreamReceiveError::MalformedTrack(_)) {
                        cache.mark_malformed();
                    }
                })?,
                _ = cache.malformed_track_detected() => {
                    anyhow::bail!("malformed track detected while awaiting fetch data");
                }
            };
            match received {
                moqt::fetch::Fetch::Object(object) => {
                    progress.object(object.location);
                    let mut object = stamp.apply(CachedObject::from_object(object));
                    object.forwarding_inferred = !receiver.carries_forwarding_preference();
                    Self::append_fetch_object(cache, object)?;
                }
                moqt::fetch::Fetch::UnknownRange { last, status } => progress.unknown(last, status),
                moqt::fetch::Fetch::End => return Ok(()),
            }
        }
    }

    fn append_fetch_object(cache: &TrackCache, object: CachedObject) -> anyhow::Result<()> {
        let (group_id, object_id) = (
            object.object.location.group_id,
            object.object.location.object_id,
        );
        cache.insert(object).map_err(|_| {
            anyhow::anyhow!(
                "malformed track detected during fetch fill (group {group_id}, object {object_id})"
            )
        })
    }

    pub(crate) async fn cancel_upstream_fetch(
        session_repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        upstream_publisher_session_id: SessionId,
        upstream_fetch: &moqt::fetch::FetchHandle,
    ) {
        let upstream_request_id = upstream_fetch.request_id;
        let subscriber = {
            let session_repo = session_repo.lock().await;
            session_repo.subscriber(upstream_publisher_session_id)
        };
        let Some(subscriber) = subscriber else {
            return;
        };
        if let Err(error) = subscriber.send_fetch_cancel(upstream_fetch).await {
            tracing::warn!(
                error = %format!("{error:#}"),
                upstream_request_id,
                "failed to send upstream FETCH_CANCEL"
            );
        } else {
            tracing::debug!(upstream_request_id, "sent upstream FETCH_CANCEL");
        }
    }

    async fn reset_downstream_fetch(
        session_repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        downstream_subscriber_session_id: SessionId,
        request_id: u64,
        error_code: DataStreamResetCode,
    ) {
        let publisher = {
            let session_repo = session_repo.lock().await;
            session_repo.publisher(downstream_subscriber_session_id)
        };
        let Some(publisher) = publisher else {
            return;
        };
        // FETCH_OK has already been sent. FIN would assert that every available object
        // was delivered, so failure after FETCH_OK must be signaled with RESET_STREAM.
        match publisher.new_fetch_sender(request_id).await {
            Ok(sender) => {
                if let Err(error) = sender.reset(error_code).await {
                    tracing::error!(error = %format!("{error:#}"), "failed to reset downstream fetch stream");
                }
            }
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "failed to create downstream fetch stream")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::config::DEFAULT_FETCH_FILL_TIMEOUT;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        data_plane::{
            cache::{
                subgroup_key::SubgroupKey,
                track_cache::{FetchContext, FetchRangeResolution},
            },
            egress::fetch_delivery::deliver_fetch,
        },
        session::{running_fetches::RunningFetches, session_event::SessionEvent},
        test_support::{
            mock_session::{
                FetchAnswer, RecordedControlMessages, recorded_session_answering_fetch,
                session_repository_with_session,
                session_repository_with_upstream_session_and_mailbox,
            },
            relay_harness::{
                EgressRunnerHandle, FetchSent, MockFetchSender, RelayHarness, Sent,
                UnknownRangeDraft,
                fixtures::{
                    cached_object::{
                        datagram_object, status_object, stream_object, stream_object_in_subgroup,
                        stream_object_with_payload,
                    },
                    location, planned_steps,
                    subscription::unknown_track_properties,
                },
            },
        },
    };
    use bytes::Bytes;
    use moqt::object::{MalformedTrackError, ObjectStatus};

    fn fill(cache: &TrackCache, object: CachedObject) -> anyhow::Result<()> {
        FetchIngest::append_fetch_object(cache, object)
    }

    fn registered_fetch(request_id: u64) -> RunningFetch {
        Arc::new(RunningFetches::default()).register(request_id)
    }

    #[tokio::test]
    async fn malformed_track_cancels_upstream_fetch_while_awaiting_data() {
        // Arrange: the track is latched malformed by conflicting duplicate objects.
        const UPSTREAM_SESSION: SessionId = 1;
        const UNREGISTERED_SESSION: SessionId = 2;
        const UPSTREAM_FETCH_REQUEST_ID: u64 = 7;
        let (session_repo, recorded, mut publisher_mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(UPSTREAM_SESSION);

        let cache = Arc::new(TrackCache::new());
        fill(
            &cache,
            stream_object_with_payload(0, 0, Bytes::from_static(b"a")),
        )
        .unwrap();
        let _ = fill(
            &cache,
            stream_object_with_payload(0, 0, Bytes::from_static(b"b")),
        );
        assert!(cache.is_malformed());

        let start = FetchIngestStart {
            track_key: TrackKey::new(ns("ns"), "track"),
            upstream_publisher_session_id: UPSTREAM_SESSION,
            fetch_handle: moqt::fetch::FetchHandle {
                request_id: UPSTREAM_FETCH_REQUEST_ID,
                group_order: moqt::object::GroupOrder::Ascending,
                end_of_track: false,
                end_location: location(0, 1),
                track_properties: moqt::TrackProperties::default(),
                largest_object: None,
                remainder: None,
            },
            egress_start: EgressFetchRequest {
                subscriber_session_id: UNREGISTERED_SESSION,
                request_id: 3,
                cache: cache.clone(),
                start_location: location(0, 0),
                end_location: location(0, 1),
                group_order: moqt::object::GroupOrder::Ascending,
                wait: FetchWait::Unlimited,
                upstream_gaps: Vec::new(),
                range_filters: Default::default(),
            },
            fill_budget: FillBudget::new(None, DEFAULT_FETCH_FILL_TIMEOUT),
            running_fetch: registered_fetch(3),
        };

        // Act: the receiver pends forever, so only the malformed latch can
        // make the ingest bail.
        let _ingest = FetchIngest::run(session_repo, start);

        // Assert
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if !recorded
                .fetch_cancelled_request_ids
                .lock()
                .unwrap()
                .is_empty()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "upstream FETCH_CANCEL was never sent"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            *recorded.fetch_cancelled_request_ids.lock().unwrap(),
            vec![UPSTREAM_FETCH_REQUEST_ID]
        );
        // Assert: the detection reaches the publisher session for upstream subscription teardown.
        let event = publisher_mailbox_receiver
            .try_recv()
            .expect("malformed detection should be reported to the publisher session");
        assert!(matches!(
            event,
            SessionEvent::MalformedTrackDetected(track_key) if track_key == TrackKey::new(ns("ns"), "track")
        ));
    }

    #[tokio::test]
    async fn fetch_status_object_does_not_close_subgroup() {
        // Arrange: a FETCH response can contain EndOfGroup status, but that
        // must not close the shared live GroupCache.
        let cache = Arc::new(TrackCache::new());
        fill(&cache, status_object(0, 0, ObjectStatus::EndOfGroup)).unwrap();
        fill(&cache, status_object(1, 0, ObjectStatus::Normal)).unwrap();

        // Act
        let resolution =
            cache.resolve_fetch_range(location(0, 0), location(1, 1), FetchContext::default());

        // Assert: only a completed FETCH known range may cover this historical gap.
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    #[tokio::test]
    async fn conflicting_fetch_object_fails_the_fill_and_latches_the_track() {
        // Arrange: a fill stored the object once
        let cache = Arc::new(TrackCache::new());
        fill(
            &cache,
            stream_object_with_payload(0, 0, Bytes::from_static(b"a")),
        )
        .unwrap();

        // Act: a second fill delivers the same object with another payload
        let result = fill(
            &cache,
            stream_object_with_payload(0, 0, Bytes::from_static(b"b")),
        );

        // Assert: the fill fails and the track is quarantined
        assert!(result.is_err());
        assert!(cache.is_malformed());
    }

    const UPSTREAM_SESSION: SessionId = 1;

    struct Ingested {
        cache: Arc<TrackCache>,
        result: anyhow::Result<Option<EgressFetchRequest>>,
        recorded: RecordedControlMessages,
    }

    impl Ingested {
        fn handed_over(&mut self) -> Option<EgressFetchRequest> {
            std::mem::replace(&mut self.result, Err(anyhow::anyhow!("taken")))
                .ok()
                .flatten()
        }

        fn served(&self) -> Vec<Result<(u64, u64), (u64, u64)>> {
            planned_steps(self.cache.plan_fetch(
                location(0, 0),
                location(0, 3),
                moqt::object::GroupOrder::Ascending,
            ))
        }
    }

    async fn ingest(response: Vec<moqt::fetch::Fetch>, fill_budget: FillBudget) -> Ingested {
        ingest_into(
            Arc::new(TrackCache::new()),
            FetchAnswer::Respond(response),
            fill_budget,
            moqt::TrackProperties::default(),
            false,
        )
        .await
    }

    async fn ingest_into(
        cache: Arc<TrackCache>,
        answer: FetchAnswer,
        fill_budget: FillBudget,
        track_properties: moqt::TrackProperties,
        end_of_track: bool,
    ) -> Ingested {
        let (session, recorded) = recorded_session_answering_fetch(answer);
        let session_repo = session_repository_with_session(
            UPSTREAM_SESSION,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let start = FetchIngestStart {
            track_key: TrackKey::new(ns("ns"), "track"),
            upstream_publisher_session_id: UPSTREAM_SESSION,
            fetch_handle: moqt::fetch::FetchHandle {
                request_id: 7,
                group_order: moqt::object::GroupOrder::Ascending,
                end_of_track,
                end_location: location(0, 3),
                track_properties,
                largest_object: None,
                remainder: None,
            },
            egress_start: EgressFetchRequest {
                subscriber_session_id: 2,
                request_id: 3,
                cache: cache.clone(),
                start_location: location(0, 0),
                end_location: location(0, 3),
                group_order: moqt::object::GroupOrder::Ascending,
                wait: FetchWait::Unlimited,
                upstream_gaps: Vec::new(),
                range_filters: Default::default(),
            },
            fill_budget,
            running_fetch: registered_fetch(3),
        };
        let result = FetchIngest::run_inner(session_repo, start).await;
        Ingested {
            cache,
            result,
            recorded,
        }
    }

    fn fetched(object_id: u64) -> moqt::fetch::Fetch {
        moqt::fetch::Fetch::Object(stream_object(0, object_id).object)
    }

    fn unlimited() -> FillBudget {
        FillBudget::new(None, DEFAULT_FETCH_FILL_TIMEOUT)
    }

    #[tokio::test]
    async fn an_upstream_fetch_ok_replaces_the_cached_track_properties() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        cache.fetched_track_properties(unknown_track_properties(1));

        // Act
        let _ = ingest_into(
            cache.clone(),
            FetchAnswer::Respond(vec![moqt::fetch::Fetch::End]),
            unlimited(),
            unknown_track_properties(2),
            false,
        )
        .await;

        // Assert: draft-18 §2.5, the most recent set replaces the cached one
        assert_eq!(cache.track_properties(), unknown_track_properties(2));
    }

    #[tokio::test]
    async fn an_upstream_fetch_ok_does_not_replace_the_set_of_a_live_publisher() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        cache.publisher_started(UPSTREAM_SESSION, unknown_track_properties(1));

        // Act
        let _ = ingest_into(
            cache.clone(),
            FetchAnswer::Respond(vec![moqt::fetch::Fetch::End]),
            unlimited(),
            unknown_track_properties(2),
            false,
        )
        .await;

        // Assert: SUBSCRIBE_OK carries the live publisher's set, and so does
        // a FETCH served from the cache
        assert_eq!(cache.track_properties(), unknown_track_properties(1));
    }

    #[tokio::test]
    async fn an_upstream_end_of_track_leaves_nothing_to_ask_past_it() {
        // Act
        let ingested = ingest_into(
            Arc::new(TrackCache::new()),
            FetchAnswer::Respond(vec![fetched(0), fetched(2), moqt::fetch::Fetch::End]),
            unlimited(),
            moqt::TrackProperties::default(),
            true,
        )
        .await;

        // Assert: draft-14 §9.17
        assert_eq!(
            ingested.cache.resolve_fetch_range(
                location(0, 0),
                location(5, 0),
                FetchContext {
                    may_be_behind: true,
                    ..FetchContext::default()
                }
            ),
            FetchRangeResolution::Serve {
                end_location: location(0, 3)
            }
        );
    }

    #[tokio::test]
    async fn a_complete_upstream_response_covers_its_range() {
        // Act
        let mut ingested = ingest(
            vec![fetched(0), fetched(2), moqt::fetch::Fetch::End],
            unlimited(),
        )
        .await;

        // Assert: the gap at {0,1} is known not to exist
        assert!(
            ingested.result.is_ok(),
            "{:?}",
            ingested.result.as_ref().err()
        );
        assert_eq!(
            ingested.cache.resolve_fetch_range(
                location(0, 0),
                location(0, 3),
                FetchContext::default()
            ),
            FetchRangeResolution::Serve {
                end_location: location(0, 3)
            }
        );
        assert!(
            ingested
                .handed_over()
                .is_some_and(|request| request.wait == FetchWait::Unlimited)
        );
    }

    #[tokio::test]
    async fn an_unknown_range_in_the_upstream_response_is_served_with_the_known_objects() {
        // Act
        let mut ingested = ingest(
            vec![
                fetched(0),
                moqt::fetch::Fetch::UnknownRange {
                    last: location(0, 1),
                    status: RangeStatus::Unknown,
                },
                fetched(2),
                moqt::fetch::Fetch::End,
            ],
            unlimited(),
        )
        .await;

        // Assert: draft-18 §10.12; a later FETCH of the range goes upstream
        // again, as the cache does not cover it
        assert!(
            ingested.result.is_ok(),
            "{:?}",
            ingested.result.as_ref().err()
        );
        assert_eq!(
            ingested.cache.resolve_fetch_range(
                location(0, 0),
                location(0, 3),
                FetchContext::default()
            ),
            FetchRangeResolution::NotCovered
        );
        assert!(
            ingested
                .handed_over()
                .is_some_and(|request| request.wait == FetchWait::UpstreamEnded)
        );
        assert_eq!(ingested.served(), vec![Ok((0, 0)), Err((0, 1)), Ok((0, 2))]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_gap_the_upstream_reported_keeps_its_status_when_the_fill_timeout_runs_out() {
        // Arrange: the upstream reports {0, 0} gone and {0, 1} timed out, then
        // stalls before {0, 2}
        let range = |object_id, status| moqt::fetch::Fetch::UnknownRange {
            last: location(0, object_id),
            status,
        };
        let mut ingested = ingest(
            vec![range(0, RangeStatus::Gone), range(1, RangeStatus::Unknown)],
            FillBudget::new(Some(Duration::from_millis(50)), DEFAULT_FETCH_FILL_TIMEOUT),
        )
        .await;
        let request = ingested.handed_over().expect("a delivery");
        let (sender, mut sent) = MockFetchSender::new(UnknownRangeDraft::AnyRange);

        // Act
        deliver_fetch(&request, &sender, &CancellationToken::new()).await;

        // Assert: draft-23 §3.2.3
        let mut statuses = Vec::new();
        while let Ok(FetchSent::UnknownRange(last, status)) = sent.try_recv() {
            statuses.push((last.object_id, status));
        }
        assert_eq!(
            statuses,
            vec![
                (0, RangeStatus::Gone),
                (1, RangeStatus::Unknown),
                (2, RangeStatus::TimedOut)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_fetch_fill_keeps_arrived_objects_without_marking_the_rest_known() {
        // Arrange: object {0,0} arrives, then the upstream stalls
        let (session, recorded) =
            recorded_session_answering_fetch(FetchAnswer::Respond(vec![fetched(0)]));
        let session_repo = session_repository_with_session(
            UPSTREAM_SESSION,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let cache = Arc::new(TrackCache::new());
        let running_fetches = Arc::new(RunningFetches::default());
        let start = FetchIngestStart {
            track_key: TrackKey::new(ns("ns"), "track"),
            upstream_publisher_session_id: UPSTREAM_SESSION,
            fetch_handle: moqt::fetch::FetchHandle {
                request_id: 7,
                group_order: moqt::object::GroupOrder::Ascending,
                end_of_track: false,
                end_location: location(0, 3),
                largest_object: None,
                track_properties: moqt::TrackProperties::default(),
                remainder: None,
            },
            egress_start: EgressFetchRequest {
                subscriber_session_id: 2,
                request_id: 3,
                cache: cache.clone(),
                start_location: location(0, 0),
                end_location: location(0, 3),
                group_order: moqt::object::GroupOrder::Ascending,
                wait: FetchWait::Unlimited,
                range_filters: Default::default(),
                upstream_gaps: Vec::new(),
            },
            fill_budget: unlimited(),
            running_fetch: running_fetches.register(3),
        };

        // Act
        let task = tokio::spawn(FetchIngest::run_inner(session_repo, start));
        while cache.occupancy().objects == 0 {
            tokio::task::yield_now().await;
        }
        assert!(running_fetches.cancel(3));
        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert!(result.unwrap().is_none());
        assert_eq!(
            *recorded.fetch_cancelled_request_ids.lock().unwrap(),
            vec![7]
        );
        assert_eq!(
            planned_steps(cache.plan_fetch(
                location(0, 0),
                location(0, 3),
                moqt::object::GroupOrder::Ascending,
            )),
            vec![Ok((0, 0)), Err((0, 2))]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_fetch_ingest_starts_no_delivery() {
        use crate::modules::test_support::mock_session::{
            MockUpstreamSession, session_repository_with_sessions,
        };
        // Arrange: object {0,0} arrives, then the upstream stalls
        const SUBSCRIBER: SessionId = 2;
        let (publisher, recorded) =
            recorded_session_answering_fetch(FetchAnswer::Respond(vec![fetched(0)]));
        let subscriber_recorded = RecordedControlMessages::default();
        let session_repo = session_repository_with_sessions(
            vec![
                (UPSTREAM_SESSION, publisher),
                (
                    SUBSCRIBER,
                    Box::new(MockUpstreamSession::new(subscriber_recorded.clone())),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let cache = Arc::new(TrackCache::new());
        let running_fetches = Arc::new(RunningFetches::default());
        let start = FetchIngestStart {
            track_key: TrackKey::new(ns("ns"), "track"),
            upstream_publisher_session_id: UPSTREAM_SESSION,
            fetch_handle: moqt::fetch::FetchHandle {
                request_id: 7,
                group_order: moqt::object::GroupOrder::Ascending,
                end_of_track: false,
                end_location: location(0, 3),
                largest_object: None,
                track_properties: moqt::TrackProperties::default(),
                remainder: None,
            },
            egress_start: EgressFetchRequest {
                subscriber_session_id: SUBSCRIBER,
                request_id: 3,
                cache: cache.clone(),
                start_location: location(0, 0),
                end_location: location(0, 3),
                group_order: moqt::object::GroupOrder::Ascending,
                wait: FetchWait::Unlimited,
                range_filters: Default::default(),
                upstream_gaps: Vec::new(),
            },
            fill_budget: unlimited(),
            running_fetch: running_fetches.register(3),
        };

        // Act
        let ingest = FetchIngest::run(session_repo, start);
        while cache.occupancy().objects == 0 {
            tokio::task::yield_now().await;
        }
        assert!(running_fetches.cancel(3));
        tokio::time::timeout(Duration::from_secs(1), ingest.wait())
            .await
            .unwrap();

        // Assert
        assert!(subscriber_recorded.fetch_senders_opened().is_empty());
        assert_eq!(
            *recorded.fetch_cancelled_request_ids.lock().unwrap(),
            vec![7]
        );
        assert_eq!(cache.occupancy().objects, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fill_timeout_that_runs_out_serves_what_arrived_and_cancels_the_upstream_fetch() {
        // Act: object {0,0} arrives, then the upstream stalls
        let mut ingested = ingest(
            vec![fetched(0)],
            FillBudget::new(Some(Duration::from_millis(50)), DEFAULT_FETCH_FILL_TIMEOUT),
        )
        .await;

        // Assert: draft-23 §9.19.5, the plan leaves the rest as a gap; as it ends
        // in group 0 of the last object, a draft-18 sender resets there (§10.12)
        assert!(
            ingested.result.is_ok(),
            "{:?}",
            ingested.result.as_ref().err()
        );
        assert!(
            ingested
                .handed_over()
                .is_some_and(|request| request.wait == FetchWait::Never)
        );
        assert_eq!(ingested.served(), vec![Ok((0, 0)), Err((0, 2))]);
        assert_eq!(
            *ingested
                .recorded
                .fetch_cancelled_request_ids
                .lock()
                .unwrap(),
            vec![7]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_fill_without_fill_timeout_serves_what_arrived_when_the_relay_limit_runs_out() {
        // Act: object {0,0} arrives, then the upstream stalls past the relay limit
        let mut ingested = ingest(
            vec![fetched(0)],
            FillBudget::new(None, Duration::from_millis(50)),
        )
        .await;

        // Assert: draft-18 §10.2.5, without a Fill Timeout the relay waits its
        // own duration before reporting the rest as unknown, which the sender
        // turns into a reset here (§10.12)
        assert!(
            ingested.result.is_ok(),
            "{:?}",
            ingested.result.as_ref().err()
        );
        assert!(
            ingested
                .handed_over()
                .is_some_and(|request| request.wait == FetchWait::Never)
        );
        assert_eq!(ingested.served(), vec![Ok((0, 0)), Err((0, 2))]);
        assert_eq!(
            *ingested
                .recorded
                .fetch_cancelled_request_ids
                .lock()
                .unwrap(),
            vec![7]
        );
    }

    #[test]
    fn a_fill_timeout_above_the_relay_limit_is_cut_to_it() {
        // Arrange
        let now = Instant::now();

        // Act
        let budget = FillBudget::new(Some(Duration::from_secs(600)), Duration::from_secs(20));

        // Assert: draft-18 §10.2.5 MAY use a shorter timeout
        assert!(budget.fill_deadline() <= now + Duration::from_secs(21));
        assert!(!budget.forbids_waiting());
        assert!(FillBudget::new(Some(Duration::ZERO), Duration::from_secs(20)).forbids_waiting());
    }

    async fn fill_over_a_datagram(
        respond: fn(Vec<moqt::fetch::Fetch>) -> FetchAnswer,
    ) -> Arc<TrackCache> {
        let cache = Arc::new(TrackCache::new());
        let _ = cache
            .open_subgroup(SubgroupKey::Datagram { group_id: 0 })
            .insert(datagram_object(0, 1));
        let copy = moqt::fetch::Fetch::Object(stream_object_in_subgroup(0, 1, 1).object);
        let _ = ingest_into(
            cache.clone(),
            respond(vec![copy, moqt::fetch::Fetch::End]),
            unlimited(),
            moqt::TrackProperties::default(),
            false,
        )
        .await;
        cache
    }

    #[tokio::test]
    async fn a_draft14_copy_of_a_datagram_in_the_subgroup_of_its_object_id_matches_it() {
        // Act
        let cache = fill_over_a_datagram(FetchAnswer::Respond).await;
        // Assert
        assert!(!cache.is_malformed());
    }

    #[tokio::test]
    async fn a_draft18_copy_of_a_datagram_in_a_subgroup_latches_the_track() {
        // Act
        let cache = fill_over_a_datagram(FetchAnswer::RespondWithPreference).await;
        // Assert
        assert!(cache.is_malformed());
    }

    fn holds_datagram_0(harness: &RelayHarness) -> bool {
        let cached = harness.cache().cached_payloads();
        cached.iter().any(|(at, _)| *at == location(0, 0))
    }

    async fn fill_with_copy_of_datagram_0(harness: &RelayHarness, answer: FetchAnswer) {
        let ingested = ingest_into(
            harness.cache().clone(),
            answer,
            unlimited(),
            moqt::TrackProperties::default(),
            false,
        )
        .await;
        ingested.result.unwrap();
        assert!(holds_datagram_0(harness));
    }

    /// A draft-14 copy is in the subgroup of its Object ID (§10.4.4); a
    /// draft-18 copy is marked a datagram (§11.4.4).
    fn copies_of_datagram_0() -> [FetchAnswer; 2] {
        let response = |copy: CachedObject| {
            vec![
                moqt::fetch::Fetch::Object(copy.object),
                moqt::fetch::Fetch::End,
            ]
        };
        [
            FetchAnswer::Respond(response(stream_object(0, 0))),
            FetchAnswer::RespondWithPreference(response(datagram_object(0, 0))),
        ]
    }

    async fn sent_datagram(egress: &mut EgressRunnerHandle) -> moqt::object::Location {
        match egress.expect_sent().await {
            Sent::Datagram(object) => object.location,
            other => panic!("expected a datagram, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_datagram_fetched_again_after_eviction_is_not_sent_to_live_subscribers_again() {
        for answer in copies_of_datagram_0() {
            // Arrange: the subscriber has datagram 0, which the relay evicted while the group is open
            let harness = RelayHarness::new();
            let mut egress = harness.start_draft18_egress().await;
            let upstream = harness.start_draft18_track_ingest();
            for object_id in [0, 1] {
                upstream.datagram(datagram_object(0, object_id).object);
                assert_eq!(sent_datagram(&mut egress).await, location(0, object_id));
            }
            harness.cache().evict_oldest_payload_for_memory_cap();
            assert!(!holds_datagram_0(&harness));

            // Act
            fill_with_copy_of_datagram_0(&harness, answer).await;
            upstream.datagram(datagram_object(0, 2).object);

            // Assert
            assert_eq!(sent_datagram(&mut egress).await, location(0, 2));
        }
    }

    #[tokio::test]
    async fn a_live_datagram_is_sent_once_when_a_fetched_copy_came_first() {
        for answer in copies_of_datagram_0() {
            // Arrange
            let harness = RelayHarness::new();
            let mut egress = harness.start_draft18_egress().await;
            fill_with_copy_of_datagram_0(&harness, answer).await;

            // Act
            let upstream = harness.start_draft18_track_ingest();
            for object_id in [0, 0, 1] {
                upstream.datagram(datagram_object(0, object_id).object);
            }

            // Assert
            assert_eq!(sent_datagram(&mut egress).await, location(0, 0));
            assert_eq!(sent_datagram(&mut egress).await, location(0, 1));
        }
    }

    async fn fill_with_a_status_only_duplicate(
        respond: fn(Vec<moqt::fetch::Fetch>) -> FetchAnswer,
    ) -> Arc<TrackCache> {
        let copy = |status| moqt::fetch::Fetch::Object(status_object(0, 0, status).object);
        let ingested = ingest_into(
            Arc::new(TrackCache::new()),
            respond(vec![
                copy(ObjectStatus::Normal),
                copy(ObjectStatus::EndOfGroup),
                moqt::fetch::Fetch::End,
            ]),
            unlimited(),
            moqt::TrackProperties::default(),
            false,
        )
        .await;
        ingested.cache
    }

    #[tokio::test]
    async fn a_draft14_fetch_copy_that_changes_only_its_status_latches_the_track() {
        // Act
        let cache = fill_with_a_status_only_duplicate(FetchAnswer::Respond).await;
        // Assert: draft-14 §8.1, a move between Normal and End of Group is malformed
        assert!(cache.is_malformed());
    }

    #[tokio::test]
    async fn a_draft18_fetch_copy_that_changes_only_its_status_does_not_latch_the_track() {
        // Act
        let cache = fill_with_a_status_only_duplicate(FetchAnswer::RespondWithPreference).await;
        // Assert: draft-18 §9.1 compares only the forwarding preference,
        // subgroup, priority and payload
        assert!(!cache.is_malformed());
        assert_eq!(cache.occupancy().objects, 1);
    }

    #[tokio::test]
    async fn a_malformed_upstream_response_latches_the_track() {
        // Act
        let mut ingested = ingest_into(
            Arc::new(TrackCache::new()),
            FetchAnswer::Malformed(MalformedTrackError::ConflictingDuplicate {
                location: location(0, 0),
            }),
            unlimited(),
            moqt::TrackProperties::default(),
            false,
        )
        .await;

        // Assert: the fill fails as for a malformed track, so the upstream FETCH is cancelled
        assert!(ingested.result.is_err());
        assert!(ingested.cache.is_malformed());
        assert!(ingested.handed_over().is_none());
    }

    #[tokio::test]
    async fn an_upstream_fetch_object_with_malformed_immutable_properties_latches_the_track() {
        // Act: moqt withholds the object and reports why
        let mut ingested = ingest_into(
            Arc::new(TrackCache::new()),
            FetchAnswer::Malformed(MalformedTrackError::MalformedImmutableProperties {
                location: location(0, 0),
            }),
            unlimited(),
            moqt::TrackProperties::default(),
            false,
        )
        .await;

        // Assert: draft-14 §11.2 / draft-18 §12.7 make the track malformed, so
        // the fill fails and nothing reaches the cache
        assert!(ingested.result.is_err());
        assert!(ingested.cache.is_malformed());
        assert_eq!(ingested.cache.occupancy().objects, 0);
        assert!(ingested.handed_over().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_relay_limit_of_an_upstream_fill_counts_from_the_fetch_arrival() {
        // Arrange
        let arrival = Instant::now();
        let budget = FillBudget::new(None, Duration::from_secs(20));
        tokio::time::advance(Duration::from_secs(5)).await;

        // Act: the upstream FETCH_OK arrives and the fill starts
        let deadline = budget.fill_deadline();

        // Assert: the same limit a cache-served FETCH waits for (delivery_wait)
        assert_eq!(deadline, arrival + Duration::from_secs(20));
        assert_eq!(budget.delivery_wait(true), FetchWait::Until(deadline));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cache_served_fetch_waits_as_its_fill_timeout_and_draft_allow() {
        // Arrange
        let arrival = Instant::now();
        let relay_limit = Duration::from_secs(20);

        // Act
        let zero = FillBudget::new(Some(Duration::ZERO), relay_limit).delivery_wait(true);
        let bounded =
            FillBudget::new(Some(Duration::from_millis(500)), relay_limit).delivery_wait(false);
        let draft18 = FillBudget::new(None, relay_limit).delivery_wait(true);
        let draft14 = FillBudget::new(None, relay_limit).delivery_wait(false);

        // Assert: draft-18 §10.2.5; draft-14 §9.16 cannot report objects
        // unknown, so its delivery waits for them
        assert_eq!(zero, FetchWait::Never);
        assert_eq!(
            bounded,
            FetchWait::Until(arrival + Duration::from_millis(500))
        );
        assert_eq!(draft18, FetchWait::Until(arrival + relay_limit));
        assert_eq!(draft14, FetchWait::Unlimited);
    }

    #[tokio::test]
    async fn partial_fetch_ingest_does_not_register_coverage() {
        // Arrange: a FETCH fill wrote an object but has not reached Fetch::End.
        let cache = Arc::new(TrackCache::new());
        fill(&cache, stream_object(0, 0)).unwrap();

        // Act
        let resolution =
            cache.resolve_fetch_range(location(0, 0), location(0, 1), FetchContext::default());

        // Assert: only Fetch::End may register the filled range as known.
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    mod properties {
        use std::collections::{BTreeMap, BTreeSet};

        use moqt::object::Location;
        use proptest::{collection::btree_map, option, prelude::*};

        use super::*;
        use crate::modules::test_support::location_strategies::{Groups, groups};

        const GROUPS: u64 = 4;

        type Case = (
            Groups,
            Location,
            BTreeMap<Location, bool>,
            Option<LocationCursor>,
        );

        fn case() -> impl Strategy<Value = Case> {
            groups(GROUPS).prop_flat_map(|groups| {
                (
                    Just(groups),
                    groups.stand_in(),
                    btree_map(groups.object_location(), any::<bool>(), 0..10),
                    option::of(groups.bound()),
                )
            })
        }

        proptest! {
            #[test]
            fn the_known_ranges_are_the_range_less_its_unknown_stretches(
                (groups, start, steps, end) in case(),
            ) {
                // Arrange
                let steps: BTreeMap<Location, bool> =
                    steps.into_iter().filter(|(at, _)| start <= *at).collect();
                let last_step = steps.keys().next_back().copied();
                let end = end.filter(|end| {
                    LocationCursor::At(start) <= *end
                        && last_step.is_none_or(|last| LocationCursor::At(last) < *end)
                });
                let mut progress = FillProgress::new(start);
                let mut unknown = BTreeSet::new();
                let mut previous = None;
                for (&at, &is_unknown) in &steps {
                    if is_unknown {
                        progress.unknown(at, RangeStatus::Unknown);
                        unknown.extend(groups.positions().into_iter().filter(|p| {
                            previous.is_none_or(|previous| previous < *p) && *p <= at
                        }));
                    } else {
                        progress.object(at);
                    }
                    previous = Some(at);
                }
                let expected: BTreeSet<Location> = groups
                    .positions()
                    .into_iter()
                    .filter(|p| start <= *p && !unknown.contains(p))
                    .filter(|p| match end {
                        Some(end) => LocationCursor::At(*p) < end,
                        None => last_step.is_some_and(|last| *p <= last),
                    })
                    .collect();

                // Act
                let known = progress.into_known(end);

                // Assert
                let known: BTreeSet<Location> = groups
                    .positions()
                    .into_iter()
                    .filter(|p| known.iter().any(|range| range.contains(&LocationCursor::At(*p))))
                    .collect();
                prop_assert_eq!(known, expected);
            }
        }
    }
}
