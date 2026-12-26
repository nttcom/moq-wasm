//! Objects arriving while an update changes a subscription's filters are each
//! left to the fill or sent live (draft-23 §3.4).

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use moqt::{
    object::{GroupOrder, SubgroupPart},
    subscribe::{
        FilterKind, FilterTarget, FilterType, RangeFilter, RangeFilterChange, RangeFilterUpdate,
        RangeFilters,
    },
};

use crate::modules::{
    control_plane::sequences::subscribe_update::{SubscribeUpdate, UpdateVerdict},
    data_plane::cache::{cached_object::CacheStamp, store::TrackCacheStore},
    directory::{InMemoryLocalPubSubDirectory, track::SubscriptionInitiator},
    domain::{
        delivery_control::DeliveryControl, runner_signals::DownstreamRunnerSignals,
        session_id::SessionId, session_peer::SessionPeer,
    },
    test_support::{
        directory_fixtures::{downstream_subscription, register_downstream, table_with_upstream},
        mock_session::{MockSubscribeUpdateHandler, UpdateDraft},
        relay_harness::{
            RelayHarness, Sent, downstream_object_ids,
            fixtures::{
                cached_object::{open_group, stream_key, stream_object},
                location,
            },
            receive_objects_until_end,
        },
    },
};

const SESSION: SessionId = 2;
const SUBSCRIPTION: u64 = 100;
/// How long the egress is given to judge an object while an update is being
/// applied; it takes all of it when the egress cannot read the filters then.
const JUDGING_WINDOW: Duration = Duration::from_millis(500);

fn give_egress_until(judged: impl Fn() -> bool) {
    let deadline = Instant::now() + JUDGING_WINDOW;
    while !judged() && Instant::now() < deadline {
        std::thread::yield_now();
    }
}

fn object_ids(sets: &[u64]) -> RangeFilters {
    RangeFilters::new(
        sets.iter()
            .zip(0..)
            .map(|(&id, set_id)| {
                let only = id..=id;
                RangeFilter::new(set_id, FilterTarget::ObjectId, vec![only]).unwrap()
            })
            .collect(),
    )
    .unwrap()
}

/// An update that removes the Object ID filter and asks for a fill.
fn removing_the_object_filter() -> MockSubscribeUpdateHandler {
    let mut handler =
        MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, SUBSCRIPTION, true, None);
    handler.range_filter_update =
        RangeFilterUpdate::new(vec![RangeFilterChange::Remove(FilterKind::ObjectId)]).unwrap();
    handler.fill = Some(moqt::fetch::Fill {
        request_id: 2,
        start_location: location(0, 0),
        end_location: location(0, 0),
        subscriber_priority: 128,
        group_order: GroupOrder::Ascending,
        fill_timeout: None,
        range_filters: RangeFilters::default(),
    });
    handler
}

struct Subscribed {
    table: Arc<InMemoryLocalPubSubDirectory>,
    cache_store: TrackCacheStore,
    harness: RelayHarness,
    signals: DownstreamRunnerSignals,
}

impl Subscribed {
    fn with(filter: FilterType, range_filters: RangeFilters) -> Self {
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let cache_store = TrackCacheStore::new();
        let harness =
            RelayHarness::with_cache(cache_store.get_or_create(&track_key), CacheStamp::default());
        let signals = register_downstream(
            &table,
            SESSION,
            SUBSCRIPTION,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            DeliveryControl::new(128, true, &filter, None).with_range_filters(range_filters),
        )
        .unwrap();
        Self {
            table: Arc::new(table),
            cache_store,
            harness,
            signals,
        }
    }
}

fn from_the_start() -> FilterType {
    FilterType::AbsoluteStart {
        location: location(0, 0),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_arriving_as_an_update_loosens_the_filters_is_delivered() {
    // Arrange: Objects 0 and 5 pass, and object 0 went out
    let Subscribed {
        table,
        cache_store,
        harness,
        signals,
    } = Subscribed::with(from_the_start(), object_ids(&[0, 5]));
    let stats = signals.delivery_stats.clone();
    let mut egress = harness.start_registered_egress(signals).await;
    let open = open_group(harness.cache(), 0, &[0]);
    egress.expect_sent_object().await;
    egress.expect_sent_object().await;
    let two_payloads = 2 * stream_object(0, 0).object.payload.len() as u64;
    let handler = removing_the_object_filter();
    let cache = harness.cache().clone();
    // Object 1 arrives between the read of the Largest Object and the update;
    // object 5 behind it shows whether the egress got past it meanwhile.
    *handler.on_answer.lock().unwrap() = Some(Box::new(move || {
        for object_id in [1, 5] {
            cache.insert(stream_object(0, object_id)).unwrap();
        }
        give_egress_until(|| stats.counters().bytes_sent >= two_payloads);
    }));

    // Act
    let verdict =
        SubscribeUpdate.handle(SESSION, SessionPeer::Client, &table, &cache_store, &handler);
    open.finish();

    // Assert: the fill ends at object 0, so both follow live
    assert!(matches!(verdict, UpdateVerdict::Fill(..)));
    assert_eq!(*handler.answers.lock().unwrap(), vec![Some(location(0, 0))]);
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![1, 5]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_past_the_old_end_group_arriving_as_an_update_widens_it_is_delivered() {
    // Arrange: a subscription of group 0 alone
    let Subscribed {
        table,
        cache_store,
        harness,
        signals,
    } = Subscribed::with(
        FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group: 0,
        },
        RangeFilters::default(),
    );
    let egress = Arc::new(Mutex::new(harness.start_registered_egress(signals).await));
    open_group(harness.cache(), 0, &[0]).finish();
    let handler = MockSubscribeUpdateHandler::new(
        UpdateDraft::Draft18,
        SUBSCRIPTION,
        true,
        Some(from_the_start()),
    );
    let cache = harness.cache().clone();
    let ended = egress.clone();
    *handler.on_answer.lock().unwrap() = Some(Box::new(move || {
        let open = cache.open_subgroup(stream_key(1));
        open.insert(stream_object(1, 0)).unwrap();
        open.finish();
        let published = std::cell::Cell::new(false);
        give_egress_until(|| {
            published.set(published.get() || ended.lock().unwrap().publish_done_so_far().is_some());
            published.get()
        });
    }));

    // Act
    SubscribeUpdate.handle(SESSION, SessionPeer::Client, &table, &cache_store, &handler);

    // Assert: both groups are sent. Their two streams interleave in the mock's
    // one channel, and group 0's is reprioritised as group 1 starts.
    let mut egress = Arc::into_inner(egress)
        .expect("the handler ran")
        .into_inner()
        .unwrap();
    let mut parts = Vec::new();
    let mut finished_streams = 0;
    while finished_streams < 2 {
        match egress.expect_sent().await {
            Sent::Object(part) => parts.push(part),
            Sent::Closed => finished_streams += 1,
            Sent::Reprioritized(_) => {}
            other => panic!("unexpected downstream step {other:?}"),
        }
    }
    let mut groups = Vec::new();
    let mut objects = Vec::new();
    for part in &parts {
        match part {
            SubgroupPart::Header(header) => groups.push(header.group_id),
            SubgroupPart::Object(object) => {
                objects.push((object.location.group_id, object.location.object_id));
            }
            other => panic!("unexpected part {other:?}"),
        }
    }
    groups.sort_unstable();
    objects.sort_unstable();
    assert_eq!(groups, vec![0, 1]);
    assert_eq!(objects, vec![(0, 0), (1, 0)]);
}

#[tokio::test(start_paused = true)]
async fn an_object_the_fill_covers_is_not_sent_live_as_well() {
    // Arrange: objects 0 and 1 are cached and the egress has not judged them
    let Subscribed {
        table,
        cache_store,
        harness,
        signals,
    } = Subscribed::with(from_the_start(), object_ids(&[0]));
    let open = open_group(harness.cache(), 0, &[0, 1]);
    let handler = removing_the_object_filter();

    // Act
    SubscribeUpdate.handle(SESSION, SessionPeer::Client, &table, &cache_store, &handler);
    let mut egress = harness.start_registered_egress(signals).await;
    let _ = open.insert(stream_object(0, 2));
    open.finish();

    // Assert: object 1, the Largest Object of the update, is the fill's
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0, 2]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(start_paused = true)]
async fn an_object_still_arriving_as_the_filters_are_loosened_is_delivered() {
    // Arrange: object 1 is arriving and was left out
    let harness = RelayHarness::new();
    let mut egress = harness.start_draft18_egress().await;
    egress.set_range_filters(object_ids(&[0]));
    let open = open_group(harness.cache(), 0, &[0]);
    let object = stream_object(0, 1);
    let arriving = open.begin_object(object.object.clone(), object.object.payload.len(), false);
    let mut objects = vec![
        egress.expect_sent_object().await,
        egress.expect_sent_object().await,
    ];
    egress
        .assert_nothing_sent_within(Duration::from_secs(1))
        .await;

    // Act: the Largest Object does not count it yet, so no fill covers it
    egress.set_range_filters(RangeFilters::default());
    arriving.append(object.object.payload.clone());
    let _ = open.insert(object);
    arriving.finish();
    open.finish();

    // Assert
    let (more, end) = receive_objects_until_end(&mut egress).await;
    objects.extend(more);
    assert_eq!(downstream_object_ids(&objects), vec![0, 1]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(start_paused = true)]
async fn an_object_after_the_largest_object_is_delivered_once_the_start_moves_back() {
    // Arrange: the subscription starts at object 5 of the open group 0, whose
    // stream is already waiting for it
    let Subscribed {
        table,
        cache_store,
        harness,
        signals,
    } = Subscribed::with(
        FilterType::AbsoluteStart {
            location: location(0, 5),
        },
        RangeFilters::default(),
    );
    let open = open_group(harness.cache(), 0, &[0, 1]);
    let mut egress = harness.start_registered_egress(signals).await;
    egress
        .assert_nothing_sent_within(Duration::from_secs(1))
        .await;
    let handler = MockSubscribeUpdateHandler::new(
        UpdateDraft::Draft18,
        SUBSCRIPTION,
        true,
        Some(from_the_start()),
    );

    // Act
    SubscribeUpdate.handle(SESSION, SessionPeer::Client, &table, &cache_store, &handler);
    for object_id in [2, 3] {
        let _ = open.insert(stream_object(0, object_id));
    }
    open.finish();

    // Assert: served like a new subscription, from just past the Largest Object
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2, 3]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}
