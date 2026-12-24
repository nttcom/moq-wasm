//! Publishers that do not answer, or answer late.

use super::*;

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
    ctx.namespaces
        .state()
        .publish(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, 0, &ns("ns"));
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
    ctx.namespaces
        .state()
        .publish(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, 0, &ns("ns"));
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
    let later_viewers: [SessionId; 2] = [7, 8];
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
    const LATER_VIEWER: SessionId = 7;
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
        .remove_downstream_subscription(VIEWER_SESSION, SUBSCRIBE_ID);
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
