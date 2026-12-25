//! Range Filters on what a downstream subscription or FETCH is sent (draft-23
//! §3.3.2).

use std::collections::BTreeSet;

use bytes::Bytes;
use moqt::{
    object::{Object, ObjectStatus, SubgroupPart},
    subscribe::{FilterKind, FilterTarget, RangeFilter, RangeFilterUpdate, RangeFilters},
};
use proptest::prelude::*;

use crate::modules::{
    data_plane::cache::{cached_object::CachedObject, subgroup_key::SubgroupKey},
    domain::delivery_control::DeliveryControl,
    test_support::relay_harness::{
        EgressRunnerHandle, FetchSent, RelayHarness, Sent, downstream_object_ids,
        fixtures::{
            cached_object::{
                datagram_object, open_group, status_object, stream_object,
                stream_object_in_subgroup, subgroup_key,
            },
            location,
        },
        receive_objects_until_close, receive_objects_until_end,
    },
};

fn filters(filters: Vec<(u8, FilterTarget, std::ops::RangeInclusive<u64>)>) -> RangeFilters {
    RangeFilters::new(
        filters
            .into_iter()
            .map(|(set_id, target, range)| RangeFilter::new(set_id, target, vec![range]).unwrap())
            .collect(),
    )
    .unwrap()
}

fn object_ids(ids: std::ops::RangeInclusive<u64>) -> RangeFilters {
    filters(vec![(0, FilterTarget::ObjectId, ids)])
}

async fn filtered_egress(
    harness: &RelayHarness,
    range_filters: RangeFilters,
) -> EgressRunnerHandle {
    let egress = harness.start_draft18_egress().await;
    egress.set_range_filters(range_filters);
    egress
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_filtered_object_does_not_keep_a_joining_streams_fin_from_the_reader() {
    // Arrange: object 0 is left out, not missed
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(1..=9)).await;
    let mut first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0, 1]);
    harness.wait_largest_location(location(0, 1)).await;

    // Act: a stream joining at object 1 ends with a FIN, the first one with a reset
    let mut joining_stream = harness.open_upstream_stream();
    joining_stream.header(0);
    joining_stream.objects(&[1]);
    joining_stream.fin();
    joining_stream.wait_reader_end().await;
    first_stream.reset();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![1]);
}

#[tokio::test(start_paused = true)]
async fn a_subgroup_with_a_filtered_object_ends_with_a_fin_when_it_ends_not_before() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(0..=0)).await;
    let open = open_group(harness.cache(), 0, &[0, 1, 2]);
    let header = egress.expect_sent_object().await;
    let first = egress.expect_sent_object().await;
    egress
        .assert_nothing_sent_within(std::time::Duration::from_secs(5))
        .await;

    // Act
    open.finish();

    // Assert: a FIN at once, so that nothing in flight is discarded
    assert!(matches!(header, SubgroupPart::Header(start) if !start.ends_group));
    assert_eq!(downstream_object_ids(&[first]), vec![0]);
    let end = egress.expect_sent().await;
    assert!(matches!(end, Sent::Closed), "got {end:?}");
    assert_eq!(egress.delivery_counters().streams_reset, 0);
}

#[tokio::test(start_paused = true)]
async fn the_next_passing_object_stays_on_the_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(
        &harness,
        filters(vec![
            (0, FilterTarget::ObjectId, 0..=0),
            (1, FilterTarget::ObjectId, 2..=2),
        ]),
    )
    .await;

    // Act
    open_group(harness.cache(), 0, &[0, 1, 2]).finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0, 2]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(start_paused = true)]
async fn a_subgroup_no_object_of_which_passes_opens_no_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(9..=9)).await;

    // Act
    open_group(harness.cache(), 0, &[0, 1]).finish();

    // Assert
    egress
        .assert_nothing_sent_within(std::time::Duration::from_secs(5))
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_subgroup_every_object_of_which_passes_ends_with_a_fin() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(0..=9)).await;

    // Act
    open_group(harness.cache(), 0, &[0, 1]).finish();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0, 1]);
}

#[tokio::test(start_paused = true)]
async fn a_stream_without_its_filtered_end_of_group_marker_still_finishes() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(0..=0)).await;

    // Act
    let open = open_group(harness.cache(), 0, &[0]);
    let _ = open.insert(status_object(0, 1, ObjectStatus::EndOfGroup));
    open.finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(start_paused = true)]
async fn an_update_changes_the_filters_for_the_objects_not_yet_sent() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(0..=0)).await;
    let open = open_group(harness.cache(), 0, &[0, 1]);
    let mut objects = vec![
        egress.expect_sent_object().await,
        egress.expect_sent_object().await,
    ];
    egress
        .assert_nothing_sent_within(std::time::Duration::from_secs(1))
        .await;

    // Act: nothing sent or left out before is revisited
    egress.set_range_filters(RangeFilters::default());
    let _ = open.insert(stream_object(0, 2));
    open.finish();

    // Assert
    let (more, end) = receive_objects_until_end(&mut egress).await;
    objects.extend(more);
    assert_eq!(downstream_object_ids(&objects), vec![0, 2]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[test]
fn a_request_update_replaces_the_kinds_it_names_and_keeps_the_others() {
    // Arrange
    let control =
        DeliveryControl::new(128, true, &moqt::subscribe::FilterType::LargestObject, None)
            .with_range_filters(filters(vec![
                (0, FilterTarget::ObjectId, 0..=0),
                (0, FilterTarget::PublisherPriority, 0..=9),
            ]));
    let update = RangeFilterUpdate::new(vec![moqt::subscribe::RangeFilterChange::Remove(
        FilterKind::ObjectId,
    )])
    .unwrap();

    // Act
    let updated = control.with_range_filter_update(&update);

    // Assert
    assert_eq!(
        *updated.range_filters,
        filters(vec![(0, FilterTarget::PublisherPriority, 0..=9)])
    );
}

#[tokio::test(start_paused = true)]
async fn a_filtered_datagram_is_not_sent() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(1..=1)).await;

    // Act
    let run = harness
        .cache()
        .open_subgroup(SubgroupKey::Datagram { group_id: 0 });
    for object_id in 0..3 {
        let _ = run.insert(datagram_object(0, object_id));
    }

    // Assert
    let sent = egress.expect_sent().await;
    assert!(
        matches!(&sent, Sent::Datagram(object) if object.location == location(0, 1)),
        "got {sent:?}"
    );
    egress
        .assert_nothing_sent_within(std::time::Duration::from_secs(1))
        .await;
    assert_eq!(egress.delivery_counters().datagrams_dropped, 0);
}

#[tokio::test(start_paused = true)]
async fn a_filtered_arriving_object_is_not_forwarded() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = filtered_egress(&harness, object_ids(1..=1)).await;
    let stream = harness.open_upstream_stream();
    stream.header(0);

    // Act: object 0 is cut through while its payload arrives
    let object = stream_object(0, 0).object;
    stream.send(SubgroupPart::ObjectStart {
        object: Object {
            payload: Bytes::new(),
            ..object
        },
        payload_len: 4,
    });
    stream.send(SubgroupPart::Payload {
        data: Bytes::from_static(b"half"),
        last: true,
    });
    stream.object_with_gap(1, 1);
    stream.fin();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![1]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test]
async fn a_fetch_leaves_out_filtered_objects_without_a_marker() {
    // Arrange
    let harness = RelayHarness::new();
    for group_id in 0..2 {
        open_group(harness.cache(), group_id, &[0, 1, 2]).finish();
    }

    // Act
    let mut fetch = harness.start_filtered_fetch(location(0, 0)..location(1, 0), object_ids(0..=0));

    // Assert
    fetch.expect_objects(&[(0, 0), (1, 0)]).await;
    assert!(matches!(fetch.expect_end().await, FetchSent::Closed));
}

#[test]
fn immutable_properties_of_a_draft14_publisher_are_read_in_its_encoding() {
    // Arrange: draft-14 writes each pair with its own type, draft-18 with the
    // difference from the one before
    let contents = Bytes::from_static(&[0x02, 0x05, 0x0C, 0x1E]);
    let mut object = stream_object(0, 0).object;
    object.extension_headers.push_immutable_extension(contents);
    let draft14 = CachedObject::from_object(object);
    let level = filters(vec![(0, FilterTarget::ObjectProperty(0x0C), 0..=40)]);

    // Act / Assert
    assert!(draft14.passes(&level));
}

/// What a viewer is sent for one Object of a random track.
#[derive(Debug, Clone, Copy)]
enum Step {
    Insert { subgroup_id: u64 },
    Filter { choice: usize },
    EndGroup,
}

fn candidate_filters() -> Vec<RangeFilters> {
    vec![
        RangeFilters::default(),
        object_ids(0..=0),
        object_ids(2..=4),
        filters(vec![(0, FilterTarget::SubgroupId, 1..=1)]),
        filters(vec![(0, FilterTarget::PublisherPriority, 0..=0)]),
        filters(vec![
            (0, FilterTarget::SubgroupId, 0..=0),
            (0, FilterTarget::ObjectId, 0..=2),
            (1, FilterTarget::ObjectId, 5..=9),
        ]),
    ]
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(
        prop_oneof![
            6 => (0..3u64).prop_map(|subgroup_id| Step::Insert { subgroup_id }),
            2 => (0..candidate_filters().len()).prop_map(|choice| Step::Filter { choice }),
            1 => Just(Step::EndGroup),
        ],
        1..30,
    )
}

#[derive(Debug, Default, PartialEq)]
struct Received {
    objects: BTreeSet<(u64, u64)>,
    streams: usize,
    finished: usize,
    reset: usize,
}

impl Received {
    fn drain(&mut self, egress: &mut EgressRunnerHandle) {
        for sent in egress.sent_so_far() {
            match sent {
                Sent::Object(SubgroupPart::Header(_)) => self.streams += 1,
                Sent::Object(SubgroupPart::Object(object)) => {
                    self.objects
                        .insert((object.location.group_id, object.location.object_id));
                }
                Sent::Closed => self.finished += 1,
                Sent::Reset(_) => self.reset += 1,
                sent => panic!("unexpected {sent:?}"),
            }
        }
    }
}

/// Runs `steps` through egress and returns what arrived and what the unfiltered
/// sequence run through `RangeFilters::matches` says must arrive.
async fn run_steps(steps: Vec<Step>) -> (Received, Received) {
    tokio::time::pause();
    let harness = RelayHarness::new();
    let mut egress = harness.start_draft18_egress().await;
    let mut filters = RangeFilters::default();
    let (mut received, mut expected) = (Received::default(), Received::default());
    let (mut group_id, mut object_id) = (0, 0);
    // Per subgroup of the open group: its guard and whether an object passed.
    let mut open = std::collections::BTreeMap::new();
    for step in steps.into_iter().chain([Step::EndGroup]) {
        match step {
            Step::Insert { subgroup_id } => {
                let (guard, passed) = open.entry(subgroup_id).or_insert_with(|| {
                    let guard = harness
                        .cache()
                        .open_subgroup(subgroup_key(group_id, subgroup_id));
                    (guard, false)
                });
                let object = stream_object_in_subgroup(group_id, subgroup_id, object_id);
                if object.passes(&filters) {
                    *passed = true;
                    expected.objects.insert((group_id, object_id));
                }
                let _ = guard.insert(object);
                object_id += 1;
            }
            Step::Filter { choice } => {
                filters = candidate_filters().swap_remove(choice);
                egress.set_range_filters(filters.clone());
            }
            Step::EndGroup => {
                for (_, (guard, passed)) in std::mem::take(&mut open) {
                    guard.finish();
                    expected.streams += usize::from(passed);
                    expected.finished += usize::from(passed);
                }
                group_id += 1;
                object_id = 0;
            }
        }
        // Paused time moves only once every task is idle, so egress has done
        // all it will.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        received.drain(&mut egress);
    }
    (received, expected)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_filtered_viewer_receives_what_the_filters_match(steps in steps()) {
        // Arrange
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        // Act
        let (received, expected) = runtime.block_on(run_steps(steps));

        // Assert
        prop_assert_eq!(received, expected);
    }
}

mod real_sessions {
    use moqt::{
        Session, SessionEvent, Subscription,
        fetch::{Fetch, FetchOption},
        object::{
            ContentExists, DataReceiver, ExtensionHeaders, ForwardingPreference, KeyValuePair,
            Location, Object, ObjectStatus, StreamPriority, Subgroup, SubgroupStart, TrackData,
            VariantType,
        },
        publish::PublishDoneCode,
        subscribe::{
            FilterKind, FilterTarget, RangeFilter, RangeFilterChange, RangeFilterUpdate,
            RangeFilters, SubscribeOption,
        },
    };
    use tokio::task::JoinSet;

    use super::{BTreeSet, filters, object_ids};
    use crate::modules::{
        auth::test_support::{
            RunningRelay, app_token, connect_draft23_client, spawn_relay_offering,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        domain::track_key::TrackName,
        test_support::{
            ns,
            relay_clients::{NAMESPACE, TRACK, next_event, publish_namespace, subscribe_track},
            within,
        },
    };

    /// (Object ID, AUDIO_LEVEL) of the objects of each group, per Subgroup ID.
    /// AUDIO_LEVEL has the voice bit (0x80) over the level in -dBov, 0 the
    /// loudest.
    const SUBGROUPS: [&[(u64, u64)]; 2] = [
        &[(0, 30), (1, 100), (2, 128 + 20)],
        &[(3, 128 + 90), (4, 10)],
    ];
    const PRIORITIES: [u8; 2] = [0, 200];

    fn relay() -> RunningRelay {
        spawn_relay_offering(
            app_token(Some(""), Some("")),
            std::sync::Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft23],
        )
    }

    fn whole_groups(groups: std::ops::Range<u64>) -> BTreeSet<(u64, u64)> {
        groups
            .flat_map(|group_id| (0..5).map(move |object_id| (group_id, object_id)))
            .collect()
    }

    struct Publisher {
        session: Session,
        subscription: Subscription,
        streams: u64,
    }

    impl Publisher {
        /// Announces the namespace and has `first` subscribe the track, which
        /// makes the relay subscribe it here.
        async fn connect(
            relay: &RunningRelay,
            first: &Session,
            option: SubscribeOption,
        ) -> (Self, Subscription) {
            let session = connect_draft23_client(relay).await;
            publish_namespace(&session, NAMESPACE).await;
            let accept = async {
                let event = next_event(&session).await;
                let SessionEvent::Subscribe(handler) = event else {
                    panic!("expected SUBSCRIBE, got {event:?}");
                };
                let alias = handler.ok(0, ContentExists::False).await.unwrap();
                handler.into_subscription(alias)
            };
            let (downstream, subscription) = tokio::join!(subscribe_track(first, option), accept);
            let publisher = Self {
                session,
                subscription,
                streams: 0,
            };
            (publisher, downstream)
        }

        async fn send_group(&mut self, group_id: u64) {
            for (subgroup_id, objects) in (0..).zip(SUBGROUPS) {
                let publisher_priority = PRIORITIES[subgroup_id as usize];
                let mut sender = self
                    .session
                    .publisher()
                    .create_stream(&self.subscription)
                    .next(StreamPriority::NEUTRAL)
                    .await
                    .unwrap()
                    .start(SubgroupStart {
                        group_id,
                        subgroup_id,
                        publisher_priority,
                        ends_group: false,
                    })
                    .await
                    .unwrap();
                for &(object_id, audio_level) in objects {
                    let object = Object {
                        location: Location {
                            group_id,
                            object_id,
                        },
                        forwarding: ForwardingPreference::Subgroup { subgroup_id },
                        publisher_priority,
                        status: ObjectStatus::Normal,
                        extension_headers: ExtensionHeaders::new(vec![KeyValuePair {
                            key: 0x0C,
                            value: VariantType::Even(audio_level),
                        }]),
                        payload: "frame".into(),
                        ends_group: false,
                    };
                    sender.send_object(&object).await.unwrap();
                }
                sender.close().await.unwrap();
                self.streams += 1;
            }
        }

        async fn done(&self) {
            self.session
                .publisher()
                .publish_done(
                    &self.subscription,
                    PublishDoneCode::TrackEnded,
                    self.streams,
                    String::new(),
                )
                .await
                .unwrap();
        }
    }

    #[derive(Debug, Default)]
    struct Viewed {
        objects: BTreeSet<(u64, u64)>,
        finished: usize,
        reset: usize,
    }

    async fn data_receiver(session: &Session, subscription: &Subscription) -> DataReceiver {
        within(session.subscriber().accept_data_receiver(subscription))
            .await
            .unwrap()
    }

    /// What arrives until the subscription ends, each stream read as it opens:
    /// a reset discards what was not read yet.
    fn view(mut data: DataReceiver) -> tokio::task::JoinHandle<Viewed> {
        tokio::spawn(async move {
            let mut streams = JoinSet::new();
            while let Some(track_data) = data.next().await.unwrap() {
                let TrackData::Subgroup(mut stream) = track_data else {
                    panic!("the publisher sends subgroups only");
                };
                streams.spawn(async move {
                    let mut objects = Vec::new();
                    loop {
                        match stream.receive().await {
                            Ok(Some(Subgroup::Header(_))) => {}
                            Ok(Some(Subgroup::Object(object))) => {
                                objects.push((object.location.group_id, object.location.object_id))
                            }
                            Ok(None) => break (objects, true),
                            Err(_) => break (objects, false),
                        }
                    }
                });
            }
            let mut viewed = Viewed::default();
            for (objects, finished) in streams.join_all().await {
                viewed.objects.extend(objects);
                viewed.finished += usize::from(finished);
                viewed.reset += usize::from(!finished);
            }
            viewed
        })
    }

    fn option(range_filters: RangeFilters) -> SubscribeOption {
        SubscribeOption {
            range_filters,
            ..SubscribeOption::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn each_viewer_receives_what_its_own_filters_pass() {
        // Arrange: beside an unfiltered viewer, one wants keyframes, one audio
        // loud enough with or without the voice bit, one what is important
        let relay = relay();
        let loud = RangeFilters::new(vec![
            RangeFilter::new(
                0,
                FilterTarget::ObjectProperty(0x0C),
                vec![0..=40, 128..=168],
            )
            .unwrap(),
        ])
        .unwrap();
        let important = filters(vec![(0, FilterTarget::PublisherPriority, 0..=127)]);
        let mut sessions = Vec::new();
        for _ in 0..4 {
            sessions.push(connect_draft23_client(&relay).await);
        }
        let (mut publisher, unfiltered) =
            Publisher::connect(&relay, &sessions[0], SubscribeOption::default()).await;
        let mut viewers = vec![view(data_receiver(&sessions[0], &unfiltered).await)];
        for (session, range_filters) in
            sessions[1..]
                .iter()
                .zip([object_ids(0..=0), loud, important])
        {
            let subscription = subscribe_track(session, option(range_filters)).await;
            viewers.push(view(data_receiver(session, &subscription).await));
        }

        // Act
        publisher.send_group(0).await;
        publisher.send_group(1).await;
        publisher.done().await;
        let mut viewed = Vec::new();
        for viewer in viewers {
            viewed.push(within(viewer).await.unwrap());
        }

        // Assert
        let both_groups = |ids: &[u64]| -> BTreeSet<(u64, u64)> {
            (0..2)
                .flat_map(|group_id| ids.iter().map(move |&id| (group_id, id)))
                .collect()
        };
        let got: Vec<_> = viewed
            .iter()
            .map(|viewed| (viewed.objects.clone(), viewed.finished, viewed.reset))
            .collect();
        assert_eq!(
            got,
            vec![
                (whole_groups(0..2), 4, 0),
                (both_groups(&[0]), 2, 0),
                (both_groups(&[0, 2, 4]), 4, 0),
                (both_groups(&[0, 1, 2]), 2, 0),
            ]
        );

        // Act: a FETCH with a filter, then one without
        let mut fetched = Vec::new();
        for range_filters in [object_ids(0..=0), RangeFilters::default()] {
            let mut subscriber = sessions[0].subscriber();
            let handle = within(subscriber.fetch(
                ns(NAMESPACE),
                TrackName::from(TRACK),
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 1,
                    object_id: 0,
                },
                FetchOption {
                    range_filters,
                    ..FetchOption::default()
                },
            ))
            .await
            .unwrap();
            let mut receiver = within(subscriber.accept_fetch_receiver(&handle))
                .await
                .unwrap();
            let mut objects = BTreeSet::new();
            loop {
                match within(receiver.receive()).await.unwrap() {
                    Fetch::Object(object) => {
                        objects.insert((object.location.group_id, object.location.object_id));
                    }
                    Fetch::End => break,
                    other => panic!("unexpected {other:?}"),
                }
            }
            fetched.push(objects);
        }

        // Assert: left out without a marker
        assert_eq!(fetched, vec![both_groups(&[0]), whole_groups(0..2)]);
    }

    /// draft-23 §11.4.2.2: End of Group says the Object before it is the last
    /// one of its Group.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_filtered_fetch_ends_a_group_only_after_its_last_object() {
        // Arrange: subgroup 0 holds Objects 0, 2, 4 and the End of Group 6,
        // subgroup 1 holds 1, 3, 5; a viewer saw all of them through the relay
        let relay = relay();
        let viewer = connect_draft23_client(&relay).await;
        let (publisher, live) =
            Publisher::connect(&relay, &viewer, SubscribeOption::default()).await;
        let viewed = view(data_receiver(&viewer, &live).await);
        for (subgroup_id, object_ids) in [(0, &[0u64, 2, 4, 6][..]), (1, &[1, 3, 5][..])] {
            let mut sender = publisher
                .session
                .publisher()
                .create_stream(&publisher.subscription)
                .next(StreamPriority::NEUTRAL)
                .await
                .unwrap()
                .start(SubgroupStart {
                    group_id: 0,
                    subgroup_id,
                    publisher_priority: 0,
                    ends_group: false,
                })
                .await
                .unwrap();
            for &object_id in object_ids {
                let (status, payload) = match object_id {
                    6 => (ObjectStatus::EndOfGroup, ""),
                    _ => (ObjectStatus::Normal, "frame"),
                };
                let object = Object {
                    location: Location {
                        group_id: 0,
                        object_id,
                    },
                    forwarding: ForwardingPreference::Subgroup { subgroup_id },
                    publisher_priority: 0,
                    status,
                    extension_headers: ExtensionHeaders::default(),
                    payload: payload.into(),
                    ends_group: false,
                };
                sender.send_object(&object).await.unwrap();
            }
            sender.close().await.unwrap();
        }
        let publisher = Publisher {
            streams: 2,
            ..publisher
        };
        publisher.done().await;
        within(viewed).await.unwrap();
        let peer =
            moqt::test_support::RawPeer::connect(relay.port, moqt::Version::Draft23, Some("jwt"))
                .await;
        // LOCATION_FILTER (0x21) of the whole Group 0, then as given
        // SUBGROUP_FILTER (0x25) or OBJECTID_FILTER (0x26), delta encoded
        const WHOLE_GROUP: &[u8] = &[0x21, 0x03, 0, 0, 0];
        // Payload "frame" of the last Object, then End of Group (0x80) or not
        const ENDED: &[u8] = b"frame\x80\x80";
        const OPEN: &[u8] = b"frame";
        let cases: [(&str, u8, &[u8], &[u8]); 4] = [
            ("no filter", 1, &[], ENDED),
            ("Object 5 left out", 2, &[0x04, 3, 0, 0, 0], OPEN),
            ("only Objects 4 to 6", 2, &[0x05, 3, 0, 4, 2], ENDED),
            (
                "Object 5 left out of 4 to 6",
                2,
                &[0x05, 5, 0, 4, 0, 2, 0],
                OPEN,
            ),
        ];

        for (request_id, (name, parameter_count, filter, expected_end)) in
            (0u8..).step_by(2).zip(cases)
        {
            // Act
            let request = [
                &[request_id][..],
                b"\x02\x03APP\x04room\x05video",
                &[parameter_count],
                WHOLE_GROUP,
                filter,
            ]
            .concat();
            let mut fetch = peer.request(0x16, &request).await;
            fetch.response().await;
            let mut stream = peer.accept_data_stream().await;
            stream.header().await;
            let bytes = stream.read_to_end().await.unwrap();

            // Assert
            assert!(bytes.ends_with(expected_end), "{name}: {bytes:02x?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_update_changes_what_the_viewer_receives() {
        // Arrange
        let relay = relay();
        let viewer = connect_draft23_client(&relay).await;
        let (mut publisher, subscription) =
            Publisher::connect(&relay, &viewer, option(object_ids(0..=0))).await;
        let viewed = view(data_receiver(&viewer, &subscription).await);
        publisher.send_group(0).await;

        // Act: the relay answers an update before applying it, so the answer
        // to a second one says the first is in effect
        for _ in 0..2 {
            let remove =
                RangeFilterUpdate::new(vec![RangeFilterChange::Remove(FilterKind::ObjectId)])
                    .unwrap();
            within(
                viewer
                    .subscriber()
                    .update_range_filters(&subscription, remove),
            )
            .await
            .unwrap();
        }
        publisher.send_group(1).await;
        publisher.done().await;

        // Assert
        let viewed = within(viewed).await.unwrap();
        assert!(viewed.objects.contains(&(0, 0)), "got {viewed:?}");
        assert!(
            whole_groups(1..2).is_subset(&viewed.objects),
            "got {viewed:?}"
        );
    }
}
