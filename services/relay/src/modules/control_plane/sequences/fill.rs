use std::sync::Arc;

use moqt::{
    RequestErrorCode, TrackProperties,
    fetch::{FetchParams, Fill, JoinedSubscription, JoiningFetchRefusal},
    object::{DataStreamResetCode, GroupOrder, Location},
};

use super::fetch::Fetch;
use crate::modules::{
    control_plane::{
        control_message_forwarder::ControlMessageForwarder, relay_context::RelayContext,
    },
    domain::{session_id::SessionId, track_key::TrackKey},
    session::{handler::fetch::FetchHandler, running_fetches::RunningFetches},
};

/// draft-23 §3.4: delivers a fill as the FETCH response of its range, taken
/// from the cache or an upstream FETCH like any other.
pub(crate) async fn serve(
    ctx: &RelayContext,
    session_id: SessionId,
    track_key: &TrackKey,
    subscription_request_id: u64,
    fill: Fill,
    running_fetches: &Arc<RunningFetches>,
) {
    let group_order = match fill.group_order {
        GroupOrder::Publisher => ctx
            .directory
            .track_state(track_key)
            .and_then(|track| track.track_properties().group_order())
            .unwrap_or(GroupOrder::Ascending),
        requested => requested,
    };
    let handler = FillFetch {
        track_key: track_key.clone(),
        subscription_request_id,
        fill,
        group_order,
        session_id,
        forwarder: ctx.forwarder.clone(),
    };
    Fetch
        .handle(ctx, session_id, Box::new(handler), running_fetches)
        .await;
}

/// A fill has no request stream: it is accepted by opening its data stream,
/// and refused by resetting that stream.
struct FillFetch {
    track_key: TrackKey,
    subscription_request_id: u64,
    fill: Fill,
    group_order: GroupOrder,
    session_id: SessionId,
    forwarder: ControlMessageForwarder,
}

impl FillFetch {
    async fn reset_stream(&self) -> anyhow::Result<()> {
        let publisher = self
            .forwarder
            .repository
            .lock()
            .await
            .publisher(self.session_id);
        let Some(publisher) = publisher else {
            return Ok(());
        };
        let sender = publisher.new_fetch_sender(self.fill.request_id).await?;
        sender.reset(DataStreamResetCode::InternalError).await
    }
}

#[async_trait::async_trait]
impl FetchHandler for FillFetch {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }

    fn request_id(&self) -> u64 {
        self.fill.request_id
    }

    fn fill_of(&self) -> Option<u64> {
        Some(self.subscription_request_id)
    }

    fn group_order(&self) -> GroupOrder {
        self.group_order
    }

    fn fetch_params(&self) -> FetchParams {
        FetchParams::Standalone {
            track_namespace: self.track_key.track_namespace.clone(),
            track_name: self.track_key.track_name.clone(),
            start_location: self.fill.start_location,
            end_location: self.fill.end_location,
        }
    }

    fn range_filters(&self) -> moqt::subscribe::RangeFilters {
        self.fill.range_filters.clone()
    }

    fn fill_timeout(&self) -> Option<std::time::Duration> {
        self.fill.fill_timeout
    }

    fn marks_unknown_ranges(&self) -> bool {
        true
    }

    fn version(&self) -> moqt::Version {
        moqt::Version::Draft23
    }

    fn understands(&self, _track_properties: &TrackProperties) -> bool {
        true
    }

    fn check_joining(&self, _subscription: JoinedSubscription) -> Result<(), JoiningFetchRefusal> {
        Ok(())
    }

    async fn ok(
        &self,
        _end_of_track: bool,
        _end_location: Location,
        _largest_object: Option<Location>,
        _track_properties: TrackProperties,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn error(
        &self,
        code: RequestErrorCode,
        reason: String,
    ) -> Result<(), moqt::TransportSendError> {
        tracing::warn!(
            session_id = self.session_id,
            request_id = self.fill.request_id,
            track_namespace = %self.track_key.track_namespace,
            track_name = %self.track_key.track_name,
            error_code = ?code,
            error_reason = %reason,
            "resetting fill stream"
        );
        // The refusal travels on the data stream, so the request stream has
        // no send error to report.
        if let Err(error) = self.reset_stream().await {
            tracing::debug!(%error, request_id = self.fill.request_id, "failed to reset fill stream");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use bytes::Bytes;
    use moqt::{
        SessionEvent, Version,
        object::{ContentExists, Location},
        publish::{GroupBoundary, OriginalPublisher, OutgoingObject, PublishDoneCode, Retention},
        test_support::{RawPeer, RawRequestStream},
    };
    use tokio::sync::mpsc;

    use crate::modules::{
        auth::test_support::{
            RunningRelay, app_token, connect_draft23_client, spawn_relay_offering,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        domain::track_key::{TrackKey, TrackName},
        test_support::{
            mock_session::wait_until,
            ns,
            relay_clients::{NAMESPACE, TRACK, TrackPublisher, next_event, publish_namespace},
            within,
        },
    };

    const SUBSCRIBE: u64 = 0x3;
    const SUBSCRIBE_OK: u64 = 0x4;
    const REQUEST_UPDATE: u64 = 0x2;
    const REQUEST_OK: u64 = 0x7;
    const FETCH_HEADER: u64 = 0x5;
    const FETCH: u64 = 0x16;
    const INTERNAL_ERROR: u64 = 0x0;

    /// Request ID 0, "APP/room", "video" (draft-23 §9.6).
    const SUBSCRIBE_HEAD: &[u8] = b"\x00\x02\x03APP\x04room\x05video";
    /// One parameter, FILL_PARAMETERS (0x23) holding one, LOCATION_FILTER
    /// (0x21): Relative Start 1, from the current group.
    const FILL_CURRENT_GROUP: &[u8] = &[1, 0x23, 1, 0x21, 0x01, 1];
    /// The same on a subscription with OBJECTID_FILTER (0x26, a delta of 3)
    /// SetID 0, Object 0 only.
    const FILL_CURRENT_GROUP_KEYFRAME_ONLY: &[u8] = &[2, 0x23, 1, 0x21, 0x01, 1, 3, 3, 0, 0, 0];
    /// FILL_CURRENT_GROUP with a Range from {0, 0} to the end of group 0.
    const FILL_FIRST_GROUP: &[u8] = &[1, 0x23, 1, 0x21, 0x04, 0, 0, 0, 0];
    const NO_PARAMETERS: &[u8] = &[0];

    async fn published(groups: &[&'static [u8]]) -> (RunningRelay, TrackPublisher, RawPeer) {
        published_retaining(Retention::NewestOnly, groups).await
    }

    async fn published_retaining(
        retention: Retention,
        groups: &[&'static [u8]],
    ) -> (RunningRelay, TrackPublisher, RawPeer) {
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[Version::Draft23, Version::Draft18],
        );
        let publisher =
            TrackPublisher::serve_retaining(&relay, OriginalPublisher::default(), retention).await;
        for payload in groups {
            publisher
                .origin
                .write(
                    &ns(NAMESPACE),
                    &TrackName::from(TRACK),
                    OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(payload)),
                )
                .await
                .unwrap();
        }
        let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
        (relay, publisher, peer)
    }

    async fn subscribe(peer: &RawPeer, parameters: &[u8]) -> RawRequestStream {
        let mut request = peer
            .request(SUBSCRIBE, &[SUBSCRIBE_HEAD, parameters].concat())
            .await;
        assert_eq!(request.response().await.0, SUBSCRIBE_OK);
        request
    }

    #[tokio::test]
    async fn a_subscribe_fill_is_fetched_from_upstream() {
        // Arrange
        let (_relay, _publisher, peer) = published(&[b"older", b"current"]).await;

        // Act
        let _subscription = subscribe(&peer, FILL_CURRENT_GROUP).await;
        let mut fill = peer.accept_data_stream().await;
        let header = fill.header().await;
        let objects = fill.read_to_end().await.unwrap();

        // Assert
        assert_eq!(header, (FETCH_HEADER, 0));
        assert!(objects.windows(7).any(|window| window == b"current"));
    }

    #[tokio::test]
    async fn a_subscribe_fill_of_a_paused_track_holds_what_was_published_while_paused() {
        // Arrange: the publisher wrote both groups while the relay asked for none
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[Version::Draft23],
        );
        let session = connect_draft23_client(&relay).await;
        let _publisher = TrackPublisher::on_demand_holding(session, &["older", "current"]).await;
        wait_until(|| {
            relay
                .server
                .directory()
                .track_state(&TrackKey::new(ns(NAMESPACE), TRACK))
                .is_some()
        })
        .await
        .expect("the PUBLISH");
        let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;

        // Act
        let _subscription = subscribe(&peer, FILL_CURRENT_GROUP).await;
        let mut fill = peer.accept_data_stream().await;
        let header = fill.header().await;
        let objects = fill.read_to_end().await.unwrap();

        // Assert
        assert_eq!(header, (FETCH_HEADER, 0));
        assert!(objects.windows(7).any(|window| window == b"current"));
    }

    #[tokio::test]
    async fn an_update_fill_is_delivered_under_the_update_request_id() {
        // Arrange
        let (_relay, _publisher, peer) = published(&[b"current"]).await;
        let mut subscription = subscribe(&peer, NO_PARAMETERS).await;

        // Act: REQUEST_UPDATE with Request ID 2
        subscription
            .send(REQUEST_UPDATE, &[&[2], FILL_CURRENT_GROUP].concat())
            .await;
        let (response, _) = subscription.response().await;
        let mut fill = peer.accept_data_stream().await;
        let header = fill.header().await;
        let objects = fill.read_to_end().await.unwrap();

        // Assert
        assert_eq!(response, REQUEST_OK);
        assert_eq!(header, (FETCH_HEADER, 2));
        assert!(objects.windows(7).any(|window| window == b"current"));
    }

    #[tokio::test]
    async fn a_fill_leaves_out_what_the_subscriptions_filters_do_not_match() {
        // Arrange: object 0 is a keyframe, object 1 is not, and both are retained
        let retention = Retention::For(Duration::from_secs(60));
        let (_relay, publisher, peer) = published_retaining(retention, &[b"keyframe"]).await;
        publisher
            .origin
            .write(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                OutgoingObject::plain(GroupBoundary::Within, Bytes::from_static(b"delta")),
            )
            .await
            .unwrap();

        // Act
        let _subscription = subscribe(&peer, FILL_CURRENT_GROUP_KEYFRAME_ONLY).await;
        let mut fill = peer.accept_data_stream().await;
        fill.header().await;
        let objects = fill.read_to_end().await.unwrap();

        // Assert
        assert!(objects.windows(8).any(|window| window == b"keyframe"));
        assert!(!objects.windows(5).any(|window| window == b"delta"));
    }

    #[tokio::test]
    async fn a_fill_the_publisher_cannot_serve_is_reset() {
        // Arrange: the publisher retains only its current group
        let (_relay, _publisher, peer) = published(&[b"evicted", b"current"]).await;

        // Act
        let _subscription = subscribe(&peer, FILL_FIRST_GROUP).await;
        // A reset may overtake the FETCH_HEADER, so the header is not asserted.
        let mut fill = peer.accept_data_stream().await;

        // Assert
        assert_eq!(fill.read_to_end().await, Err(INTERNAL_ERROR));
    }

    #[tokio::test]
    async fn a_fetch_from_upstream_names_the_largest_object_it_holds() {
        // Arrange: a draft-23 publisher, and nothing cached in the relay
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[Version::Draft23, Version::Draft18],
        );
        let publisher = connect_draft23_client(&relay).await;
        publish_namespace(&publisher, NAMESPACE).await;
        let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
        let largest = Location {
            group_id: 0,
            object_id: 0,
        };

        // Act: LOCATION_FILTER Range {0, 0} to {0, 0}, both included
        let mut fetch = peer
            .request(
                FETCH,
                &[SUBSCRIBE_HEAD, &[1, 0x21, 0x04, 0, 0, 0, 0]].concat(),
            )
            .await;
        let SessionEvent::Fetch(mut upstream) = next_event(&publisher).await else {
            panic!("expected FETCH");
        };
        upstream.largest_object = Some(largest);
        upstream.ok(false, largest.end_after()).await.unwrap();
        let (response, payload) = fetch.response().await;

        // Assert: draft-23 §3.2, one parameter, LARGEST_OBJECT (0x09) {0, 0}
        assert_eq!(response, REQUEST_OK);
        assert_eq!(payload[..4], [1, 0x09, 0, 0]);
    }

    struct HoldingPublisher {
        fetches: mpsc::UnboundedReceiver<u64>,
        cancels: mpsc::UnboundedReceiver<u64>,
    }

    /// Accepts every SUBSCRIBE with Largest Object {0, 3} and answers no FETCH.
    async fn holding_publisher(relay: &RunningRelay) -> HoldingPublisher {
        let publisher = connect_draft23_client(relay).await;
        publish_namespace(&publisher, NAMESPACE).await;
        let (fetch_sender, fetches) = mpsc::unbounded_channel();
        let (cancel_sender, cancels) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut held_fetches = Vec::new();
            let mut held_subscribes = Vec::new();
            while let Ok(event) = publisher.receive_event().await {
                match event {
                    SessionEvent::Subscribe(handler) => {
                        let location = Location {
                            group_id: 0,
                            object_id: 3,
                        };
                        handler
                            .ok(0, ContentExists::True { location })
                            .await
                            .unwrap();
                        held_subscribes.push(handler);
                    }
                    SessionEvent::Fetch(handler) => {
                        let _ = fetch_sender.send(handler.request_id);
                        held_fetches.push(handler);
                    }
                    SessionEvent::FetchCancel(handler) => {
                        let _ = cancel_sender.send(handler.request_id());
                    }
                    _ => {}
                }
            }
        });
        HoldingPublisher { fetches, cancels }
    }

    /// A viewer whose relay holds one publisher that answers no FETCH.
    async fn viewer_of_a_holding_publisher() -> (RunningRelay, HoldingPublisher, RawPeer) {
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[Version::Draft23],
        );
        let publisher = holding_publisher(&relay).await;
        let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
        (relay, publisher, peer)
    }

    async fn next(receiver: &mut mpsc::UnboundedReceiver<u64>) -> u64 {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("the publisher should hear from the relay")
            .expect("the publisher session should stay open")
    }

    #[tokio::test]
    async fn cancelling_a_subscribe_cancels_the_upstream_fetch_of_its_fill() {
        // Arrange
        let (_relay, mut publisher, peer) = viewer_of_a_holding_publisher().await;
        let mut subscription = subscribe(&peer, FILL_CURRENT_GROUP).await;
        let upstream = next(&mut publisher.fetches).await;

        // Act
        subscription.cancel().await;

        // Assert
        assert_eq!(next(&mut publisher.cancels).await, upstream);
    }

    #[tokio::test]
    async fn cancelling_a_subscribe_cancels_the_upstream_fetches_of_its_update_fills() {
        // Arrange: REQUEST_UPDATEs with Request IDs 2 and 4
        let (_relay, mut publisher, peer) = viewer_of_a_holding_publisher().await;
        let mut subscription = subscribe(&peer, NO_PARAMETERS).await;
        let mut upstream = Vec::new();
        for request_id in [2, 4] {
            subscription
                .send(
                    REQUEST_UPDATE,
                    &[&[request_id], FILL_CURRENT_GROUP].concat(),
                )
                .await;
            assert_eq!(subscription.response().await.0, REQUEST_OK);
            upstream.push(next(&mut publisher.fetches).await);
        }

        // Act
        subscription.cancel().await;

        // Assert
        let mut cancelled = vec![
            next(&mut publisher.cancels).await,
            next(&mut publisher.cancels).await,
        ];
        cancelled.sort_unstable();
        upstream.sort_unstable();
        assert_eq!(cancelled, upstream);
    }

    #[tokio::test]
    async fn a_leaving_session_cancels_the_upstream_fetch_of_its_fill() {
        // Arrange
        let (_relay, mut publisher, peer) = viewer_of_a_holding_publisher().await;
        let subscription = subscribe(&peer, FILL_CURRENT_GROUP).await;
        let upstream = next(&mut publisher.fetches).await;

        // Act
        drop(subscription);
        drop(peer);

        // Assert
        assert_eq!(next(&mut publisher.cancels).await, upstream);
    }

    const PUBLISH_DONE: u64 = 0xB;

    /// A draft-23 publisher driven by the test, and a viewer whose SUBSCRIBE
    /// with `parameters` the relay carried to it.
    struct Subscribed {
        _relay: RunningRelay,
        publisher: moqt::Session,
        subscription: moqt::Subscription,
        _peer: RawPeer,
        viewer: RawRequestStream,
    }

    async fn subscribed_through_the_relay(parameters: &[u8]) -> Subscribed {
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[Version::Draft23],
        );
        let publisher = connect_draft23_client(&relay).await;
        publish_namespace(&publisher, NAMESPACE).await;
        let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
        let mut viewer = peer
            .request(SUBSCRIBE, &[SUBSCRIBE_HEAD, parameters].concat())
            .await;
        let SessionEvent::Subscribe(handler) = next_event(&publisher).await else {
            panic!("expected SUBSCRIBE");
        };
        let location = Location {
            group_id: 0,
            object_id: 3,
        };
        let alias = handler
            .ok(0, ContentExists::True { location })
            .await
            .unwrap();
        assert_eq!(viewer.response().await.0, SUBSCRIBE_OK);
        Subscribed {
            _relay: relay,
            publisher,
            subscription: handler.into_subscription(alias),
            _peer: peer,
            viewer,
        }
    }

    async fn end_track(publisher: &moqt::Session, subscription: &moqt::Subscription) {
        publisher
            .publisher()
            .publish_done(subscription, PublishDoneCode::TrackEnded, 0, String::new())
            .await
            .unwrap();
    }

    /// PUBLISH_DONE's Stream Count, after its Status Code.
    async fn stream_count(viewer: &mut RawRequestStream) -> u8 {
        let (message_type, payload) = viewer.response().await;
        assert_eq!(message_type, PUBLISH_DONE);
        payload[1]
    }

    #[tokio::test]
    async fn publish_done_waits_for_a_running_fill_and_counts_its_stream() {
        // Arrange: the publisher holds the fill's FETCH
        let mut track = subscribed_through_the_relay(FILL_CURRENT_GROUP).await;
        let SessionEvent::Fetch(fetch) = next_event(&track.publisher).await else {
            panic!("expected FETCH");
        };

        // Act: the publisher ends the track, then refuses the FETCH
        end_track(&track.publisher, &track.subscription).await;
        let early = tokio::time::timeout(Duration::from_secs(1), track.viewer.response()).await;
        fetch
            .error(moqt::RequestErrorCode::InternalError, "gone".to_string())
            .await
            .unwrap();

        // Assert: draft-23 §9.9; the fill's reset stream is counted
        assert!(early.is_err(), "PUBLISH_DONE did not wait: {early:?}");
        assert_eq!(stream_count(&mut track.viewer).await, 1);
    }

    #[tokio::test]
    async fn publish_done_counts_a_finished_fill() {
        // Arrange
        let (_relay, publisher, peer) = published(&[b"current"]).await;
        let mut subscription = subscribe(&peer, FILL_CURRENT_GROUP).await;
        let mut fill = peer.accept_data_stream().await;
        fill.header().await;
        fill.read_to_end().await.unwrap();

        // Act
        publisher
            .origin
            .end_track(&ns(NAMESPACE), &TrackName::from(TRACK))
            .await
            .unwrap();

        // Assert
        assert_eq!(stream_count(&mut subscription).await, 1);
    }

    #[tokio::test]
    async fn publish_done_counts_a_fill_asked_with_an_update() {
        // Arrange
        let (_relay, publisher, peer) = published(&[b"current"]).await;
        let mut subscription = subscribe(&peer, NO_PARAMETERS).await;
        subscription
            .send(REQUEST_UPDATE, &[&[2], FILL_CURRENT_GROUP].concat())
            .await;
        assert_eq!(subscription.response().await.0, REQUEST_OK);
        let mut fill = peer.accept_data_stream().await;
        fill.header().await;
        fill.read_to_end().await.unwrap();

        // Act
        publisher
            .origin
            .end_track(&ns(NAMESPACE), &TrackName::from(TRACK))
            .await
            .unwrap();

        // Assert
        assert_eq!(stream_count(&mut subscription).await, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_update_fill_resuming_a_paused_track_holds_what_was_published_while_paused() {
        // Arrange: PAUSED = 1, then a group the relay asks nobody for
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[Version::Draft23],
        );
        let session = connect_draft23_client(&relay).await;
        let mut publisher = TrackPublisher::on_demand_holding(session, &["older", "current"]).await;
        wait_until(|| {
            relay
                .server
                .directory()
                .track_state(&TrackKey::new(ns(NAMESPACE), TRACK))
                .is_some()
        })
        .await
        .expect("the PUBLISH");
        let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
        let mut subscription = subscribe(&peer, &[1, 0x11, 1]).await;
        let (namespace, track) = (ns(NAMESPACE), TrackName::from(TRACK));
        publisher
            .origin
            .write_group(&namespace, &track, Bytes::from_static(b"missed"))
            .await
            .unwrap();

        // Act: PAUSED = 0, with a fill of the current group
        subscription
            .send(REQUEST_UPDATE, &[2, 2, 0x11, 0, 0x12, 1, 0x21, 0x01, 1])
            .await;
        let (response, _) = subscription.response().await;
        publisher.demand(true).await;
        publisher
            .origin
            .write_group(&namespace, &track, Bytes::from_static(b"live"))
            .await
            .unwrap();
        let mut received = Vec::new();
        for _ in 0..2 {
            let mut stream = peer.accept_data_stream().await;
            stream.header().await;
            received.extend(stream.read_to_end().await.unwrap());
        }

        // Assert
        assert_eq!(response, REQUEST_OK);
        for payload in [&b"missed"[..], b"live"] {
            let copies = received
                .windows(payload.len())
                .filter(|window| window == &payload)
                .count();
            assert_eq!(copies, 1, "{received:?}");
        }
    }

    /// LOCATION_FILTER Range group 0 on the SUBSCRIBE and in its fill.
    const FIRST_GROUP_ONLY: &[u8] = &[2, 0x21, 0x03, 0, 0, 0, 2, 1, 0x21, 0x03, 0, 0, 0];

    #[tokio::test]
    async fn a_fill_of_a_subscription_past_its_end_group_is_delivered() {
        // Arrange: the subscription's range ended before it began
        let retention = Retention::For(Duration::from_secs(60));
        let (_relay, _publisher, peer) =
            published_retaining(retention, &[b"first", b"current"]).await;

        // Act: the egress ends the subscription as the fill starts, so repeat
        let mut results = Vec::new();
        for _ in 0..10 {
            let peer = RawPeer::connect(_relay.port, Version::Draft23, Some("jwt")).await;
            let _subscription = subscribe(&peer, FIRST_GROUP_ONLY).await;
            let mut fill = peer.accept_data_stream().await;
            results.push(
                fill.read_to_end()
                    .await
                    .map(|objects| objects.windows(5).any(|window| window == b"first")),
            );
        }
        drop(peer);

        // Assert
        assert!(
            results.iter().all(|result| *result == Ok(true)),
            "{results:?}"
        );
    }

    /// Starts the track's next group, which ends a subscription to its first
    /// one. Dropping the returned stream would reset it.
    async fn start_group_1(track: &Subscribed) -> impl Sized + use<> {
        let mut sender = track
            .publisher
            .publisher()
            .create_stream(&track.subscription)
            .next(moqt::object::StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(moqt::object::SubgroupStart {
                group_id: 1,
                subgroup_id: 0,
                publisher_priority: 128,
                ends_group: false,
            })
            .await
            .unwrap();
        sender
            .send_object(&moqt::object::Object {
                location: Location {
                    group_id: 1,
                    object_id: 0,
                },
                forwarding: moqt::object::ForwardingPreference::Subgroup { subgroup_id: 0 },
                publisher_priority: 128,
                status: moqt::object::ObjectStatus::Normal,
                extension_headers: Default::default(),
                payload: "live".into(),
                ends_group: false,
            })
            .await
            .unwrap();
        sender
    }

    async fn fetch_cancelled(publisher: &moqt::Session) {
        loop {
            if let SessionEvent::FetchCancel(_) = publisher.receive_event().await.unwrap() {
                return;
            }
        }
    }

    #[tokio::test]
    async fn a_running_fill_outlives_the_end_group_until_the_viewer_leaves() {
        // Arrange: the publisher holds the fill's FETCH
        let track = subscribed_through_the_relay(FIRST_GROUP_ONLY).await;
        let SessionEvent::Fetch(_fetch) = next_event(&track.publisher).await else {
            panic!("expected FETCH");
        };

        // Act
        let _group = start_group_1(&track).await;
        let cancelled_by_the_end_group =
            tokio::time::timeout(Duration::from_secs(1), fetch_cancelled(&track.publisher)).await;
        drop(track.viewer);
        drop(track._peer);

        // Assert: draft-23 §3.4.1 resets fills only of a cancelled subscription
        assert!(cancelled_by_the_end_group.is_err());
        within(fetch_cancelled(&track.publisher)).await;
    }

    #[tokio::test]
    async fn a_fill_whose_publisher_leaves_is_reset() {
        // Arrange: the publisher holds the fill's FETCH
        let mut track = subscribed_through_the_relay(FILL_CURRENT_GROUP).await;
        let SessionEvent::Fetch(_fetch) = next_event(&track.publisher).await else {
            panic!("expected FETCH");
        };

        // Act
        track.publisher.close().await;
        let mut fill = track._peer.accept_data_stream().await;

        // Assert
        assert_eq!(fill.read_to_end().await, Err(INTERNAL_ERROR));
        assert_eq!(stream_count(&mut track.viewer).await, 1);
    }
}
