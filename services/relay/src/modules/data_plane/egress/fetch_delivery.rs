use std::sync::Arc;

use anyhow::Context as _;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::sending_bytes::SendingBytes;
use crate::modules::{
    data_plane::cache::{
        cached_object::CachedObject,
        track_cache::{FetchCursor, FetchInterrupted, PlannedFetch, TrackCache},
    },
    domain::request_key::DownstreamRequestKey,
    session::{
        data_sender::fetch_sender::FetchSender,
        running_fetches::RunningFetch,
        session_repository::{SessionEgress, SessionRepository},
    },
};
use moqt::{
    fetch::{UnknownRange, can_mark_unknown_range},
    object::{DataStreamResetCode, UnencodableObject},
};

pub(crate) struct EgressFetchRequest {
    pub(crate) key: DownstreamRequestKey,
    pub(crate) cache: Arc<TrackCache>,
    pub(crate) start_location: moqt::object::Location,
    pub(crate) end_location: moqt::object::Location,
    pub(crate) group_order: moqt::object::GroupOrder,
    pub(crate) wait: FetchWait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchWait {
    Unlimited,
    Until(tokio::time::Instant),
    Never,
}

pub(crate) struct FetchDeliveryTask {
    _join_handle: JoinHandle<()>,
}

impl FetchDeliveryTask {
    /// Fails, delivering nothing, when the subscriber's session is gone.
    pub(crate) async fn run(
        session_repo: &tokio::sync::Mutex<SessionRepository>,
        request: EgressFetchRequest,
        running_fetch: RunningFetch,
    ) -> anyhow::Result<Self> {
        let SessionEgress {
            publisher,
            sending_bytes,
            ..
        } = session_repo
            .lock()
            .await
            .egress(request.key.session_id)
            .context("downstream subscriber session not found")?;
        let join_handle = tokio::spawn(
            async move {
                let cancellation = running_fetch.cancellation();
                if cancellation.is_cancelled() {
                    return;
                }
                let sender = match publisher.new_fetch_sender(request.key.request_id).await {
                    Ok(sender) => sender,
                    Err(error) => {
                        if !cancellation.is_cancelled() {
                            tracing::error!(?error, "failed to create fetch sender");
                        }
                        return;
                    }
                };
                deliver_fetch(&request, sender.as_ref(), &sending_bytes, &cancellation).await;
            }
            .in_current_span(),
        );
        Ok(Self {
            _join_handle: join_handle,
        })
    }
}

pub(crate) async fn deliver_fetch(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    sending_bytes: &SendingBytes,
    cancellation: &CancellationToken,
) {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => cancel_delivery(sender).await,
        () = deliver(request, sender, sending_bytes) => {}
    }
}

async fn cancel_delivery(sender: &dyn FetchSender) {
    if let Err(error) = sender.cancel().await {
        tracing::warn!(?error, "failed to cancel fetch delivery");
    }
}

/// Whether a draft-18 response served without waiting can mark every gap of
/// the cache as unknown. A gap ending in the group of the object before it has
/// no marker (§11.4.4.2), and the reset sent instead can overtake the stream's
/// header, so that the subscriber waits for a stream it cannot identify.
pub(crate) fn marks_every_gap(
    cache: &TrackCache,
    start: moqt::object::Location,
    end: moqt::object::Location,
    group_order: moqt::object::GroupOrder,
) -> bool {
    // The location the response wrote last, object or marker.
    let mut prior = None;
    for step in cache.plan_fetch(start, end, group_order) {
        match step {
            PlannedFetch::Object(at) => match cache.planned_object(at) {
                Some(object) if object.object.status == moqt::object::ObjectStatus::Normal => {
                    prior = Some(at);
                }
                // A status object is not sent on a draft-18 FETCH.
                Some(_) => {}
                // It left the cache since it was planned, so the delivery
                // could only reset the stream.
                None => return false,
            },
            PlannedFetch::Unknown { last } => {
                if !can_mark_unknown_range(prior, last) {
                    return false;
                }
                prior = Some(last);
            }
        }
    }
    true
}

async fn deliver(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    sending_bytes: &SendingBytes,
) {
    let deadline = match request.wait {
        FetchWait::Never => {
            return deliver_reporting_unknown(request, sender, sending_bytes, None).await;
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
                    return deliver_reporting_unknown(request, sender, sending_bytes, last_sent)
                        .await;
                }
            },
            None => objects.next().await,
        };
        match next {
            Ok(Some(object)) => {
                let Some(at) = send_cached(request, sender, sending_bytes, object).await else {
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
                    request_id = request.key.request_id,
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
    sending_bytes: &SendingBytes,
    sent: Option<moqt::object::Location>,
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
    for step in plan.into_iter().skip_while(|step| match step {
        PlannedFetch::Object(at) => delivered(*at),
        PlannedFetch::Unknown { last } => delivered(*last),
    }) {
        match step {
            PlannedFetch::Object(at) => {
                let Some(object) = request.cache.planned_object(at) else {
                    left_cache(request, sender, at).await;
                    return;
                };
                if send_cached(request, sender, sending_bytes, object)
                    .await
                    .is_none()
                {
                    return;
                }
            }
            PlannedFetch::Unknown { last } => match sender.report_unknown_range(last).await {
                Ok(UnknownRange::Marked) => {}
                Ok(_) => {
                    tracing::info!(
                        request_id = request.key.request_id,
                        last_location = ?last,
                        "fetch range has objects of unknown status; the fetch stream was reset"
                    );
                    return;
                }
                Err(e) => {
                    tracing::error!(error = ?e, "failed to report an unknown fetch range");
                    return;
                }
            },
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
        session_id = %request.key.session_id,
        request_id = request.key.request_id,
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

async fn left_cache(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    at: moqt::object::Location,
) {
    tracing::warn!(
        request_id = request.key.request_id,
        group_id = at.group_id,
        object_id = at.object_id,
        "planned object left the cache; resetting fetch stream"
    );
    reset(sender, DataStreamResetCode::InternalError).await;
}

async fn send_cached(
    request: &EgressFetchRequest,
    sender: &dyn FetchSender,
    sending_bytes: &SendingBytes,
    cached: Arc<CachedObject>,
) -> Option<moqt::object::Location> {
    let at = cached.object.location;
    let Some((_permit, cached)) = sending_bytes.hold_object(&request.cache, cached).await else {
        left_cache(request, sender, at).await;
        return None;
    };
    let cached = cached.as_ref();
    let Some(forwarding) = request
        .cache
        .fetch_forwarding(cached, request.key.session_id)
    else {
        // Not skipped: draft-14 §9.16 reads a gap as objects that do not exist.
        let at = cached.object.location;
        tracing::warn!(
            session_id = %request.key.session_id,
            request_id = request.key.request_id,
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

fn delivery_order(group_order: moqt::object::GroupOrder, at: moqt::object::Location) -> (u64, u64) {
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
                request_id = request.key.request_id,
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
    use std::{
        sync::{
            Mutex, Weak,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use futures::future::BoxFuture;
    use tokio::sync::{Semaphore, mpsc};

    use super::*;
    use crate::modules::domain::session_id::SessionId;
    use crate::modules::{
        data_plane::cache::cached_object::CacheStamp,
        session::running_fetches::RunningFetches,
        test_support::{
            relay_harness::{
                FetchSent, MockFetchSender, UnknownRangeDraft,
                fixtures::{
                    cached_object::{
                        MIB_OBJECT_MEMORY, counted_payload, insert_closed_group, open_group,
                        stream_key, stream_object, stream_object_with_payload,
                    },
                    location,
                },
            },
            within,
        },
    };

    fn request(cache: Arc<TrackCache>) -> EgressFetchRequest {
        EgressFetchRequest {
            key: DownstreamRequestKey::new(SessionId::new(2), 3),
            cache,
            start_location: location(0, 0),
            end_location: location(0, 3),
            group_order: moqt::object::GroupOrder::Ascending,
            wait: FetchWait::Unlimited,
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
            deliver_fetch(&request, &sender, &SendingBytes::default(), &cancellation).await;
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
        deliver_fetch(
            &request(cache),
            &sender,
            &SendingBytes::default(),
            &cancellation,
        )
        .await;

        // Assert
        assert!(matches!(
            sent.try_recv(),
            Ok(FetchSent::Reset(DataStreamResetCode::Cancelled))
        ));
        assert!(sent.try_recv().is_err(), "an object was sent after cancel");
    }

    /// A subscriber that grants no credit until the test adds a permit.
    struct StalledSender {
        sending: mpsc::UnboundedSender<()>,
        credit: Arc<Semaphore>,
        resets: Arc<Mutex<Vec<DataStreamResetCode>>>,
    }

    impl FetchSender for StalledSender {
        fn send(&self, object: moqt::object::Object) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async move {
                self.sending.send(())?;
                self.credit.acquire().await?.forget();
                // Held until now, as the real sender holds what it is sending.
                drop(object);
                Ok(())
            })
        }

        fn report_unknown_range(
            &self,
            _last: moqt::object::Location,
        ) -> BoxFuture<'_, anyhow::Result<UnknownRange>> {
            Box::pin(async move { Ok(UnknownRange::Marked) })
        }

        fn close(&self) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async move { Ok(()) })
        }

        fn reset(&self, error_code: DataStreamResetCode) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async move {
                self.resets.lock().unwrap().push(error_code);
                Ok(())
            })
        }

        fn cancel(&self) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async move { Ok(()) })
        }
    }

    struct StalledFetch {
        sending: mpsc::UnboundedReceiver<()>,
        credit: Arc<Semaphore>,
        resets: Arc<Mutex<Vec<DataStreamResetCode>>>,
        delivery: JoinHandle<()>,
    }

    /// Starts a FILL_TIMEOUT 0 fetch of group 0 and waits until it is stuck
    /// sending {0,0}.
    async fn stalled_fetch(cache: &Arc<TrackCache>) -> StalledFetch {
        let (sending_sender, mut sending) = mpsc::unbounded_channel();
        let credit = Arc::new(Semaphore::new(0));
        let resets = Arc::new(Mutex::new(Vec::new()));
        let sender = StalledSender {
            sending: sending_sender,
            credit: credit.clone(),
            resets: resets.clone(),
        };
        let request = EgressFetchRequest {
            end_location: location(0, 0),
            wait: FetchWait::Never,
            ..request(cache.clone())
        };
        let delivery = tokio::spawn(async move {
            deliver_fetch(
                &request,
                &sender,
                &SendingBytes::default(),
                &CancellationToken::new(),
            )
            .await;
        });
        sending.recv().await.expect("the first object is sent");
        StalledFetch {
            sending,
            credit,
            resets,
            delivery,
        }
    }

    async fn second_object(cache: &TrackCache) -> Weak<CachedObject> {
        let mut cursor = FetchCursor::new(
            cache,
            location(0, 0),
            location(0, 0),
            moqt::object::GroupOrder::Ascending,
        );
        cursor.next().await.unwrap().expect("{0,0} is cached");
        Arc::downgrade(&cursor.next().await.unwrap().expect("{0,1} is cached"))
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_fetch_does_not_keep_evicted_objects_and_resets_on_reaching_one() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        insert_closed_group(&cache, 0, &[0, 1]);
        let later = second_object(&cache).await;
        let mut fetch = stalled_fetch(&cache).await;

        // Act
        tokio::time::advance(Duration::from_millis(1)).await;
        cache.evict(Duration::ZERO);

        // Assert
        assert!(later.upgrade().is_none());
        fetch.credit.add_permits(1);
        fetch.delivery.await.unwrap();
        assert!(fetch.sending.try_recv().is_err());
        assert_eq!(
            *fetch.resets.lock().unwrap(),
            [DataStreamResetCode::InternalError]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_fetches_of_a_session_stay_within_its_budget() {
        // Arrange: a FETCH per 1 MiB object; eviction removes the first 4
        let cache = Arc::new(TrackCache::new());
        let alive = Arc::new(AtomicUsize::new(0));
        let insert = |group_id| {
            let open = cache.open_subgroup(stream_key(group_id));
            let object = stream_object_with_payload(group_id, 0, counted_payload(&alive));
            open.insert(object).unwrap();
            open.finish();
        };
        (0..4).for_each(insert);
        tokio::time::sleep(Duration::from_secs(10)).await;
        (4..8).for_each(insert);
        let sending_bytes = Arc::new(SendingBytes::with_limit(2 * MIB_OBJECT_MEMORY));
        let (sending_sender, _sending) = mpsc::unbounded_channel();
        let credit = Arc::new(Semaphore::new(0));
        let resets = Arc::new(Mutex::new(Vec::new()));
        let deliveries: Vec<_> = (0..8)
            .map(|group_id| {
                let sender = StalledSender {
                    sending: sending_sender.clone(),
                    credit: credit.clone(),
                    resets: resets.clone(),
                };
                let request = EgressFetchRequest {
                    start_location: location(group_id, 0),
                    end_location: location(group_id, 0),
                    ..request(cache.clone())
                };
                let sending_bytes = sending_bytes.clone();
                tokio::spawn(async move {
                    let cancellation = CancellationToken::new();
                    deliver_fetch(&request, &sender, &sending_bytes, &cancellation).await;
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.evict(Duration::from_secs(5));
        let alive_while_stalled = alive.load(Ordering::Relaxed);

        // Act
        credit.add_permits(100);
        for delivery in deliveries {
            delivery.await.unwrap();
        }

        // Assert: the 4 cached objects and the 2 held ones are sent. All 4 FETCHes
        // of evicted groups reset: the 2 that waited find their object gone, and
        // the other 2 find the rest of their group gone
        assert_eq!(alive_while_stalled, 4 + 2);
        assert_eq!(credit.available_permits(), 100 - 6);
        assert_eq!(
            *resets.lock().unwrap(),
            [DataStreamResetCode::InternalError; 4]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_object_expiring_while_a_fetch_is_stalled_is_not_sent() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let expiring = CacheStamp {
            max_cache_duration: Some(Duration::from_millis(10)),
            ..CacheStamp::default()
        };
        cache.insert(stream_object(0, 0)).unwrap();
        cache.insert(expiring.apply(stream_object(0, 1))).unwrap();
        cache.insert_fetch_known_range(location(0, 0), location(0, 2));
        let mut fetch = stalled_fetch(&cache).await;

        // Act
        tokio::time::advance(Duration::from_millis(20)).await;
        fetch.credit.add_permits(2);
        fetch.delivery.await.unwrap();

        // Assert: draft-14 §9.2.1.3
        assert!(fetch.sending.try_recv().is_err());
        assert_eq!(
            *fetch.resets.lock().unwrap(),
            [DataStreamResetCode::InternalError]
        );
    }
}
