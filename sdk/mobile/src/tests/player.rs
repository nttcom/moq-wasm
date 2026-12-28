//! `PlayerEngine`.

use moq_wasm::test_support::LocalRelay;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use super::support::{
    H264_PPS, H264_SPS, announce, connect_to, h264_access_unit, h264_delta, h264_keyframe,
    namespace, source_options, wait_for_demand, within,
};
use crate::*;

pub(crate) fn player_options(max_video_height: Option<u32>) -> PlayerOptions {
    PlayerOptions {
        video: None,
        audio: None,
        minimum_buffer_ms: 50,
        maximum_buffer_ms: 500,
        max_video_height,
        keys: None,
    }
}

fn spin_video_publisher(source: Arc<MediaSource>, rendition: Option<Arc<Rendition>>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        let mut timestamp = 0u64;
        let mut keyframe = true;
        let mut frames = 0u32;
        loop {
            tokio::select! {
                request = source.keyframe_request() => match request {
                    Ok(()) => keyframe = true,
                    Err(_) => return,
                },
                _ = interval.tick() => {
                    timestamp += 20_000;
                    frames += 1;
                    let is_keyframe = keyframe || frames.is_multiple_of(25);
                    keyframe = false;
                    let frame = if is_keyframe { h264_keyframe() } else { h264_delta() };
                    if source.push_video(frame.clone(), timestamp).is_err() {
                        return;
                    }
                    if let Some(rendition) = &rendition
                        && rendition.push_video(frame, timestamp).is_err()
                    {
                        return;
                    }
                }
            }
        }
    });
}

fn spin_audio_publisher(source: Arc<MediaSource>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        let mut timestamp = 0u64;
        loop {
            interval.tick().await;
            timestamp += 20_000;
            if source
                .push_audio(vec![0xAA], timestamp, Some(10), true)
                .is_err()
            {
                return;
            }
        }
    });
}

async fn wait_for_status(engine: &PlayerEngine, wanted: PlayerStatus) -> PlayerState {
    within(async {
        loop {
            let state = engine.next_state().await.expect("state stream ended");
            if state.status == wanted {
                return state;
            }
        }
    })
    .await
}

async fn wait_for_video_track(engine: &PlayerEngine, name: &str) {
    within(async {
        loop {
            let state = engine.next_state().await.expect("state stream ended");
            if state.status == PlayerStatus::Playing && state.video_track.as_deref() == Some(name) {
                return;
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_video_frame_is_a_keyframe_after_configure() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-player-first").await;
    let room = namespace(&["anon", "player-first"]);
    let (_publisher, broadcast) = announce(&relay, &room).await;
    let source = broadcast.add_media_source(source_options(None)).unwrap();
    source.configure_video("avc1.42D00B".into()).unwrap();
    spin_video_publisher(source.clone(), None);
    let viewer = connect_to(&relay).await;

    // Act
    let engine = PlayerEngine::open(viewer, room, player_options(None), 1_000_000_000).unwrap();
    let state = wait_for_status(&engine, PlayerStatus::Playing).await;
    let configure = within(engine.next_video()).await.expect("configure");
    let decode = within(engine.next_video()).await.expect("first decode");

    // Assert
    assert_eq!(state.video_track.as_deref(), Some("video"));
    assert_eq!((state.width, state.height), (Some(160), Some(90)));
    assert_eq!(state.audio_track, None);
    assert!(matches!(
        configure,
        VideoStep::Configure { codec, width: Some(160), height: Some(90) } if codec == "avc1.42D00B"
    ));
    match decode {
        VideoStep::Decode {
            data,
            capture_micros,
            keyframe,
        } => {
            assert!(keyframe);
            assert!(capture_micros > 0);
            let sps = h264_access_unit(&[&H264_SPS]);
            let pps = h264_access_unit(&[&H264_PPS]);
            assert!(data.windows(sps.len()).any(|window| window == sps));
            assert!(data.windows(pps.len()).any(|window| window == pps));
        }
        other => panic!("expected a keyframe decode, got {other:?}"),
    }
    within(engine.close()).await;
    let ended = within(engine.next_state()).await.expect("ended state");
    assert_eq!(ended.status, PlayerStatus::Ended);
    assert!(within(engine.next_state()).await.is_none());
    assert!(within(engine.next_video()).await.is_none());
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_minimum_buffer_over_10_s_is_refused() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-buffer").await;
    let viewer = connect_to(&relay).await;
    let options = PlayerOptions {
        minimum_buffer_ms: 10_001,
        maximum_buffer_ms: 20_000,
        ..player_options(None)
    };

    // Act
    let refused = PlayerEngine::open(viewer, vec!["room".to_string()], options, 0);

    // Assert
    assert!(matches!(refused, Err(MoqError::InvalidArgument { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_pushed_back_renders_at_its_due_time() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-player-audio-render").await;
    let room = namespace(&["anon", "player-audio"]);
    let (_publisher, broadcast) = announce(&relay, &room).await;
    let options = MediaSourceOptions {
        audio: Some("audio".to_string()),
        on_demand: false,
        ..source_options(None)
    };
    let source = broadcast.add_media_source(options).unwrap();
    source
        .configure_audio("opus".into(), 48_000, 1, None)
        .unwrap();
    spin_audio_publisher(source.clone());
    let viewer = connect_to(&relay).await;
    let origin = Instant::now();
    let engine = PlayerEngine::open(
        viewer,
        room,
        PlayerOptions {
            minimum_buffer_ms: 200,
            maximum_buffer_ms: 200,
            ..player_options(None)
        },
        1_000_000_000,
    )
    .unwrap();
    let state = wait_for_status(&engine, PlayerStatus::Playing).await;
    let configure = within(engine.next_audio()).await.expect("configure");
    let decode = within(engine.next_audio()).await.expect("decode");

    // Act: push two 10 ms chunks 20 ms apart, both ahead of their due time
    let capture_a = 1_000_000i64;
    let capture_b = capture_a + 20_000;
    engine.push_audio(capture_a, vec![0.25f32; 480], 48_000, 1);
    engine.push_audio(capture_b, vec![-0.25f32; 480], 48_000, 1);
    let arrival = 1_000_000_000 + origin.elapsed().as_micros() as i64;
    let early = engine.render_audio(480, arrival + 100_000);
    let first = engine.render_audio(480, arrival + 240_000);
    let second = engine.render_audio(480, arrival + 330_000);

    // Assert
    assert_eq!(state.audio_track.as_deref(), Some("audio"));
    assert_eq!(state.video_track, None);
    assert!(matches!(
        configure,
        AudioStep::Configure { codec, sample_rate: 48_000, channels: 1 }
            if codec == "opus"
    ));
    assert!(
        matches!(decode, AudioStep::Decode { data, capture_micros } if data == vec![0xAA] && capture_micros > 0)
    );
    assert_eq!(
        engine.audio_format(),
        Some(AudioFormat {
            sample_rate: 48_000,
            channels: 1
        })
    );
    assert_eq!(engine.stats().target_buffer_ms, 200);
    assert!(early.iter().all(|sample| *sample == 0.0));
    assert!(first.iter().all(|sample| (*sample - 0.25).abs() < 1e-6));
    assert!((second.last().copied().unwrap() + 0.25).abs() < 0.05);
    within(engine.close()).await;
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_renditions_moves_down_and_up_at_group_boundaries() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-player-renditions").await;
    let room = namespace(&["anon", "player-renditions"]);
    let (_publisher, broadcast) = announce(&relay, &room).await;
    let options = MediaSourceOptions {
        video_bitrate: Some(2_000_000),
        video_framerate: Some(30),
        ..source_options(None)
    };
    let source = broadcast.add_media_source(options).unwrap();
    source.configure_video("avc1.42D00B".into()).unwrap();
    source.push_video(h264_keyframe(), 0).unwrap();
    let probe = connect_to(&relay).await;
    let watch = probe.watch_broadcasts(namespace(&["anon"]));
    let BroadcastEvent::Arrived { broadcast: remote } = within(watch.next())
        .await
        .unwrap()
        .expect("broadcast arrived")
    else {
        panic!("expected an arrival");
    };
    let catalogs = within(remote.catalogs()).await.unwrap();
    within(async {
        loop {
            let Some(catalog) = catalogs.next().await else {
                panic!("catalog stream ended");
            };
            if catalog.tracks().iter().any(|track| track.name == "video") {
                break;
            }
        }
    })
    .await;
    let rendition = source
        .add_rendition("low".into(), "camera low".into(), Some(300_000), None)
        .unwrap();
    rendition.configure_video("avc1.42D00B".into()).unwrap();
    spin_video_publisher(source.clone(), Some(rendition));
    let viewer = connect_to(&relay).await;
    let engine = PlayerEngine::open(viewer, room, player_options(None), 1_000_000_000).unwrap();
    let initial = wait_for_status(&engine, PlayerStatus::Playing).await;
    assert_eq!(initial.video_track.as_deref(), Some("video"));
    let configure = within(engine.next_video()).await.expect("configure");
    assert!(matches!(configure, VideoStep::Configure { codec, .. } if codec == "avc1.42D00B"));
    let first_decode = within(engine.next_video()).await.expect("first decode");
    assert!(matches!(
        first_decode,
        VideoStep::Decode { keyframe: true, .. }
    ));

    // Act: cap the height to move down to the low rendition, then lift it
    engine.set_max_video_height(Some(80));
    wait_for_video_track(&engine, "video_low").await;
    engine.set_max_video_height(None);
    wait_for_video_track(&engine, "video").await;
    engine.set_max_video_height(Some(80));
    wait_for_video_track(&engine, "video_low").await;

    // Assert: frames keep arriving after the last switch
    let mut saw_decode = false;
    for _ in 0..10 {
        match within(engine.next_video()).await {
            Some(VideoStep::Decode { .. }) => {
                saw_decode = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_decode);
    within(engine.close()).await;
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publisher_that_leaves_is_followed_when_it_comes_back() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-player-return").await;
    let room = namespace(&["anon", "player-return"]);
    let (publisher, broadcast) = announce(&relay, &room).await;
    let source = broadcast.add_media_source(source_options(None)).unwrap();
    source.configure_video("avc1.42D00B".into()).unwrap();
    spin_video_publisher(source.clone(), None);
    let viewer = connect_to(&relay).await;
    let engine =
        PlayerEngine::open(viewer, room.clone(), player_options(None), 1_000_000_000).unwrap();
    wait_for_status(&engine, PlayerStatus::Playing).await;

    // Act: the publisher leaves
    within(broadcast.close()).await.unwrap();
    within(async {
        loop {
            let state = engine.next_state().await.expect("state stream ended");
            if state.status == PlayerStatus::Waiting && state.error.is_none() {
                return;
            }
        }
    })
    .await;

    // Act: the publisher comes back under the same namespace
    let builder = publisher.create_broadcast(room, None).unwrap();
    let broadcast = within(builder.announce()).await.unwrap();
    let source = broadcast.add_media_source(source_options(None)).unwrap();
    source.configure_video("avc1.42D00B".into()).unwrap();
    spin_video_publisher(source.clone(), None);
    let playing = wait_for_status(&engine, PlayerStatus::Playing).await;

    // Assert: the new broadcast plays from a keyframe after Configure
    assert_eq!(playing.video_track.as_deref(), Some("video"));
    let mut configured = false;
    let mut decoded_keyframe = false;
    for _ in 0..20 {
        match within(engine.next_video()).await {
            Some(VideoStep::Configure { .. }) => configured = true,
            Some(VideoStep::Decode { keyframe: true, .. }) => {
                assert!(configured);
                decoded_keyframe = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(decoded_keyframe);
    within(engine.close()).await;
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_engine_unsubscribes_video_and_audio() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-player-drop").await;
    let room = namespace(&["anon", "player-drop"]);
    let (_publisher, broadcast) = announce(&relay, &room).await;
    let source = broadcast
        .add_media_source(source_options(Some("audio")))
        .unwrap();
    source.configure_video("avc1.42D00B".into()).unwrap();
    source
        .configure_audio("opus".into(), 48_000, 1, None)
        .unwrap();
    spin_video_publisher(source.clone(), None);
    let viewer = connect_to(&relay).await;
    let engine = PlayerEngine::open(viewer, room, player_options(None), 1_000_000_000).unwrap();
    wait_for_status(&engine, PlayerStatus::Playing).await;
    wait_for_demand(&source, true).await;

    // Act / Assert: both tracks lose their subscriber
    drop(engine);
    wait_for_demand(&source, false).await;
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn session_close_ends_every_stream() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-player-session-close").await;
    let room = namespace(&["anon", "player-session-close"]);
    let (_publisher, broadcast) = announce(&relay, &room).await;
    let source = broadcast.add_media_source(source_options(None)).unwrap();
    source.configure_video("avc1.42D00B".into()).unwrap();
    spin_video_publisher(source.clone(), None);
    let viewer = connect_to(&relay).await;
    let engine =
        PlayerEngine::open(viewer.clone(), room, player_options(None), 1_000_000_000).unwrap();
    wait_for_status(&engine, PlayerStatus::Playing).await;

    // Act
    within(viewer.close()).await;
    let ended = wait_for_status(&engine, PlayerStatus::Ended).await;

    // Assert
    assert_eq!(ended.status, PlayerStatus::Ended);
    assert!(within(engine.next_video()).await.is_none());
    assert!(within(engine.next_audio()).await.is_none());
    assert!(within(engine.next_state()).await.is_none());
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn joining_a_group_longer_than_2_s_plays_it() {
    // Arrange: a group of 150 frames that no request shortens, as from an RTMP encoder
    let relay = LocalRelay::spawn("mobile-player-long-group").await;
    let room = namespace(&["anon", "player-long-group"]);
    let (_publisher, broadcast) = announce(&relay, &room).await;
    let options = MediaSourceOptions {
        on_demand: false,
        ..source_options(None)
    };
    let source = broadcast.add_media_source(options).unwrap();
    source.configure_video("avc1.42D00B".into()).unwrap();
    source.push_video(h264_keyframe(), 0).unwrap();
    let first = connect_to(&relay).await;
    let first_engine =
        PlayerEngine::open(first, room.clone(), player_options(None), 1_000_000_000).unwrap();
    within(first_engine.next_video()).await.expect("configure");
    within(first_engine.next_video()).await.expect("keyframe");
    for frame in 1..150u64 {
        source.push_video(h264_delta(), frame * 20_000).unwrap();
        within(first_engine.next_video()).await.expect("delta");
    }

    // Act: a second viewer joins; its decoder takes 5 ms per frame
    let viewer = connect_to(&relay).await;
    let engine = PlayerEngine::open(viewer, room, player_options(None), 1_000_000_000).unwrap();
    let mut decoder = tokio::time::interval(Duration::from_millis(5));
    let mut decoded = 0;
    let played = tokio::time::timeout(Duration::from_secs(5), async {
        while decoded < 150 {
            decoder.tick().await;
            match engine.next_video().await.expect("video ended") {
                VideoStep::Decode { .. } => decoded += 1,
                VideoStep::Flush => return false,
                VideoStep::Configure { .. } => {}
            }
        }
        true
    })
    .await;

    // Assert
    let dropped = engine.stats().undecoded_frames;
    assert_eq!(played, Ok(true), "{decoded} decoded, {dropped} dropped");
}
