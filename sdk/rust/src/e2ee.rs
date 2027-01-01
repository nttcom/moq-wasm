//! End-to-end encryption keys for broadcasts and remote broadcasts.
//!
//! Attach [`NamespaceKeys`] to a broadcast with
//! [`BroadcastBuilder::with_keys`](crate::media::BroadcastBuilder::with_keys)
//! to encrypt every object, or to a
//! [`RemoteBroadcast`](crate::media::RemoteBroadcast) with
//! [`RemoteBroadcast::with_keys`](crate::media::RemoteBroadcast::with_keys) to
//! decrypt one. Both require MoQT draft-18.
//!
//! Rotate by adding the new key to every endpoint before switching the
//! sender's active send key:
//!
//! ```rust,no_run
//! use moq_wasm::e2ee::{CipherSuite, KeyError, KeyId, NamespaceKeys, TrackBaseKey};
//!
//! # fn keys() -> Result<NamespaceKeys, KeyError> {
//! let suite = CipherSuite::Aes128GcmSha256_128;
//! let keys = NamespaceKeys::new(KeyId::new(1), TrackBaseKey::from_bytes(suite, &[1; 16])?);
//! keys.add_key(KeyId::new(2), TrackBaseKey::from_bytes(suite, &[2; 16])?);
//! keys.set_send_key(KeyId::new(2))?;
//! # Ok(keys)
//! # }
//! ```
//!
//! Observe the 75% AEAD-limit signal with
//! [`NamespaceKeys::key_rotation_needed`]:
//!
//! ```rust,no_run
//! # use moq_wasm::e2ee::{KeyRotationNeeded, NamespaceKeys};
//! # use tokio::sync::broadcast::error::RecvError;
//! # fn watch(keys: &NamespaceKeys) {
//! let mut rotations = keys.key_rotation_needed();
//! tokio::spawn(async move {
//!     loop {
//!         match rotations.recv().await {
//!             Ok(KeyRotationNeeded { key_id, track }) => eprintln!(
//!                 "rotate key {} for {}/{}",
//!                 key_id.get(),
//!                 track.namespace(),
//!                 track.track_name()
//!             ),
//!             Err(RecvError::Lagged(_)) => continue,
//!             Err(RecvError::Closed) => break,
//!         }
//!     }
//! });
//! # }
//! ```
//!
//! `Lagged` means signals were dropped, so the handler should rotate the
//! current send key rather than rely on having seen every track.

pub use broadcast::{E2eeError, KeyRotationNeeded, NamespaceKeys};
pub use secure_objects::{CipherSuite, FullTrackName, KeyError, KeyId, TrackBaseKey};

#[cfg(test)]
mod tests {
    use std::{future::Future, sync::Arc, time::Duration};

    use bytes::Bytes;
    use mediapack::loc::{
        self, AUDIO_LEVEL_ID, LocExtension, LocObject, TIMESCALE_ID, TIMESTAMP_ID, VIDEO_CONFIG_ID,
    };
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::{CipherSuite, KeyId, NamespaceKeys, TrackBaseKey};
    use crate::{
        ExtensionHeaders, GroupStartOptions, PublishTrackOptions, ReceivedObject, Retention,
        Session, Version,
        media::{
            self, AudioLevel, Catalog, EventTimelineOptions, FollowOptions, FollowedTrack,
            MediaSourceOptions, RemoteBroadcast, WatchOptions, watch_broadcasts,
        },
        test_support::{LocalRelay, TEST_TIMEOUT, TestRelay},
    };

    const NAMESPACE: [&str; 2] = ["anon", "room"];

    fn base_key(byte: u8) -> TrackBaseKey {
        TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, &[byte; 16]).unwrap()
    }

    /// `vp8_keyframe` with another height, to tell it from the frames sent under the first key.
    const ROTATED_VP8_KEYFRAME: &[u8] = &[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 64, 0, 64, 0];

    fn vp8_keyframe() -> Bytes {
        Bytes::from_static(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 64, 0, 48, 0])
    }

    fn loc_headers() -> ExtensionHeaders {
        loc::to_extension_headers(&[
            LocExtension::varint(TIMESTAMP_ID, 1_700_000_000_000_000),
            LocExtension::varint(TIMESCALE_ID, 1_000_000),
            LocExtension::varint(AUDIO_LEVEL_ID, 42),
            LocExtension::bytes(VIDEO_CONFIG_ID, Bytes::from_static(&[1, 2, 3])),
        ])
    }

    fn has_header(headers: &ExtensionHeaders, key: u64) -> bool {
        headers.key_value_pairs.iter().any(|pair| pair.key == key)
    }

    fn watch_remote(session: Arc<Session>) -> mpsc::UnboundedReceiver<RemoteBroadcast> {
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let _ = watch_broadcasts(
                &session,
                &["anon"],
                WatchOptions::default(),
                move |remote| {
                    let sender = sender.clone();
                    async move {
                        let _ = sender.send(remote);
                        Ok(())
                    }
                },
            )
            .await;
        });
        receiver
    }

    async fn next_remote(
        receiver: &mut mpsc::UnboundedReceiver<RemoteBroadcast>,
    ) -> RemoteBroadcast {
        tokio::time::timeout(TEST_TIMEOUT, receiver.recv())
            .await
            .expect("no remote broadcast was announced")
            .expect("the watcher stopped")
    }

    async fn wire_object(session: &Session, track_name: &str) -> ReceivedObject {
        let subscription = session
            .subscribe_current_group(&NAMESPACE, track_name, GroupStartOptions::default())
            .await
            .unwrap();
        tokio::time::timeout(TEST_TIMEOUT, subscription.next())
            .await
            .expect("the relay sent no object")
            .unwrap()
            .expect("the track ended before an object")
    }

    /// Reads past the objects already queued, as every push made while waiting for an earlier
    /// object is still delivered.
    async fn next_with_payload(
        subscription: &mut FollowedTrack,
        payload: &'static [u8],
    ) -> ReceivedObject {
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let object = subscription.next().await;
                if object.payload == payload {
                    return object;
                }
            }
        })
        .await
        .expect("the object with the payload arrives")
    }

    /// Keeps pushing while waiting for `next`, since `follow` subscribes after the largest object.
    async fn next_pushed(
        next: impl Future<Output = ReceivedObject>,
        mut push: impl FnMut(),
    ) -> ReceivedObject {
        tokio::pin!(next);
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                tokio::select! {
                    object = &mut next => return object,
                    _ = tick.tick() => push(),
                }
            }
        })
        .await
        .expect("the followed object arrives")
    }

    #[tokio::test]
    async fn encrypted_broadcast_decrypts_catalog_media_and_timeline_across_key_rotation() {
        // Arrange: publisher and subscriber share key 1 through services/relay
        let relay = LocalRelay::spawn("e2ee").await;
        let publisher = relay.connect().await;
        let subscriber = Arc::new(relay.connect().await);
        let raw = relay.connect().await;
        let publisher_keys = NamespaceKeys::new(KeyId::new(1), base_key(1));
        let subscriber_keys = NamespaceKeys::receive_only();
        subscriber_keys.add_key(KeyId::new(1), base_key(1));
        let mut remotes = watch_remote(subscriber.clone());
        let builder = media::create_broadcast(&publisher, &NAMESPACE)
            .with_keys(publisher_keys.clone())
            .unwrap();
        let events = builder
            .event_timeline("events", Retention::For(Duration::from_secs(60)))
            .await
            .unwrap();
        let broadcast = builder.announce().await.unwrap();
        let camera = Arc::new(broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            ..MediaSourceOptions::new("camera")
        }));
        camera.configure_video("vp8").unwrap();
        camera.configure_audio("opus", 48_000, 1, None).unwrap();
        let sensors = broadcast
            .publish_track(
                "sensors",
                PublishTrackOptions {
                    retention: Retention::For(TEST_TIMEOUT),
                    ..PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        events
            .append(&json!({"T": 1, "data": "before"}))
            .await
            .unwrap();
        let remote = next_remote(&mut remotes).await;
        let remote = remote.with_keys(subscriber_keys.clone()).unwrap();

        // Act: the subscriber decrypts the catalog, LOC media and event timeline
        let mut catalogs = remote.catalogs().await.unwrap();
        let mut audio = remote.follow("audio", FollowOptions::default()).unwrap();
        let mut video = remote.follow("video", FollowOptions::default()).unwrap();
        let mut sensors_follow = remote.follow("sensors", FollowOptions::default()).unwrap();
        let mut timeline = remote
            .event_timeline("events", EventTimelineOptions::default())
            .unwrap();
        let mut video_timestamp = 0u64;
        let video_object = next_pushed(video.next(), || {
            camera.push_video(vp8_keyframe(), video_timestamp).unwrap();
            video_timestamp += 33_333;
        })
        .await;
        let mut audio_timestamp = 0u64;
        let audio_object = next_pushed(audio.next(), || {
            camera
                .push_audio(
                    Bytes::from_static(b"opus"),
                    audio_timestamp,
                    Some(AudioLevel {
                        level: 42,
                        voice_activity: true,
                    }),
                )
                .unwrap();
            audio_timestamp += 20_000;
        })
        .await;
        let sensor_object = {
            let sensor_next = sensors_follow.next();
            tokio::pin!(sensor_next);
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            tokio::time::timeout(TEST_TIMEOUT, async {
                loop {
                    tokio::select! {
                        object = &mut sensor_next => break object,
                        _ = tick.tick() => {
                            sensors
                                .write(Bytes::from_static(b"sensor"), true, loc_headers())
                                .await
                                .unwrap();
                        }
                    }
                }
            })
            .await
            .expect("the first sensor object arrives")
        };
        let first_record = tokio::time::timeout(TEST_TIMEOUT, timeline.next())
            .await
            .unwrap();
        let catalog = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                if let Some(catalog) = catalogs.next().await.unwrap()
                    && catalog.tracks().iter().any(|track| track.name == "video")
                {
                    break catalog;
                }
            }
        })
        .await
        .expect("the catalog lists the video");

        // Assert: the subscriber reads plaintext and restored LOC headers
        assert!(catalog.tracks().iter().any(|track| track.name == "video"));
        assert!(catalog.tracks().iter().any(|track| track.name == "audio"));
        assert_eq!(audio_object.payload, Bytes::from_static(b"opus"));
        let audio_loc = LocObject {
            extensions: loc::from_extension_headers(&audio_object.extension_headers),
            payload: Bytes::new(),
        };
        assert_eq!(audio_loc.audio_level().map(|level| level.level), Some(42));
        assert_eq!(video_object.payload, vp8_keyframe());
        assert_eq!(sensor_object.payload, Bytes::from_static(b"sensor"));
        let sensor_loc = LocObject {
            extensions: loc::from_extension_headers(&sensor_object.extension_headers),
            payload: Bytes::new(),
        };
        assert_eq!(sensor_loc.audio_level().map(|level| level.level), Some(42));
        assert_eq!(
            sensor_loc.video_config(),
            Some(Bytes::from_static(&[1, 2, 3]))
        );
        assert_eq!(first_record, json!({"T": 1, "data": "before"}));

        // Arrange: both sides add key 2, then the publisher switches to it
        publisher_keys.add_key(KeyId::new(2), base_key(2));
        subscriber_keys.add_key(KeyId::new(2), base_key(2));
        publisher_keys.set_send_key(KeyId::new(2)).unwrap();
        let camera2 = broadcast.add_media_source(MediaSourceOptions {
            video: "camera2".into(),
            audio: None,
            on_demand: false,
            ..MediaSourceOptions::new("camera2")
        });
        camera2.configure_video("vp8").unwrap();
        camera2.push_video(vp8_keyframe(), 0).unwrap();

        // Act: publish a catalog update, media and timeline records under key 2
        events
            .append(&json!({"T": 2, "data": "after"}))
            .await
            .unwrap();
        camera
            .push_video(Bytes::from_static(ROTATED_VP8_KEYFRAME), video_timestamp)
            .unwrap();
        let video_object = next_with_payload(&mut video, ROTATED_VP8_KEYFRAME).await;
        camera
            .push_audio(
                Bytes::from_static(b"opus2"),
                audio_timestamp,
                Some(AudioLevel {
                    level: 21,
                    voice_activity: false,
                }),
            )
            .unwrap();
        let audio_object = next_with_payload(&mut audio, b"opus2").await;
        sensors
            .write(Bytes::from_static(b"sensor2"), true, loc_headers())
            .await
            .unwrap();
        let sensor_object = next_with_payload(&mut sensors_follow, b"sensor2").await;
        let catalog = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                if let Some(catalog) = catalogs.next().await.unwrap()
                    && catalog.tracks().iter().any(|track| track.name == "camera2")
                {
                    break catalog;
                }
            }
        })
        .await
        .expect("the catalog lists camera2");
        let second_record = tokio::time::timeout(TEST_TIMEOUT, timeline.next())
            .await
            .unwrap();

        // Assert: the subscriber decrypts the objects published under key 2
        assert_eq!(audio_object.payload, Bytes::from_static(b"opus2"));
        assert_eq!(video_object.payload, ROTATED_VP8_KEYFRAME);
        assert_eq!(sensor_object.payload, Bytes::from_static(b"sensor2"));
        assert!(catalog.tracks().iter().any(|track| track.name == "camera2"));
        assert_eq!(second_record, json!({"T": 2, "data": "after"}));

        // Act: a raw subscriber without keys sees the relay's wire objects
        let wire_catalog = wire_object(&raw, "catalog").await;
        let wire_audio = wire_object(&raw, "audio").await;
        let wire_sensor = wire_object(&raw, "sensors").await;

        // Assert: no plaintext catalog JSON, no protected LOC headers, key id 2
        assert!(Catalog::parse(&wire_catalog.payload).is_err());
        assert!(!String::from_utf8_lossy(&wire_catalog.payload).contains("\"tracks\""));
        assert_eq!(
            secure_objects::key_id(&wire_catalog.extension_headers).unwrap(),
            KeyId::new(2)
        );
        assert_ne!(wire_audio.payload, Bytes::from_static(b"opus2"));
        assert!(!has_header(&wire_audio.extension_headers, AUDIO_LEVEL_ID));
        assert!(!has_header(&wire_audio.extension_headers, VIDEO_CONFIG_ID));
        assert!(secure_objects::key_id(&wire_audio.extension_headers).is_ok());
        assert_ne!(wire_sensor.payload, Bytes::from_static(b"sensor2"));
        assert!(!has_header(&wire_sensor.extension_headers, AUDIO_LEVEL_ID));
        assert!(!has_header(&wire_sensor.extension_headers, VIDEO_CONFIG_ID));
        assert_eq!(
            secure_objects::key_id(&wire_sensor.extension_headers).unwrap(),
            KeyId::new(2)
        );
    }

    #[tokio::test]
    async fn a_subscriber_without_the_key_receives_nothing_decodable() {
        // Arrange
        let relay = LocalRelay::spawn("e2ee-no-key").await;
        let publisher = relay.connect().await;
        let subscriber = Arc::new(relay.connect().await);
        let publisher_keys = NamespaceKeys::new(KeyId::new(1), base_key(1));
        let mut remotes = watch_remote(subscriber.clone());
        let builder = media::create_broadcast(&publisher, &NAMESPACE)
            .with_keys(publisher_keys)
            .unwrap();
        let events = builder
            .event_timeline("events", Retention::For(Duration::from_secs(60)))
            .await
            .unwrap();
        let broadcast = builder.announce().await.unwrap();
        let camera = broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            ..MediaSourceOptions::new("camera")
        });
        camera.configure_video("vp8").unwrap();
        camera.configure_audio("opus", 48_000, 1, None).unwrap();
        events
            .append(&json!({"T": 1, "data": "secret"}))
            .await
            .unwrap();
        let remote = next_remote(&mut remotes).await;
        let remote = remote.with_keys(NamespaceKeys::receive_only()).unwrap();

        // Act
        let mut catalogs = remote.catalogs().await.unwrap();
        let catalog = tokio::time::timeout(Duration::from_millis(500), catalogs.next()).await;
        let mut timeline = remote
            .event_timeline("events", EventTimelineOptions::default())
            .unwrap();
        let record = tokio::time::timeout(Duration::from_millis(500), timeline.next()).await;
        let mut audio = remote.follow("audio", FollowOptions::default()).unwrap();
        let mut audio_task = tokio::spawn(async move { audio.next().await });
        let pushing = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            let mut timestamp = 0u64;
            loop {
                tick.tick().await;
                camera
                    .push_audio(Bytes::from_static(b"opus"), timestamp, None)
                    .unwrap();
                timestamp += 20_000;
            }
        });
        let audio_object = tokio::time::timeout(Duration::from_millis(500), &mut audio_task).await;
        audio_task.abort();
        pushing.abort();

        // Assert
        assert!(catalog.is_err(), "{catalog:?}");
        assert!(record.is_err(), "{record:?}");
        assert!(audio_object.is_err(), "{audio_object:?}");
    }

    #[tokio::test]
    async fn with_keys_refuses_draft14_on_a_broadcast_builder() {
        // Arrange: TestRelay speaks draft-14 only
        let relay = TestRelay::spawn("e2ee-draft14-builder");
        let session = relay.connect().await;
        let keys = NamespaceKeys::new(KeyId::new(1), base_key(1));

        // Act
        let result = media::create_broadcast(&session, &NAMESPACE).with_keys(keys);

        // Assert
        assert!(matches!(
            result,
            Err(crate::e2ee::E2eeError::UnsupportedMoqtVersion(
                Version::Draft14
            ))
        ));
    }
}
