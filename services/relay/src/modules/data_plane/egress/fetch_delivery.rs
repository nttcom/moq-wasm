use std::{ops::Range, sync::Arc};

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::modules::{
    data_plane::{
        cache::{
            cached_object::CachedObject,
            track_cache::{FetchCursor, FetchInterrupted, PlannedFetch, TrackCache},
        },
        egress::gap_split::{ReportedGaps, split_gap},
    },
    domain::{location_cursor::LocationCursor, session_id::SessionId},
    session::{
        data_sender::fetch_sender::FetchSender, publisher::Publisher, running_fetches::RunningFetch,
    },
};
use moqt::{
    fetch::{RangeStatus, UnknownRange, can_mark_unknown_range},
    object::{DataStreamResetCode, UnencodableObject},
};

pub(crate) struct EgressFetchRequest {
    pub(crate) subscriber_session_id: SessionId,
    pub(crate) request_id: u64,
    pub(crate) cache: Arc<TrackCache>,
    pub(crate) start_location: moqt::object::Location,
    pub(crate) end_location: moqt::object::Location,
    pub(crate) group_order: moqt::object::GroupOrder,
    pub(crate) wait: FetchWait,
    pub(crate) upstream_gaps: ReportedGaps,
    /// Objects that do not pass are left out without a marker (draft-23
    /// §3.2.2).
    pub(crate) range_filters: moqt::subscribe::RangeFilters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchWait {
    Unlimited,
    Until(tokio::time::Instant),
    /// The fill budget is spent: what is not at hand is a Timed-Out gap
    /// (draft-23 §9.19.5).
    Never,
    /// The upstream FETCH ended leaving ranges unknown, which waiting would
    /// not bring.
    UpstreamEnded,
}

pub(crate) struct FetchDeliveryTask {
    _join_handle: JoinHandle<()>,
}

impl FetchDeliveryTask {
    pub(crate) fn run(
        publisher: Box<dyn Publisher>,
        request: EgressFetchRequest,
        running_fetch: RunningFetch,
    ) -> Self {
        let join_handle = tokio::spawn(
            async move {
                let cancellation = running_fetch.cancellation();
                if cancellation.is_cancelled() {
                    return;
                }
                let sender = match publisher.new_fetch_sender(request.request_id).await {
                    Ok(sender) => sender,
                    Err(error) => {
                        if !cancellation.is_cancelled() {
                            tracing::error!(?error, "failed to create fetch sender");
                        }
                        return;
                    }
                };
                deliver_fetch(&request, sender.as_ref(), &cancellation).await;
            }
            .in_current_span(),
        );
        Self {
            _join_handle: join_handle,
        }
    }
}

pub(crate) async fn deliver_fetch(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    cancellation: &CancellationToken,
) {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => cancel_delivery(sender).await,
        () = deliver(request, sender) => {}
    }
}

async fn cancel_delivery(sender: &dyn FetchSender) {
    if let Err(error) = sender.cancel().await {
        tracing::warn!(?error, "failed to cancel fetch delivery");
    }
}

/// Whether a response served without waiting can mark every gap of the
/// cache. A draft-18 gap ending in the group of the object before it has no
/// marker (§11.4.4.2), and the reset sent instead can overtake the stream's
/// header, so that the subscriber waits for a stream it cannot identify.
pub(crate) fn marks_every_gap(
    version: moqt::Version,
    cache: &TrackCache,
    start: moqt::object::Location,
    end: moqt::object::Location,
    group_order: moqt::object::GroupOrder,
) -> bool {
    // The location the response wrote last, object or marker.
    let mut prior = None;
    for step in cache.plan_fetch(start, end, group_order) {
        match step {
            // A status object is not sent on a draft-18 FETCH.
            PlannedFetch::Object(object) => {
                if object.object.status == moqt::object::ObjectStatus::Normal {
                    prior = Some(object.object.location);
                }
            }
            PlannedFetch::Unknown { last } => {
                if !can_mark_unknown_range(version, prior, last) {
                    return false;
                }
                prior = Some(last);
            }
        }
    }
    true
}

async fn deliver(request: &EgressFetchRequest, sender: &dyn FetchSender) {
    let deadline = match request.wait {
        FetchWait::Never => {
            return deliver_reporting_unknown(request, sender, None, RangeStatus::TimedOut).await;
        }
        FetchWait::UpstreamEnded => {
            return deliver_reporting_unknown(request, sender, None, RangeStatus::Unknown).await;
        }
        FetchWait::Until(deadline) => Some(deadline),
        FetchWait::Unlimited => None,
    };
    let mut objects = FetchCursor::new(
        &request.cache,
        request.start_location,
        request.end_location,
        request.group_order,
    );
    let mut last_sent = None;
    loop {
        let next = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, objects.next()).await {
                Ok(next) => next,
                Err(_) => {
                    let status = RangeStatus::TimedOut;
                    return deliver_reporting_unknown(request, sender, last_sent, status).await;
                }
            },
            None => objects.next().await,
        };
        match next {
            Ok(Some(object)) => {
                let Some(at) = send_cached(request, sender, &object).await else {
                    return;
                };
                last_sent = Some(at);
            }
            Ok(None) => break,
            Err(interrupted) => {
                let error_code = match interrupted {
                    FetchInterrupted::Malformed => DataStreamResetCode::MalformedTrack,
                    FetchInterrupted::Incomplete => DataStreamResetCode::InternalError,
                };
                tracing::warn!(
                    request_id = request.request_id,
                    error = ?interrupted,
                    "fetch cannot be completed from cache; resetting fetch stream"
                );
                reset(sender, error_code).await;
                return;
            }
        }
    }
    finish(request, sender).await;
}

async fn deliver_reporting_unknown(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    sent: Option<moqt::object::Location>,
    otherwise: RangeStatus,
) {
    let plan = request.cache.plan_fetch(
        request.start_location,
        request.end_location,
        request.group_order,
    );
    let delivered = |at: moqt::object::Location| {
        sent.is_some_and(|sent| {
            delivery_order(request.group_order, at) <= delivery_order(request.group_order, sent)
        })
    };
    let range: Range<LocationCursor> =
        LocationCursor::At(request.start_location)..LocationCursor::fetch_end(request.end_location);
    let mut previous = sent;
    for step in plan.into_iter().skip_while(|step| match step {
        PlannedFetch::Object(object) => delivered(object.object.location),
        PlannedFetch::Unknown { last } => delivered(*last),
    }) {
        match step {
            PlannedFetch::Object(object) => {
                let Some(at) = send_cached(request, sender, &object).await else {
                    return;
                };
                previous = Some(at);
            }
            PlannedFetch::Unknown { last } => {
                let gap = split_gap(
                    &range,
                    request.group_order,
                    previous,
                    last,
                    &request.upstream_gaps,
                    otherwise,
                );
                previous = Some(last);
                match sender.report_gap(&gap).await {
                    Ok(UnknownRange::Marked) => {}
                    Ok(_) => {
                        tracing::info!(
                            request_id = request.request_id,
                            last_location = ?last,
                            "fetch range has objects of unknown status; the fetch stream was reset"
                        );
                        return;
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "failed to report an unknown fetch range");
                        return;
                    }
                }
            }
        }
    }
    finish(request, sender).await;
}

/// Resets the response with INTERNAL_ERROR when the subscriber's draft cannot
/// carry the object at `at` (draft-14 §2.4: the subscriber drops the FETCH);
/// logs any other failure. The object cannot be skipped: §9.16 reads the gap
/// as objects that do not exist, and no message ends a FETCH early.
async fn send_failed(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    error: &anyhow::Error,
    at: moqt::object::Location,
) {
    let Some(field) = UnencodableObject::in_chain(error) else {
        tracing::error!(?error, "failed to send fetch object");
        return;
    };
    tracing::warn!(
        session_id = %request.subscriber_session_id,
        request_id = request.request_id,
        group_id = at.group_id,
        object_id = at.object_id,
        error = %field,
        "fetch ended: the subscriber's draft cannot carry an object"
    );
    reset(sender, DataStreamResetCode::InternalError).await;
}

async fn reset(sender: &dyn FetchSender, code: DataStreamResetCode) {
    if let Err(error) = sender.reset(code).await {
        tracing::error!(?error, "failed to reset fetch stream");
    }
}

async fn send_cached(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    cached: &CachedObject,
) -> Option<moqt::object::Location> {
    if !cached.passes(&request.range_filters) {
        sender.omit().await;
        return Some(cached.object.location);
    }
    let Some(forwarding) = request
        .cache
        .fetch_forwarding(cached, request.subscriber_session_id)
    else {
        // Not skipped: draft-14 §9.16 reads a gap as objects that do not exist.
        let at = cached.object.location;
        tracing::warn!(
            session_id = %request.subscriber_session_id,
            request_id = request.request_id,
            group_id = at.group_id,
            object_id = at.object_id,
            "fetch ended: no Subgroup ID is free to send an object on"
        );
        reset(sender, DataStreamResetCode::InternalError).await;
        return None;
    };
    let mut object = load(request, sender, cached).await?;
    object.forwarding = forwarding;
    let at = object.location;
    if let Err(error) = sender.send(object).await {
        send_failed(request, sender, &error, at).await;
        return None;
    }
    Some(at)
}

pub(super) fn delivery_order(
    group_order: moqt::object::GroupOrder,
    at: moqt::object::Location,
) -> (u64, u64) {
    let group = match group_order {
        moqt::object::GroupOrder::Descending => u64::MAX - at.group_id,
        _ => at.group_id,
    };
    (group, at.object_id)
}

async fn load(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    cached: &CachedObject,
) -> Option<moqt::object::Object> {
    match cached.load().await {
        Ok(object) => Some(object),
        Err(error) => {
            tracing::warn!(
                request_id = request.request_id,
                ?error,
                "cached object cannot be loaded; resetting fetch stream"
            );
            reset(sender, DataStreamResetCode::InternalError).await;
            None
        }
    }
}

async fn finish(request: &EgressFetchRequest, sender: &dyn FetchSender) {
    if request.cache.is_malformed() {
        reset(sender, DataStreamResetCode::MalformedTrack).await;
        return;
    }
    if let Err(e) = sender.close().await {
        tracing::error!(error = ?e, "failed to close fetch stream");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::{
        session::running_fetches::RunningFetches,
        test_support::{
            relay_harness::{
                FetchSent, MockFetchSender, UnknownRangeDraft,
                fixtures::{
                    cached_object::{insert_closed_group, open_group},
                    location,
                },
            },
            within,
        },
    };

    fn request(cache: Arc<TrackCache>) -> EgressFetchRequest {
        EgressFetchRequest {
            subscriber_session_id: 2,
            request_id: 3,
            cache,
            start_location: location(0, 0),
            end_location: location(0, 3),
            group_order: moqt::object::GroupOrder::Ascending,
            wait: FetchWait::Unlimited,
            range_filters: Default::default(),
            upstream_gaps: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_cancelled_fetch_delivery_resets_with_cancelled_and_sends_nothing_more() {
        // Arrange: delivery sends object {0,0} and then waits for more
        let cache = Arc::new(TrackCache::new());
        cache.begin_live_ingest();
        let _group = open_group(&cache, 0, &[0]);
        let (sender, mut sent) = MockFetchSender::new(UnknownRangeDraft::AnyRange);
        let running_fetches = Arc::new(RunningFetches::default());
        let running_fetch = running_fetches.register(3);
        let request = request(cache.clone());
        let task = tokio::spawn(async move {
            let cancellation = running_fetch.cancellation();
            deliver_fetch(&request, &sender, &cancellation).await;
        });
        let first = within(sent.recv()).await.unwrap();
        assert!(
            matches!(&first, FetchSent::Object(object) if object.location == location(0, 0)),
            "{first:?}"
        );

        // Act
        assert!(running_fetches.cancel(3));
        within(task).await.unwrap();

        // Assert: draft-14 §10.4.3 CANCELLED, and no object follows
        assert!(matches!(
            sent.try_recv(),
            Ok(FetchSent::Reset(DataStreamResetCode::Cancelled))
        ));
        assert!(sent.try_recv().is_err(), "the delivery kept sending");
        assert!(
            !running_fetches.cancel(3),
            "the finished FETCH should no longer be registered"
        );
    }

    #[tokio::test]
    async fn a_fetch_cancelled_before_delivery_opens_no_object_and_resets_with_cancelled() {
        // Arrange: a closed group has object {0,0} to deliver
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 0, &[0]);
        let (sender, mut sent) = MockFetchSender::new(UnknownRangeDraft::AnyRange);
        let running_fetches = Arc::new(RunningFetches::default());
        let running_fetch = running_fetches.register(3);
        assert!(running_fetches.cancel(3));

        // Act
        let cancellation = running_fetch.cancellation();
        deliver_fetch(&request(cache), &sender, &cancellation).await;

        // Assert
        assert!(matches!(
            sent.try_recv(),
            Ok(FetchSent::Reset(DataStreamResetCode::Cancelled))
        ));
        assert!(sent.try_recv().is_err(), "an object was sent after cancel");
    }
}
