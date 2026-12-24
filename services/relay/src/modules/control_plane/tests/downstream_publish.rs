use crate::modules::{
    domain::track_key::TrackKey,
    test_support::{
        ns,
        running_session_workers::RunningSessionWorkers,
        scripted_session::{ScriptedPeer, Sent},
    },
};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
}

async fn settle() {
    let metrics = tokio::runtime::Handle::current().metrics();
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
        if metrics.worker_local_queue_depth(0) == 0 {
            return;
        }
    }
    panic!("the relay keeps running without another message");
}

async fn connect(workers: &RunningSessionWorkers, session_id: u64) -> ScriptedPeer {
    let (new_session, peer) = ScriptedPeer::new_session(session_id);
    workers.repo.lock().await.add(new_session);
    peer
}

#[test]
fn no_publish_follows_the_prefix_update_that_moved_a_subscribe_tracks_off_the_track() {
    runtime().block_on(async {
        // Arrange: a SUBSCRIBE_TRACKS of room
        let workers = RunningSessionWorkers::start();
        let subscriber = connect(&workers, 1).await;
        let publisher = connect(&workers, 2).await;
        subscriber.subscribe_namespace("room", moqt::namespace::NamespaceInterest::Tracks);
        settle().await;

        // Act: the publisher's PUBLISH of room/video and the subscriber's
        // REQUEST_UPDATE moving the prefix to lobby reach the relay together
        publisher.publish(&TrackKey::new(ns("room"), "video"));
        subscriber.update_namespace_prefix(
            "room",
            "lobby",
            moqt::namespace::NamespaceInterest::Tracks,
        );
        settle().await;

        // Assert: after the REQUEST_OK the relay sends no PUBLISH of a room
        // track (draft-18 §6.1: it no longer knows the client is interested)
        let sent = subscriber.sent();
        let updated = sent
            .iter()
            .position(|sent| matches!(sent, Sent::SubscribeNamespaceUpdateOk { .. }))
            .expect("the update is accepted");
        assert!(
            !sent[updated..]
                .iter()
                .any(|sent| matches!(sent, Sent::Publish { .. })),
            "{sent:?}"
        );
    });
}

#[test]
fn a_subscribe_tracks_subscriber_is_not_sent_the_track_it_publishes_itself() {
    runtime().block_on(async {
        // Arrange: a SUBSCRIBE_TRACKS of the root
        let workers = RunningSessionWorkers::start();
        let other_publisher = connect(&workers, 1).await;
        let subscriber = connect(&workers, 3).await;
        let track_key = TrackKey::new(ns("app/room"), "audio");
        subscriber.subscribe_namespace("app", moqt::namespace::NamespaceInterest::Tracks);
        settle().await;

        // Act: both PUBLISH the track at once
        other_publisher.publish(&track_key);
        let own = subscriber.publish(&track_key);
        settle().await;

        // Assert: after accepting its PUBLISH, the relay sends no PUBLISH of
        // its own track to the subscriber (draft-18 §6.1)
        let sent = subscriber.sent();
        let accepted = sent
            .iter()
            .position(|sent| *sent == Sent::PublishOk { request_id: own })
            .expect("its PUBLISH is accepted");
        assert!(
            !sent[accepted..]
                .iter()
                .any(|sent| matches!(sent, Sent::Publish { .. })),
            "{sent:?}"
        );
    });
}

#[test]
fn no_publish_follows_the_cancel_of_a_subscribe_tracks() {
    runtime().block_on(async {
        // Arrange: a SUBSCRIBE_TRACKS of room
        let workers = RunningSessionWorkers::start();
        let subscriber = connect(&workers, 1).await;
        let publisher = connect(&workers, 2).await;
        subscriber.subscribe_namespace("room", moqt::namespace::NamespaceInterest::Tracks);
        settle().await;

        // Act: the PUBLISH of room/video and the cancel of the
        // SUBSCRIBE_TRACKS reach the relay together; the subscriber's
        // TRACK_STATUS after the cancel marks when the worker handled it
        publisher.publish(&TrackKey::new(ns("room"), "video"));
        subscriber.unsubscribe_namespace("room", moqt::namespace::NamespaceInterest::Tracks);
        let status = subscriber.track_status(&TrackKey::new(ns("lobby"), "x"));
        settle().await;

        // Assert: after the cancel, relays MUST NOT send any further PUBLISH
        // messages to the client (draft-18 §6.1)
        let sent = subscriber.sent();
        let cancelled = sent
            .iter()
            .position(|sent| {
                matches!(sent, Sent::TrackStatusOk { request_id } | Sent::TrackStatusError { request_id, .. } if *request_id == status)
            })
            .expect("the TRACK_STATUS is answered");
        assert!(
            !sent[cancelled..]
                .iter()
                .any(|sent| matches!(sent, Sent::Publish { .. })),
            "{sent:?}"
        );
    });
}
