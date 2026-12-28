//! Publishing and watching broadcasts.

use moq_wasm::test_support::LocalRelay;
use std::task::Poll;

use super::support::{
    announce, connect_to, namespace, publish_options, source_options, vp8_keyframe,
    wait_for_demand, within,
};
use crate::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_broadcast_with_a_media_source_is_seen_through_watch_broadcasts() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-broadcast").await;
    let publisher = connect_to(&relay).await;
    let viewer = connect_to(&relay).await;
    let watch = viewer.watch_broadcasts(namespace(&["anon"]));
    let builder = publisher
        .create_broadcast(namespace(&["anon", "camera"]), None)
        .unwrap();
    let events = within(builder.event_timeline("events".into(), Retention::ForMs { ms: 60_000 }))
        .await
        .unwrap();
    let broadcast = within(builder.announce()).await.unwrap();
    let source = broadcast
        .add_media_source(source_options(Some("audio")))
        .unwrap();
    source.configure_video("vp8".into()).unwrap();
    source
        .configure_audio("opus".into(), 48_000, 1, None)
        .unwrap();
    source.push_video(vp8_keyframe(), 0).unwrap();

    // Act
    let arrival = within(watch.next())
        .await
        .unwrap()
        .expect("broadcast arrived");
    let BroadcastEvent::Arrived { broadcast: remote } = arrival else {
        panic!("expected an arrival");
    };
    let catalogs = within(remote.catalogs()).await.unwrap();
    let (video, audio) = within(async {
        loop {
            let Some(catalog) = catalogs.next().await else {
                panic!("catalog stream ended");
            };
            let video = catalog.select(TrackQuery {
                role: Some("video".into()),
                packaging: Some("loc".into()),
                codec: Some("vp8".into()),
                prefer: None,
            });
            let audio = catalog.select(TrackQuery {
                role: Some("audio".into()),
                packaging: Some("loc".into()),
                codec: Some("opus".into()),
                prefer: None,
            });
            if let (Some(video), Some(audio)) = (video, audio) {
                break (video, audio);
            }
        }
    })
    .await;
    let followed_video = remote
        .follow(
            "video".into(),
            FollowOptions {
                priority: 128,
                delivery_timeout_ms: Some(2_000),
            },
        )
        .unwrap();
    let followed_audio = remote
        .follow(
            "audio".into(),
            FollowOptions {
                priority: 128,
                delivery_timeout_ms: Some(2_000),
            },
        )
        .unwrap();
    let timeline = remote
        .event_timeline(
            "events".into(),
            EventTimelineOptions {
                priority: 128,
                delivery_timeout_ms: None,
            },
        )
        .unwrap();
    events
        .append(r#"{"T":0,"data":"start"}"#.to_string())
        .await
        .unwrap();
    let feed = async {
        wait_for_demand(&source, true).await;
        source.push_video(vp8_keyframe(), 1_000_000).unwrap();
        source.push_audio(vec![0xAA], 0, Some(10), true).unwrap();
    };
    let (video_object, audio_object, ()) =
        within(async { tokio::join!(followed_video.next(), followed_audio.next(), feed) }).await;
    let record = within(timeline.next()).await.expect("event record");

    // Assert
    assert_eq!(remote.namespace(), namespace(&["anon", "camera"]));
    assert_eq!(video.name, "video");
    assert_eq!(audio.name, "audio");
    assert_eq!(video_object.unwrap().payload, vp8_keyframe());
    assert_eq!(audio_object.unwrap().payload, vec![0xAA]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&record).unwrap(),
        serde_json::json!({"T": 0, "data": "start"})
    );
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prefix_can_be_watched_again_right_after_its_watch_is_dropped() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-drop").await;
    let viewer = connect_to(&relay).await;
    let (_publisher, broadcast) = announce(&relay, &namespace(&["anon", "room"])).await;

    // Act / Assert: each new watch waits for the UNSUBSCRIBE_NAMESPACE of the last one
    for _ in 0..200 {
        let watch = viewer.watch_broadcasts(namespace(&["anon"]));
        let event = within(watch.next()).await.unwrap().expect("arrival");
        assert!(matches!(event, BroadcastEvent::Arrived { .. }));
    }
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn close_ends_a_pending_next_of_a_quiet_stream() {
    // Arrange: a broadcast that writes nothing after its first frame
    let relay = LocalRelay::spawn("mobile-close").await;
    let viewer = connect_to(&relay).await;
    let watch = viewer.watch_broadcasts(namespace(&["anon"]));
    let (_publisher, broadcast) = announce(&relay, &namespace(&["anon", "room"])).await;
    let source = broadcast.add_media_source(source_options(None)).unwrap();
    source.configure_video("vp8".into()).unwrap();
    source.push_video(vp8_keyframe(), 1).unwrap();
    let BroadcastEvent::Arrived { broadcast: remote } =
        within(watch.next()).await.unwrap().expect("arrival")
    else {
        panic!("expected an arrival");
    };
    let catalogs = within(remote.catalogs()).await.unwrap();
    within(catalogs.next()).await.expect("catalog");
    let video = remote
        .follow(
            "video".into(),
            FollowOptions {
                priority: 128,
                delivery_timeout_ms: None,
            },
        )
        .unwrap();

    // Act: each `next` is pending when its stream is closed
    let (arrival, catalog, object, ()) = within(async {
        tokio::join!(watch.next(), catalogs.next(), video.next(), async {
            tokio::task::yield_now().await;
            watch.close();
            catalogs.close();
            video.close();
        })
    })
    .await;

    // Assert: each ends, and stays ended
    assert!(matches!(arrival, Ok(None)) && catalog.is_none() && object.is_none());
    assert!(matches!(within(watch.next()).await, Ok(None)));
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_timeline_refuses_a_record_that_is_not_json() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-event-json").await;
    let publisher = connect_to(&relay).await;
    let builder = publisher
        .create_broadcast(namespace(&["anon", "events"]), None)
        .unwrap();
    let events = within(builder.event_timeline("events".into(), Retention::ForMs { ms: 60_000 }))
        .await
        .unwrap();
    let broadcast = within(builder.announce()).await.unwrap();

    // Act
    let result = events.append("not json".to_string()).await;

    // Assert
    assert!(matches!(result, Err(MoqError::InvalidArgument { .. })));
    within(broadcast.close()).await.unwrap();
}

#[tokio::test]
async fn close_during_publish_track_closes_and_fails_the_call() {
    // Arrange: a PUBLISH that waits for the relay's answer, which on one
    // thread cannot arrive during the first poll
    let relay = LocalRelay::spawn("mobile-close-publishing").await;
    let session = connect_to(&relay).await;
    let room = namespace(&["anon", "closing"]);
    let builder = session.create_broadcast(room, None).unwrap();
    let broadcast = within(builder.announce()).await.unwrap();
    let options = PublishTrackOptions {
        publish: true,
        ..publish_options(60_000)
    };
    let mut publishing = Box::pin(broadcast.publish_track("x".into(), options));
    let pending =
        std::future::poll_fn(|context| Poll::Ready(publishing.as_mut().poll(context).is_pending()))
            .await;
    assert!(pending);

    // Act: the pending call runs on, as it does beside `close` in an app
    let (closed, published) = within(async { tokio::join!(broadcast.close(), publishing) }).await;
    let again = within(broadcast.close()).await;

    // Assert
    assert!(closed.is_ok(), "{closed:?}");
    assert!(again.is_ok(), "{again:?}");
    assert!(published.is_err());
}

#[tokio::test]
async fn a_cancelled_announce_leaves_a_builder_that_says_it_is_used() {
    // Arrange: an announce cancelled while it waits for the relay
    let relay = LocalRelay::spawn("mobile-announce-cancelled").await;
    let session = connect_to(&relay).await;
    let builder = session
        .create_broadcast(namespace(&["anon", "cancelled"]), None)
        .unwrap();
    {
        let mut announcing = Box::pin(builder.announce());
        let first = std::future::poll_fn(|context| {
            Poll::Ready(announcing.as_mut().poll(context).is_pending())
        })
        .await;
        assert!(first);
    }

    // Act
    let retried = within(builder.announce()).await;

    // Assert: it does not claim an announcement that never happened
    let reason = retried.map(|_| ()).unwrap_err().to_string();
    assert_eq!(
        reason,
        "the builder was used: it is good for one announce attempt, so create the broadcast again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_whose_caller_gives_up_still_withdraws_the_namespace() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-close-cancel").await;
    let viewer = connect_to(&relay).await;
    let watch = viewer.watch_broadcasts(namespace(&["anon"]));
    let (_publisher, broadcast) = announce(&relay, &namespace(&["anon", "room"])).await;
    let source = broadcast.add_media_source(source_options(None)).unwrap();
    source.configure_video("vp8".into()).unwrap();
    source.push_video(vp8_keyframe(), 1).unwrap();
    let arrival = within(watch.next()).await.unwrap();
    assert!(matches!(arrival, Some(BroadcastEvent::Arrived { .. })));

    // Act: the caller's future is polled once and dropped, as a cancelled
    // coroutine does
    tokio::select! {
        biased;
        _ = broadcast.close() => {}
        () = std::future::ready(()) => {}
    }

    // Assert
    let departure = within(watch.next()).await.unwrap();
    assert!(matches!(departure, Some(BroadcastEvent::Departed { .. })));
}
