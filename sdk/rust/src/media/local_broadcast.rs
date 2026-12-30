use std::sync::atomic::{AtomicBool, Ordering};

use broadcast::{Broadcast, BroadcastTrackWriter};
use moqt::{client::PublishTrackOptions, executor, publish::Retention};

use super::{
    event_timeline::EventTimeline,
    media_source::{MediaSource, MediaSourceOptions},
};
use crate::{
    Session,
    e2ee::{E2eeError, NamespaceKeys},
};

/// A broadcast in `namespace`, published by `BroadcastBuilder::announce`.
pub fn create_broadcast(session: &Session, namespace: &[impl AsRef<str>]) -> BroadcastBuilder {
    let namespace = namespace
        .iter()
        .map(|part| part.as_ref().to_string())
        .collect();
    BroadcastBuilder {
        broadcast: Broadcast::new(session.client(), namespace),
        tracks_registered: AtomicBool::new(false),
    }
}

/// Builder for registering tracks before `PUBLISH_NAMESPACE` so immediate `SUBSCRIBE`s succeed.
pub struct BroadcastBuilder {
    broadcast: Broadcast,
    tracks_registered: AtomicBool,
}

impl BroadcastBuilder {
    /// Encrypts every object of this broadcast; requires MoQT draft-18.
    /// Call before `publish_track` and `event_timeline`; returns
    /// `E2eeError::TracksRegistered` once a track is registered.
    pub fn with_keys(self, keys: NamespaceKeys) -> Result<Self, E2eeError> {
        if self.tracks_registered.load(Ordering::Relaxed) {
            return Err(E2eeError::TracksRegistered);
        }
        Ok(Self {
            broadcast: Broadcast::with_keys(
                self.broadcast.session(),
                self.broadcast.namespace().to_vec(),
                keys,
            )?,
            tracks_registered: self.tracks_registered,
        })
    }

    /// Register a track to serve `SUBSCRIBE` and `FETCH`. Fails if `options.publish` is true
    /// (publish tracks after `announce()`). A hand-written `catalog` track should use
    /// `Retention::NewestOnly`: a viewer that joins later than another retention after the last
    /// write cannot FETCH it.
    pub async fn publish_track(
        &self,
        name: &str,
        options: PublishTrackOptions,
    ) -> anyhow::Result<BroadcastTrackWriter> {
        anyhow::ensure!(
            !options.publish,
            "a PUBLISH follows the namespace: publish the track after announce"
        );
        self.tracks_registered.store(true, Ordering::Relaxed);
        self.broadcast.publish_track(name, options).await
    }

    pub async fn event_timeline(
        &self,
        name: &str,
        retention: Retention,
    ) -> anyhow::Result<EventTimeline> {
        self.tracks_registered.store(true, Ordering::Relaxed);
        event_timeline(&self.broadcast, name, retention).await
    }

    /// PUBLISH_NAMESPACE (draft-14 §9.23). Fails when the relay refuses it,
    /// with an error that downcasts to [`AnnounceError`](super::AnnounceError).
    pub async fn announce(self) -> anyhow::Result<LocalBroadcast> {
        self.broadcast.announce().await?;
        Ok(LocalBroadcast {
            broadcast: self.broadcast,
        })
    }
}

/// Published namespace with MSF media sources. `add_media_source` and dropping without `close`
/// spawn tasks (the latter closes the broadcast as `close` does), so call both inside the tokio
/// runtime.
pub struct LocalBroadcast {
    broadcast: Broadcast,
}

impl LocalBroadcast {
    /// As `BroadcastBuilder::publish_track`, with `options.publish` too.
    pub async fn publish_track(
        &self,
        name: &str,
        options: PublishTrackOptions,
    ) -> anyhow::Result<BroadcastTrackWriter> {
        self.broadcast.publish_track(name, options).await
    }

    pub async fn event_timeline(
        &self,
        name: &str,
        retention: Retention,
    ) -> anyhow::Result<EventTimeline> {
        event_timeline(&self.broadcast, name, retention).await
    }

    pub fn add_media_source(&self, options: MediaSourceOptions) -> MediaSource {
        MediaSource::new(&self.broadcast, options)
    }

    /// Ends the broadcast as MSF draft-02 §11.4 does
    /// (`broadcast::Broadcast::close`): the media sources send the media they
    /// queued, then PUBLISH_DONE ends their tracks, the other tracks and then
    /// the catalog, and PUBLISH_NAMESPACE_DONE (draft-14 §9.26) follows. The
    /// sources' pushes fail from the call on. Every step runs even when one
    /// fails, as once the session ended; the first failure is returned. A
    /// later call awaits the first and returns its failure too. Calls that
    /// run meanwhile are not waited for. The future does not borrow the
    /// broadcast, so it can be passed to `tokio::spawn`.
    pub fn close(&self) -> impl Future<Output = anyhow::Result<()>> + use<> {
        self.broadcast.close()
    }

    pub(crate) fn broadcast(&self) -> &Broadcast {
        &self.broadcast
    }
}

impl Drop for LocalBroadcast {
    fn drop(&mut self) {
        if self.broadcast.is_closed() {
            return;
        }
        let closing = self.broadcast.close();
        let track_namespace = self.broadcast.namespace().join("/");
        executor::spawn("moq-wasm-broadcast-close", async move {
            if let Err(error) = closing.await {
                tracing::warn!(error = %format!("{error:#}"), track_namespace, "broadcast close failed");
            }
        });
    }
}

async fn event_timeline(
    broadcast: &Broadcast,
    name: &str,
    retention: Retention,
) -> anyhow::Result<EventTimeline> {
    let options = PublishTrackOptions {
        retention,
        ..PublishTrackOptions::default()
    };
    EventTimeline::open(broadcast.publish_track(name, options).await?).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::{
        e2ee::{CipherSuite, KeyId, TrackBaseKey},
        media::MediaSourceError,
        test_support::{LocalRelay, TEST_TIMEOUT, TestRelay},
    };

    #[tokio::test]
    async fn announce_publishes_the_namespace() {
        // Arrange
        let mut relay = TestRelay::spawn("announce");
        let session = relay.connect().await;
        let builder = create_broadcast(&session, &["anon", "robot"]);

        // Act
        let _broadcast = builder.announce().await.unwrap();

        // Assert
        assert_eq!(relay.next_request().await, "PUBLISH_NAMESPACE anon/robot");
    }

    #[tokio::test]
    async fn the_builder_refuses_a_track_published_before_the_namespace() {
        // Arrange
        let relay = TestRelay::spawn("builder-publish");
        let session = relay.connect().await;
        let builder = create_broadcast(&session, &["anon", "robot"]);
        let options = PublishTrackOptions {
            publish: true,
            ..PublishTrackOptions::default()
        };

        // Act
        let result = builder.publish_track("status", options).await;

        // Assert
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn with_keys_refuses_a_track_registered_before_it() {
        // Arrange: a draft-18 session with a timeline track already registered
        let relay = LocalRelay::spawn("with-keys-registered").await;
        let session = relay.connect().await;
        let builder = create_broadcast(&session, &["anon", "robot"]);
        builder
            .event_timeline("chat", Retention::For(Duration::from_secs(60)))
            .await
            .unwrap();
        let keys = NamespaceKeys::new(
            KeyId::new(1),
            TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, &[1; 16]).unwrap(),
        );

        // Act
        let result = builder.with_keys(keys);

        // Assert
        assert!(matches!(result, Err(E2eeError::TracksRegistered)));
    }

    #[tokio::test]
    async fn close_withdraws_the_namespace() {
        // Arrange
        let mut relay = TestRelay::spawn("close");
        let session = relay.connect().await;
        let broadcast = create_broadcast(&session, &["anon", "robot"])
            .announce()
            .await
            .unwrap();
        relay.next_request().await;

        // Act
        broadcast.close().await.unwrap();

        // Assert
        assert_eq!(
            relay.next_request().await,
            "PUBLISH_NAMESPACE_DONE anon/robot"
        );
    }

    #[tokio::test]
    async fn the_close_future_can_be_spawned_after_the_broadcast_is_gone() {
        // Arrange
        let mut relay = TestRelay::spawn("close-spawned");
        let session = relay.connect().await;
        let broadcast = create_broadcast(&session, &["anon", "robot"])
            .announce()
            .await
            .unwrap();
        relay.next_request().await;

        // Act: `tokio::spawn` needs a future that borrows nothing
        let closing = tokio::spawn(broadcast.close());
        drop(broadcast);
        closing.await.unwrap().unwrap();

        // Assert
        assert_eq!(
            relay.next_request().await,
            "PUBLISH_NAMESPACE_DONE anon/robot"
        );
    }

    #[tokio::test]
    async fn close_ends_the_tracks_before_withdrawing_the_namespace() {
        // Arrange
        let mut relay = TestRelay::spawn("close-tracks");
        let session = relay.connect().await;
        let broadcast = create_broadcast(&session, &["anon", "robot"])
            .announce()
            .await
            .unwrap();
        let source = broadcast.add_media_source(MediaSourceOptions::new("camera"));
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        relay.published("catalog").await;

        // Act
        broadcast.close().await.unwrap();
        let mut requests = Vec::new();
        while requests
            .last()
            .is_none_or(|request: &String| !request.starts_with("PUBLISH_NAMESPACE_DONE"))
        {
            requests.push(relay.next_request().await);
        }

        // Assert: MSF §11.4
        assert!(
            requests
                .iter()
                .any(|request| request.starts_with("PUBLISH_DONE")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn dropping_the_broadcast_withdraws_the_namespace() {
        // Arrange
        let mut relay = TestRelay::spawn("drop");
        let session = relay.connect().await;
        let broadcast = create_broadcast(&session, &["anon", "robot"])
            .announce()
            .await
            .unwrap();
        relay.next_request().await;

        // Act
        drop(broadcast);

        // Assert
        assert_eq!(
            relay.next_request().await,
            "PUBLISH_NAMESPACE_DONE anon/robot"
        );
    }

    #[tokio::test]
    async fn a_media_source_stops_with_its_broadcast() {
        // Arrange
        let mut relay = TestRelay::spawn("media-stop");
        let session = relay.connect().await;
        let broadcast = create_broadcast(&session, &["anon", "robot"])
            .announce()
            .await
            .unwrap();
        relay.next_request().await;
        let source = broadcast.add_media_source(MediaSourceOptions::new("camera"));

        // Act
        broadcast.close().await.unwrap();
        let configured = source.configure_audio("opus", 48_000, 1, None);
        let waited = tokio::time::timeout(TEST_TIMEOUT, source.keyframe_request()).await;

        // Assert
        assert!(matches!(configured, Err(MediaSourceError::Stopped(_))));
        assert!(matches!(waited, Ok(Err(_))), "{waited:?}");
    }

    #[tokio::test]
    async fn an_event_timeline_appends_each_record_as_an_object() {
        // Arrange
        let mut relay = TestRelay::spawn("event-timeline");
        let session = relay.connect().await;
        let builder = create_broadcast(&session, &["anon", "robot"]);
        let events = builder
            .event_timeline("events", Retention::For(std::time::Duration::from_secs(60)))
            .await
            .unwrap();
        let _broadcast = builder.announce().await.unwrap();
        relay.next_request().await;

        // Act
        let object = relay
            .next_object_after("anon/robot", "events", async {
                events
                    .append(&json!({"T": 1, "data": "start"}))
                    .await
                    .unwrap();
            })
            .await;

        // Assert: §8 a record list of one
        assert_eq!(object.as_ref(), br#"[{"T":1,"data":"start"}]"#);
    }
}
