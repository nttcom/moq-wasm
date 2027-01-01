//! Publishers that do not answer, or answer late.

use super::*;
use crate::modules::cascading::route_registry::RelayInfo;
use crate::modules::domain::request_key::{DownstreamRequestKey, UpstreamRequestKey};

#[tokio::test(start_paused = true)]
async fn a_viewer_is_served_by_another_relay_while_a_publisher_stays_silent() {
    // Arrange: a client publisher is asked for a track its upstream relay
    // feeds, and answers only with moqt's response timeout
    let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
    let timeout = Arc::new(Notify::new());
    let (session, silent) =
        recorded_session_refusing_subscribe_after(timeout.clone(), RequestErrorCode::Timeout);
    relay
        .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
        .await;
    let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
    subscribe_publishers(
        &relay.ctx,
        &entry,
        VIEWER_SESSION,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Session(CLIENT_PUBLISHER_SESSION),
            PublisherMatch::Exact,
        )],
        None,
    );
    wait_for_subscribe(&silent).await;
    let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay.publish_on_relay_b(session).await;

    // Act
    relay.lose_publisher().await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    timeout.notify_one();
    settle().await;

    // Assert
    assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    relay.wait_for_producer(RELAY_B_SESSION).await;
    assert_eq!(silent.subscribed_track_names(), ["track"]);
}

#[tokio::test(start_paused = true)]
async fn a_viewer_joining_a_relays_wait_on_a_silent_publisher_is_served_by_another_relay() {
    // Arrange: a relay's SUBSCRIBE asks the silent client publisher only,
    // while relay A has the publisher
    let (ctx, relay) = relay_without_a_track().await;
    let timeout = Arc::new(Notify::new());
    let (session, silent) =
        recorded_session_refusing_subscribe_after(timeout.clone(), RequestErrorCode::Timeout);
    relay
        .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
        .await;
    ctx.namespaces.state().publish(
        UpstreamRequestKey::new(CLIENT_PUBLISHER_SESSION, 0),
        SessionPeer::Client,
        &ns("ns"),
    );
    let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay.publish_on_relay_a(session).await;
    let SubscribeStep::Waiting(_relay_subscribe, _wait) = Subscribe
        .begin(
            &ctx,
            RELAY_CONSUMER_SESSION,
            Box::new(MockSubscribeHandler::default()),
        )
        .await
    else {
        panic!("the relay's SUBSCRIBE should wait for the track's creation");
    };
    wait_for_subscribe(&silent).await;

    // Act
    let (handler, answered) = view(&ctx);
    tokio::time::sleep(Duration::from_secs(10)).await;
    timeout.notify_one();

    // Assert
    assert_eq!(within(answered).await.unwrap(), None);
    assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
    assert_eq!(silent.subscribed_track_names(), ["track"]);
}

/// A client publisher of the namespace that answers once `answer` says so.
async fn late_publisher(
    ctx: &RelayContext,
    relay: &Relay,
    answer: Arc<Notify>,
) -> RecordedControlMessages {
    let (session, recorded) = recorded_session_answering_subscribe_after(answer);
    relay
        .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
        .await;
    ctx.namespaces.state().publish(
        UpstreamRequestKey::new(CLIENT_PUBLISHER_SESSION, 0),
        SessionPeer::Client,
        &ns("ns"),
    );
    recorded
}

#[tokio::test(start_paused = true)]
async fn a_viewer_is_served_by_a_publisher_that_answers_after_patience() {
    // Arrange
    let (ctx, relay) = relay_without_a_track().await;
    let answer = Arc::new(Notify::new());
    let publisher = late_publisher(&ctx, &relay, answer.clone()).await;
    let (handler, answered) = view(&ctx);
    wait_for_subscribe(&publisher).await;

    // Act
    tokio::time::sleep(PATIENCE * 2).await;
    answer.notify_one();

    // Assert
    assert_eq!(within(answered).await.unwrap(), None);
    assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_late_answer_nobody_needs_is_unsubscribed_and_leaves_no_track() {
    // Arrange: the viewer gives up after the SUBSCRIBE became overdue
    let (ctx, relay) = relay_without_a_track().await;
    let answer = Arc::new(Notify::new());
    let publisher = late_publisher(&ctx, &relay, answer.clone()).await;
    let SubscribeStep::Waiting(pending, _wait) = Subscribe
        .begin(
            &ctx,
            VIEWER_SESSION,
            Box::new(MockSubscribeHandler::default()),
        )
        .await
    else {
        panic!("the SUBSCRIBE should wait for the track's creation");
    };
    wait_for_subscribe(&publisher).await;
    tokio::time::sleep(PATIENCE * 2).await;

    // Act
    pending.cancel(&ctx).await;
    answer.notify_one();

    // Assert
    assert!(!ctx.directory.has_track(&track_key()));
    wait_until(|| !publisher.unsubscribed_request_ids().is_empty())
        .await
        .expect("the late SUBSCRIBE_OK should be unsubscribed");
}

#[tokio::test(start_paused = true)]
async fn a_relay_waits_for_a_publisher_that_answers_after_patience() {
    // Arrange
    let (ctx, relay) = relay_without_a_track().await;
    let answer_gate = Arc::new(Notify::new());
    let publisher = late_publisher(&ctx, &relay, answer_gate.clone()).await;
    let handler = MockSubscribeHandler::default();
    let answered = tokio::spawn(answer(ctx.clone(), RELAY_CONSUMER_SESSION, handler.clone()));
    wait_for_subscribe(&publisher).await;

    // Act
    tokio::time::sleep(Duration::from_secs(3)).await;
    answer_gate.notify_one();

    // Assert
    assert_eq!(within(answered).await.unwrap(), None);
    assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
    assert_eq!(publisher.subscribed_track_names(), ["track"]);
}

async fn publish_on_relay_a_refusing_late(relay: &Relay) -> (Arc<Notify>, RecordedControlMessages) {
    let refusal = Arc::new(Notify::new());
    let (session, relay_a) = recorded_session_refusing_subscribe_after(
        refusal.clone(),
        RequestErrorCode::TrackDoesNotExist,
    );
    relay.publish_on_relay_a(session).await;
    let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay
        .connect_relay("relay-b", RELAY_B_SESSION, session)
        .await;
    (refusal, relay_a)
}

#[tokio::test(start_paused = true)]
async fn a_new_viewer_refused_late_is_served_by_the_relay_the_publisher_moved_to() {
    // Arrange
    let (ctx, relay) = relay_without_a_track().await;
    let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
    let (handler, answered) = view(&ctx);

    // Act: the publisher moves once relay A is overdue and the lookup found
    // nobody else, then relay A refuses
    wait_for_subscribe(&relay_a).await;
    tokio::time::sleep(PATIENCE + Duration::from_secs(1)).await;
    relay.move_publisher_from_relay_a_to_b();
    tokio::time::sleep(Duration::from_secs(1)).await;
    refusal.notify_one();

    // Assert
    assert_eq!(within(answered).await.unwrap(), None);
    assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
    assert_eq!(relay_a.subscribed_track_names(), ["track"]);
}

#[tokio::test(start_paused = true)]
async fn a_viewer_of_a_lost_publisher_refused_late_is_served_by_the_relay_it_moved_to() {
    // Arrange
    let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
    let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
    relay.lose_publisher().await;

    // Act: the publisher moves once relay A is overdue and the lookup found
    // nobody else, then relay A refuses
    wait_for_subscribe(&relay_a).await;
    tokio::time::sleep(PATIENCE + Duration::from_secs(1)).await;
    relay.move_publisher_from_relay_a_to_b();
    tokio::time::sleep(Duration::from_secs(1)).await;
    refusal.notify_one();

    // Assert
    relay.wait_for_producer(RELAY_B_SESSION).await;
    assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test(start_paused = true)]
async fn viewers_arriving_while_a_publisher_is_silent_are_served_once_it_refuses() {
    // Arrange: relay A is asked and overdue, and the lookup finds nobody else
    let (ctx, relay) = relay_without_a_track().await;
    let later_viewers: [SessionId; 2] = [SessionId::new(7), SessionId::new(8)];
    for session_id in later_viewers {
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect(session_id, SessionPeer::Client, session)
            .await;
    }
    let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
    let mut viewers = vec![view(&ctx).1];
    wait_for_subscribe(&relay_a).await;
    tokio::time::sleep(PATIENCE + Duration::from_secs(1)).await;

    // Act: two more viewers subscribe in turn, the publisher moves to relay
    // B and relay A refuses
    for session_id in later_viewers {
        let handler = MockSubscribeHandler::default();
        viewers.push(tokio::spawn(answer(ctx.clone(), session_id, handler)));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    relay.move_publisher_from_relay_a_to_b();
    refusal.notify_one();

    // Assert
    for viewer in viewers {
        assert_eq!(within(viewer).await.unwrap(), None);
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_group_request_no_upstream_subscribe_carried_is_not_outstanding() {
    // Arrange: the only publisher was asked without one and is overdue
    const LATER_VIEWER: SessionId = SessionId::new(7);
    let (ctx, relay) = relay_without_a_track().await;
    let publisher = late_publisher(&ctx, &relay, Arc::default()).await;
    let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay
        .connect(LATER_VIEWER, SessionPeer::Client, session)
        .await;
    let (_handler, _answered) = view(&ctx);
    wait_for_subscribe(&publisher).await;
    tokio::time::sleep(PATIENCE * 2).await;

    // Act: the next viewer asks for a new group, and its lookup finds nobody
    // to subscribe to
    let handler = MockSubscribeHandler {
        new_group_request: Some(0),
        ..MockSubscribeHandler::default()
    };
    let SubscribeStep::Waiting(_pending, _wait) =
        Subscribe.begin(&ctx, LATER_VIEWER, Box::new(handler)).await
    else {
        panic!("the SUBSCRIBE should wait for the track's creation");
    };
    settle().await;

    // Assert: the relay still sends it once a publisher can be asked
    let mut track = ctx.directory.upstream_tracks.get_mut(&track_key()).unwrap();
    assert!(track.new_group_requests.admit(0, None));
}

/// A relay consumer alone on a track whose publisher left while another
/// client publisher, asked before, has not answered.
async fn only_a_relay_left_with_a_silent_publisher() -> (
    Relay,
    oneshot::Receiver<PublishDoneReason>,
    Arc<Notify>,
    RecordedControlMessages,
) {
    let relay = Relay::watching(track_key(), SessionPeer::Client).await;
    let consumer = subscribe(
        &relay.ctx,
        &relay.track_key,
        RELAY_CONSUMER_SESSION,
        SessionPeer::Relay,
    );
    let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay
        .connect(RELAY_CONSUMER_SESSION, SessionPeer::Relay, session)
        .await;
    let answer = Arc::new(Notify::new());
    let (session, publisher) = recorded_session_answering_subscribe_after(answer.clone());
    publish_from_client(&relay, CLIENT_PUBLISHER_SESSION, session).await;
    let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
    subscribe_publishers(
        &relay.ctx,
        &entry,
        VIEWER_SESSION,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Session(CLIENT_PUBLISHER_SESSION),
            PublisherMatch::Exact,
        )],
        None,
    );
    wait_for_subscribe(&publisher).await;
    relay
        .ctx
        .directory
        .remove_downstream_subscription(DownstreamRequestKey::new(VIEWER_SESSION, SUBSCRIBE_ID));
    relay.lose_publisher().await;
    (relay, consumer, answer, publisher)
}

#[tokio::test(start_paused = true)]
async fn a_relay_that_comes_back_waits_for_the_overdue_publisher_already_asked() {
    // Arrange
    let (relay, mut consumer, answer_gate, publisher) =
        only_a_relay_left_with_a_silent_publisher().await;
    tokio::time::sleep(PATIENCE * 2).await;
    assert_eq!(
        consumer.try_recv(),
        Ok(PublishDoneReason::publisher_session_closed())
    );

    // Act
    let handler = MockSubscribeHandler::default();
    let answered = tokio::spawn(answer(
        relay.ctx.clone(),
        RELAY_CONSUMER_SESSION,
        handler.clone(),
    ));
    settle().await;
    answer_gate.notify_one();

    // Assert
    assert_eq!(within(answered).await.unwrap(), None);
    assert_eq!(publisher.subscribed_track_names(), ["track"]);
}

#[tokio::test(start_paused = true)]
async fn an_answer_nobody_waits_for_is_unsubscribed_and_the_track_goes() {
    // Arrange
    let (relay, _consumer, answer_gate, publisher) =
        only_a_relay_left_with_a_silent_publisher().await;
    tokio::time::sleep(PATIENCE * 2).await;

    // Act
    answer_gate.notify_one();

    // Assert
    relay.wait_for_track_end().await;
    wait_until(|| !publisher.unsubscribed_request_ids().is_empty())
        .await
        .expect("the upstream subscription nobody wants should be unsubscribed");
}

/// Connects relay `id`, which answers the SUBSCRIBE once the publisher reached
/// it; `list` puts it in the route registry.
async fn connect_unlisted_relay(
    relay: &Relay,
    id: &str,
    session_id: SessionId,
) -> RecordedControlMessages {
    let (session, recorded) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay.connect_relay(id, session_id, session).await;
    recorded
}

fn list(relay: &Relay, id: &str) {
    relay.registry.add_namespace_publisher_relay(&ns("ns"), id);
}

#[tokio::test(start_paused = true)]
async fn a_watched_track_survives_a_silent_relay_and_one_that_refuses_at_once() {
    // Arrange: relay A does not answer, relay C refuses
    let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
    let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
    let (session, _) = recorded_session_refusing_subscribe(RequestErrorCode::TrackDoesNotExist);
    relay
        .connect_relay("relay-c", RELAY_C_SESSION, session)
        .await;
    list(&relay, "relay-c");
    relay.lose_publisher().await;
    wait_for_subscribe(&relay_a).await;

    // Act: the publisher moves to relay B once relay A is overdue, then relay A
    // refuses
    tokio::time::sleep(PATIENCE + Duration::from_secs(1)).await;
    list(&relay, "relay-b");
    refusal.notify_one();

    // Assert
    relay.wait_for_producer(RELAY_B_SESSION).await;
    assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test(start_paused = true)]
async fn a_watched_track_survives_a_relay_that_refuses_slowly_until_it_has_the_publisher() {
    // Arrange: relay A refuses 5 s after each SUBSCRIBE until it has the
    // publisher, from 8.5 s
    let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
    let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
    relay.lose_publisher().await;
    wait_for_subscribe(&relay_a).await;

    // Act
    tokio::time::sleep(Duration::from_secs(5)).await;
    refusal.notify_one();
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay
        .connect_relay("relay-a", RELAY_A_SESSION, session)
        .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    refusal.notify_one();

    // Assert
    relay.wait_for_producer(RELAY_A_SESSION).await;
    assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test(start_paused = true)]
async fn viewers_that_keep_arriving_do_not_postpone_the_refusal_of_the_first() {
    // Arrange: the only publisher refuses; each step of a lookup takes a tick
    let (ctx, relay) = relay_without_a_track().await;
    let (session, relay_a) =
        recorded_session_refusing_subscribe(RequestErrorCode::TrackDoesNotExist);
    relay.publish_on_relay_a(session).await;
    ctx.directory.steps.hold();
    let (_handler, first) = view(&ctx);

    // Act: another viewer arrives at every tick
    for _ in 0..100 {
        if first.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        let _later = view(&ctx);
        settle().await;
        for (task, _) in ctx.directory.steps.held() {
            ctx.directory.steps.release(task);
        }
    }

    // Assert
    assert!(first.is_finished(), "the first viewer is still waiting");
    assert_eq!(relay_a.subscribed_track_names(), ["track"]);
}

/// Relay A is asked and stays silent; relay B appears, is asked once relay A
/// is overdue and stays silent too; their SUBSCRIBEs time out at 10 s and 12 s,
/// and the publisher is on relay C from 10.5 s. Pauses the clock.
async fn two_silent_relays_then_one_that_has_the_publisher(
    relay: &Relay,
) -> RecordedControlMessages {
    tokio::time::pause();
    let a_timeout = Arc::new(Notify::new());
    let (session, relay_a) =
        recorded_session_refusing_subscribe_after(a_timeout.clone(), RequestErrorCode::Timeout);
    relay.publish_on_relay_a(session).await;
    let b_timeout = Arc::new(Notify::new());
    let (session, relay_b) =
        recorded_session_refusing_subscribe_after(b_timeout.clone(), RequestErrorCode::Timeout);
    relay
        .connect_relay("relay-b", RELAY_B_SESSION, session)
        .await;
    let relay_c = connect_unlisted_relay(relay, "relay-c", RELAY_C_SESSION).await;
    let registry = relay.registry.clone();
    tokio::spawn(async move {
        wait_for_subscribe(&relay_a).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        registry.add_namespace_publisher_relay(&ns("ns"), "relay-b");
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(relay_b.subscribed_track_names(), ["track"]);
        tokio::time::sleep(Duration::from_millis(7500)).await;
        a_timeout.notify_one();
        tokio::time::sleep(Duration::from_millis(500)).await;
        registry.remove_namespace_publisher_relay(&ns("ns"), "relay-a");
        registry.remove_namespace_publisher_relay(&ns("ns"), "relay-b");
        registry.add_namespace_publisher_relay(&ns("ns"), "relay-c");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        b_timeout.notify_one();
    });
    relay_c
}

#[tokio::test]
async fn a_new_viewer_behind_two_silent_publishers_is_served_by_the_next() {
    // Arrange
    let (ctx, relay) = relay_without_a_track().await;
    let relay_c = two_silent_relays_then_one_that_has_the_publisher(&relay).await;

    // Act
    let (_handler, answered) = view(&ctx);
    let failure = answered.await.unwrap();

    // Assert
    assert_eq!(failure, None);
    assert_eq!(relay_c.subscribed_track_names(), ["track"]);
}

#[tokio::test]
async fn a_watched_track_behind_two_silent_publishers_survives() {
    // Arrange
    let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
    let _relay_c = two_silent_relays_then_one_that_has_the_publisher(&relay).await;

    // Act
    relay.lose_publisher().await;
    tokio::time::sleep(Duration::from_secs(13)).await;

    // Assert
    relay.wait_for_producer(RELAY_C_SESSION).await;
    assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test(start_paused = true)]
async fn a_relay_consumer_of_an_ended_track_is_told_why_once_the_attempt_is_overdue() {
    // Arrange: an unanswered SUBSCRIBE keeps a track whose publisher ended it
    let relay = Relay::watching(track_key(), SessionPeer::Client).await;
    let mut consumer = subscribe(
        &relay.ctx,
        &relay.track_key,
        RELAY_CONSUMER_SESSION,
        SessionPeer::Relay,
    );
    let (session, publisher) = recorded_session_answering_subscribe_after(Arc::default());
    publish_from_client(&relay, CLIENT_PUBLISHER_SESSION, session).await;
    let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
    subscribe_publishers(
        &relay.ctx,
        &entry,
        VIEWER_SESSION,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Session(CLIENT_PUBLISHER_SESSION),
            PublisherMatch::Exact,
        )],
        None,
    );
    wait_for_subscribe(&publisher).await;
    let track_ended = PublishDoneReason {
        status_code: PublishDoneCode::TrackEnded,
        error_reason: "track ended".to_string(),
    };
    relay.end_publisher(track_ended.clone()).await;
    assert_eq!(consumer.try_recv(), Err(TryRecvError::Empty));

    // Act
    tokio::time::sleep(PATIENCE * 2).await;

    // Assert
    assert_eq!(consumer.try_recv(), Ok(track_ended));
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_subscribe_to_a_relay_keeps_no_relay_consumer() {
    // Arrange: another relay is asked while a client publisher feeds the track
    let relay = Relay::watching(track_key(), SessionPeer::Client).await;
    let mut consumer = subscribe(
        &relay.ctx,
        &relay.track_key,
        RELAY_CONSUMER_SESSION,
        SessionPeer::Relay,
    );
    let (session, relay_b) = recorded_session_answering_subscribe_after(Arc::default());
    relay
        .connect_relay("relay-b", RELAY_B_SESSION, session)
        .await;
    let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
    subscribe_publishers(
        &relay.ctx,
        &entry,
        VIEWER_SESSION,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Relay(RelayInfo {
                relay_id: "relay-b".to_string(),
                host: "relay-b".to_string(),
                port: 4434,
            }),
            PublisherMatch::Exact,
        )],
        None,
    );
    wait_for_subscribe(&relay_b).await;
    let track_ended = PublishDoneReason {
        status_code: PublishDoneCode::TrackEnded,
        error_reason: "track ended".to_string(),
    };

    // Act
    relay.end_publisher(track_ended.clone()).await;

    // Assert
    assert_eq!(consumer.try_recv(), Ok(track_ended));
}

/// A viewer asking for a new group, whose publisher moves from relay A to
/// relay B, which supports dynamic groups, while relay A is asked.
async fn view_asking_for_a_new_group_after_relay_a(
    answer_a: Box<dyn Session>,
    relay_a: RecordedControlMessages,
    refusal: Option<Arc<Notify>>,
) -> RecordedControlMessages {
    let (ctx, relay) = relay_without_a_track().await;
    relay.publish_on_relay_a(answer_a).await;
    let (session, relay_b) = recorded_session_with_dynamic_groups();
    relay
        .connect_relay("relay-b", RELAY_B_SESSION, session)
        .await;
    let handler = MockSubscribeHandler {
        new_group_request: Some(0),
        ..MockSubscribeHandler::default()
    };
    let answered = tokio::spawn(answer(ctx.clone(), VIEWER_SESSION, handler.clone()));
    wait_for_subscribe(&relay_a).await;
    relay.move_publisher_from_relay_a_to_b();
    if let Some(refusal) = refusal {
        refusal.notify_one();
    }
    assert_eq!(answered.await.unwrap(), None);
    settle().await;
    relay_b
}

#[tokio::test(start_paused = true)]
async fn a_new_group_request_reaches_the_relay_asked_after_a_refusal() {
    // Arrange
    let refusal = Arc::new(Notify::new());
    let (session, relay_a) = recorded_session_refusing_subscribe_after(
        refusal.clone(),
        RequestErrorCode::TrackDoesNotExist,
    );

    // Act
    let relay_b = view_asking_for_a_new_group_after_relay_a(session, relay_a, Some(refusal)).await;

    // Assert: in a REQUEST_UPDATE, as the lookup's SUBSCRIBE carries none
    assert_eq!(relay_b.new_group_requests(), [0]);
}

#[tokio::test(start_paused = true)]
async fn a_new_group_request_reaches_the_relay_asked_while_another_is_overdue() {
    // Arrange
    let (session, relay_a) = recorded_session_answering_subscribe_after(Arc::default());

    // Act
    let relay_b = view_asking_for_a_new_group_after_relay_a(session, relay_a, None).await;

    // Assert
    assert_eq!(relay_b.new_group_requests(), [0]);
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_sent_before_the_loss_is_not_one_of_the_viewers_three() {
    // Arrange: a client publisher was asked, as after GOAWAY, and is overdue
    let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
    let refusal = Arc::new(Notify::new());
    let (session, publisher) = recorded_session_refusing_subscribe_after(
        refusal.clone(),
        RequestErrorCode::TrackDoesNotExist,
    );
    relay
        .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
        .await;
    relay.ctx.namespaces.state().publish(
        UpstreamRequestKey::new(CLIENT_PUBLISHER_SESSION, 0),
        SessionPeer::Client,
        &ns("ns"),
    );
    let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
    subscribe_publishers(
        &relay.ctx,
        &entry,
        VIEWER_SESSION,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Session(CLIENT_PUBLISHER_SESSION),
            PublisherMatch::Exact,
        )],
        None,
    );
    wait_for_subscribe(&publisher).await;
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Act: it refuses that SUBSCRIBE and the two next ones
    relay.lose_publisher().await;
    for _ in 0..3 {
        settle().await;
        refusal.notify_one();
    }
    settle().await;

    // Assert: it is asked a third time since the loss, and then given up on
    assert_eq!(publisher.subscribed_track_names().len(), 4);
    assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    refusal.notify_one();
    settle().await;
    assert_ne!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(publisher.subscribed_track_names().len(), 4);
}

const LATER_VIEWER_SESSION: SessionId = SessionId::new(7);

/// A watched track whose publisher was sent a NEW_GROUP_REQUEST at
/// `largest_group`, and a viewer that has not subscribed yet.
async fn watched_after_a_new_group_request(largest_group: Option<u64>) -> Relay {
    let relay = Relay::watching(track_key(), SessionPeer::Relay).await;
    let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
    relay
        .connect(LATER_VIEWER_SESSION, SessionPeer::Client, session)
        .await;
    let mut track = relay
        .ctx
        .directory
        .upstream_tracks
        .get_mut(&relay.track_key)
        .unwrap();
    assert!(track.new_group_requests.admit(0, largest_group));
    drop(track);
    relay
}

async fn view_later_asking_for_a_new_group(relay: &Relay) {
    let handler = MockSubscribeHandler {
        new_group_request: Some(0),
        ..MockSubscribeHandler::default()
    };
    let answered = answer(relay.ctx.clone(), LATER_VIEWER_SESSION, handler).await;
    assert_eq!(answered, None);
    settle().await;
}

#[tokio::test(start_paused = true)]
async fn a_new_group_request_sent_to_a_lost_publisher_does_not_hold_back_the_next() {
    // Arrange: relay B took over from the lost publisher
    let relay = watched_after_a_new_group_request(None).await;
    let (session, relay_b) = recorded_session_with_dynamic_groups();
    relay.publish_on_relay_b(session).await;
    relay.lose_publisher().await;
    relay.wait_for_producer(RELAY_B_SESSION).await;

    // Act
    view_later_asking_for_a_new_group(&relay).await;

    // Assert
    assert_eq!(relay_b.new_group_requests(), [0]);
}

#[tokio::test(start_paused = true)]
async fn a_new_group_request_a_subscribe_carried_after_a_loss_is_not_sent_again() {
    // Arrange: the publisher is lost and the only other one is overdue
    let relay = watched_after_a_new_group_request(Some(5)).await;
    let (session, _) = recorded_session_answering_subscribe_after(Arc::default());
    relay
        .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
        .await;
    relay.ctx.namespaces.state().publish(
        UpstreamRequestKey::new(CLIENT_PUBLISHER_SESSION, 0),
        SessionPeer::Client,
        &ns("ns"),
    );
    relay.lose_publisher().await;
    tokio::time::sleep(PATIENCE * 2).await;
    let (session, relay_b) = recorded_session_with_dynamic_groups();
    relay.publish_on_relay_b(session).await;

    // Act: the viewer's lookup asks relay B in a SUBSCRIBE that carries it
    view_later_asking_for_a_new_group(&relay).await;

    // Assert
    assert_eq!(relay_b.subscribed_track_names(), ["track"]);
    assert_eq!(relay_b.new_group_requests(), Vec::<u64>::new());
}
