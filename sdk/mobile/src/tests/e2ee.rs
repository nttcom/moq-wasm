//! End-to-end encryption.

use super::player::player_options;
use moq_wasm::test_support::LocalRelay;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::support::{
    H264_IDR, H264_PPS, H264_SPS, connect_to, h264_access_unit, namespace, source_options,
    subscribe_options, within,
};
use crate::*;

fn key(byte: u8) -> Vec<u8> {
    vec![byte; 16]
}

/// An IDR and an audio packet that end in `marker`, so a test can tell which
/// push a decoded step came from.
fn marked_keyframe(marker: u8) -> Vec<u8> {
    let idr = [H264_IDR[0], H264_IDR[1], marker];
    h264_access_unit(&[&H264_SPS, &H264_PPS, &idr])
}

fn marked_audio(marker: u8) -> Vec<u8> {
    vec![0xAA, 0xAA, marker]
}

pub(crate) struct EncryptedPublisher {
    keys: Arc<KeyRing>,
    marker: Arc<AtomicU8>,
    _session: Arc<Session>,
    _broadcast: Arc<LocalBroadcast>,
}

/// Publishes keyframes and audio, encrypted with key 1.
pub(crate) async fn publish_encrypted(relay: &LocalRelay, room: &[String]) -> EncryptedPublisher {
    let session = connect_to(relay).await;
    let keys = KeyRing::with_send_key(1, key(1)).unwrap();
    let builder = session
        .create_broadcast(room.to_vec(), Some(keys.clone()))
        .unwrap();
    let broadcast = within(builder.announce()).await.unwrap();
    let source = broadcast
        .add_media_source(MediaSourceOptions {
            on_demand: false,
            ..source_options(Some("audio"))
        })
        .unwrap();
    source.configure_video("avc1.42d00b".into()).unwrap();
    source
        .configure_audio("opus".into(), 48_000, 1, None)
        .unwrap();
    let marker = Arc::new(AtomicU8::new(1));
    let pushed = marker.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        let mut timestamp = 0u64;
        loop {
            interval.tick().await;
            timestamp += 20_000;
            let marker = pushed.load(Ordering::SeqCst);
            if source
                .push_video(marked_keyframe(marker), timestamp)
                .and_then(|()| source.push_audio(marked_audio(marker), timestamp, Some(10), true))
                .is_err()
            {
                return;
            }
        }
    });
    EncryptedPublisher {
        keys,
        marker,
        _session: session,
        _broadcast: broadcast,
    }
}

fn open_with_keys(
    viewer: &Arc<Session>,
    room: &[String],
    keys: Option<Arc<KeyRing>>,
) -> Arc<PlayerEngine> {
    let options = PlayerOptions {
        keys,
        ..player_options(None)
    };
    PlayerEngine::open(viewer.clone(), room.to_vec(), options, 1_000_000_000).unwrap()
}

/// Reads until a decoded video frame and a decoded audio packet carry exactly
/// what was pushed with `marker`.
async fn wait_for_marked_media(engine: &PlayerEngine, marker: u8) {
    let video = async {
        loop {
            match engine.next_video().await.expect("video stream ended") {
                VideoStep::Decode { data, .. } if data == marked_keyframe(marker) => return,
                _ => {}
            }
        }
    };
    let audio = async {
        loop {
            match engine.next_audio().await.expect("audio stream ended") {
                AudioStep::Decode { data, .. } if data == marked_audio(marker) => return,
                _ => {}
            }
        }
    };
    within(async { tokio::join!(video, audio) }).await;
}

async fn has_queued_step(engine: &PlayerEngine) -> bool {
    tokio::select! {
        biased;
        step = engine.next_video() => step.is_some(),
        step = engine.next_audio() => step.is_some(),
        () = std::future::ready(()) => false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_encrypted_broadcast_plays_only_with_its_key() {
    // Arrange: the viewers that cannot decrypt subscribe first
    let relay = LocalRelay::spawn("mobile-e2ee-player").await;
    let room = namespace(&["anon", "secret"]);
    let _publisher = publish_encrypted(&relay, &room).await;
    let viewer = connect_to(&relay).await;
    let without_keys = open_with_keys(&connect_to(&relay).await, &room, None);
    let without_the_key = open_with_keys(
        &connect_to(&relay).await,
        &room,
        Some(KeyRing::receive_only()),
    );
    let with_a_wrong_key = open_with_keys(
        &connect_to(&relay).await,
        &room,
        Some(KeyRing::with_send_key(1, key(9)).unwrap()),
    );
    within(async {
        loop {
            let state = without_keys.next_state().await.expect("state stream ended");
            if state
                .error
                .is_some_and(|error| error.starts_with("catalog:"))
            {
                return;
            }
        }
    })
    .await;

    // Act
    let engine = open_with_keys(
        &viewer,
        &room,
        Some(KeyRing::with_send_key(1, key(1)).unwrap()),
    );

    // Assert: the clear bytes come with the key, and nothing without it
    wait_for_marked_media(&engine, 1).await;
    assert!(!has_queued_step(&without_keys).await);
    assert!(!has_queued_step(&without_the_key).await);
    assert!(!has_queued_step(&with_a_wrong_key).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_relay_carries_no_clear_text_and_a_remote_broadcast_decrypts_it() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-e2ee-wire").await;
    let room = namespace(&["anon", "secret"]);
    let _publisher = publish_encrypted(&relay, &room).await;
    let viewer = connect_to(&relay).await;
    let watch = viewer.watch_broadcasts(namespace(&["anon"]));
    let Ok(Some(BroadcastEvent::Arrived { broadcast })) = within(watch.next()).await else {
        panic!("no broadcast arrived");
    };
    // The publisher announces before its tracks are published: the catalog
    // says when they can be subscribed.
    let catalogs = broadcast
        .with_keys(KeyRing::with_send_key(1, key(1)).unwrap())
        .unwrap()
        .catalogs()
        .await
        .unwrap();
    within(async {
        loop {
            let tracks = catalogs.next().await.expect("catalog ended").tracks();
            if ["video", "audio"]
                .iter()
                .all(|name| tracks.iter().any(|track| track.name == *name))
            {
                return;
            }
        }
    })
    .await;

    // Act
    let mut wire = Vec::new();
    for track in ["video", "audio"] {
        let subscription = viewer
            .subscribe(room.clone(), track.into(), subscribe_options())
            .await
            .unwrap();
        wire.push(within(subscription.next()).await.unwrap().payload);
    }

    // Assert: the wire holds no parameter set and no packet as pushed
    assert!(
        !wire[0]
            .windows(H264_SPS.len())
            .any(|bytes| bytes == H264_SPS)
    );
    assert_ne!(wire[1], marked_audio(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_added_after_the_catalog_arrived_starts_playback() {
    // Arrange: a viewer whose ring is still empty
    let relay = LocalRelay::spawn("mobile-e2ee-late-key").await;
    let room = namespace(&["anon", "secret"]);
    let _publisher = publish_encrypted(&relay, &room).await;
    let ring = KeyRing::receive_only();
    let engine = open_with_keys(&connect_to(&relay).await, &room, Some(ring.clone()));
    within(async {
        loop {
            let state = engine.next_state().await.expect("state stream ended");
            if state.error.as_deref() == Some("no key in the ring decrypts the catalog") {
                assert_eq!(state.status, PlayerStatus::Waiting);
                return;
            }
        }
    })
    .await;

    // Act
    ring.add_key(1, key(1)).unwrap();

    // Assert
    wait_for_marked_media(&engine, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn playback_goes_on_after_the_keys_rotate() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-e2ee-rotation").await;
    let room = namespace(&["anon", "secret"]);
    let publisher = publish_encrypted(&relay, &room).await;
    let viewer = connect_to(&relay).await;
    let viewer_keys = KeyRing::with_send_key(1, key(1)).unwrap();
    let engine = open_with_keys(&viewer, &room, Some(viewer_keys.clone()));
    wait_for_marked_media(&engine, 1).await;

    // Act: the viewer drops key 1, so what follows decrypts with key 2 only
    viewer_keys.add_key(2, key(2)).unwrap();
    publisher.keys.add_key(2, key(2)).unwrap();
    publisher.keys.set_send_key(2).unwrap();
    viewer_keys.set_send_key(2).unwrap();
    viewer_keys.remove_key(1).unwrap();
    publisher.marker.store(2, Ordering::SeqCst);

    // Assert
    wait_for_marked_media(&engine, 2).await;
}

#[tokio::test]
async fn a_bad_key_and_an_unknown_key_id_are_invalid_arguments_without_key_bytes() {
    // Arrange: 0x5A is 90
    let ring = KeyRing::with_send_key(1, key(0x5A)).unwrap();
    let short = vec![0x5A; 15];

    // Act
    let errors = [
        KeyRing::with_send_key(1, short.clone()).map(|_| ()),
        ring.add_key(2, short),
        ring.set_send_key(9),
        ring.remove_key(9),
        ring.remove_key(1),
    ];

    // Assert
    for error in errors {
        let error = error.unwrap_err();
        let MoqError::InvalidArgument { reason } = &error else {
            panic!("{error:?}");
        };
        assert!(!reason.contains("90") && !reason.to_lowercase().contains("5a"));
    }
}

#[tokio::test]
async fn a_rotation_watch_ends_with_its_ring() {
    // Arrange
    let ring = KeyRing::with_send_key(1, key(1)).unwrap();
    let watch = ring.rotation_watch();

    // Act
    drop(ring);

    // Assert
    assert!(within(watch.next()).await.is_none());
}
