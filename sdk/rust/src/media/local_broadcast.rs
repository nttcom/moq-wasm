use std::sync::Arc;

use broadcast::{Broadcast, RelayConnection};
use moqt::{
    client::{self, HandlerId, PublishTrackOptions, TrackWriter},
    executor,
    publish::Retention,
};

use super::{
    event_timeline::EventTimeline,
    media_source::{MediaSource, MediaSourceOptions},
};
use crate::Session;

/// A broadcast in `namespace`, published by `BroadcastBuilder::announce`.
pub fn create_broadcast(session: &Session, namespace: &[impl AsRef<str>]) -> BroadcastBuilder {
    let client = session.client().clone();
    let connection = RelayConnection::with_client_session(&client);
    let handler = client.add_handler(Arc::new(connection.clone()));
    let namespace = namespace
        .iter()
        .map(|part| part.as_ref().to_string())
        .collect();
    BroadcastBuilder {
        tracks: BroadcastTracks {
            client,
            broadcast: Broadcast::new(connection, namespace),
            handler,
        },
    }
}

/// Builder for registering tracks before `PUBLISH_NAMESPACE` so immediate `SUBSCRIBE`s succeed.
pub struct BroadcastBuilder {
    tracks: BroadcastTracks,
}

impl BroadcastBuilder {
    /// Register a track to serve `SUBSCRIBE` and `FETCH`. Fails if `options.publish` is true
    /// (publish tracks after `announce()`).
    pub async fn publish_track(
        &self,
        name: &str,
        options: PublishTrackOptions,
    ) -> anyhow::Result<TrackWriter> {
        anyhow::ensure!(
            !options.publish,
            "a PUBLISH follows the namespace: publish the track after announce"
        );
        self.tracks.publish_track(name, options).await
    }

    pub async fn event_timeline(
        &self,
        name: &str,
        retention: Retention,
    ) -> anyhow::Result<EventTimeline> {
        self.tracks.event_timeline(name, retention).await
    }

    /// PUBLISH_NAMESPACE (draft-14 §9.23). Fails when the relay refuses it.
    pub async fn announce(self) -> anyhow::Result<LocalBroadcast> {
        self.tracks.broadcast.announce().await?;
        Ok(LocalBroadcast {
            tracks: self.tracks,
        })
    }
}

/// Published namespace with MSF media sources. `add_media_source` and dropping without `close`
/// spawn tasks (the latter closes the broadcast), so call both inside the tokio runtime.
pub struct LocalBroadcast {
    tracks: BroadcastTracks,
}

impl LocalBroadcast {
    /// As `BroadcastBuilder::publish_track`, with `options.publish` too.
    pub async fn publish_track(
        &self,
        name: &str,
        options: PublishTrackOptions,
    ) -> anyhow::Result<TrackWriter> {
        self.tracks.publish_track(name, options).await
    }

    pub async fn event_timeline(
        &self,
        name: &str,
        retention: Retention,
    ) -> anyhow::Result<EventTimeline> {
        self.tracks.event_timeline(name, retention).await
    }

    pub fn add_media_source(&self, options: MediaSourceOptions) -> MediaSource {
        MediaSource::new(&self.tracks.broadcast, options)
    }

    /// Ends the media sources' tracks with PUBLISH_DONE, then the catalog
    /// (draft-ietf-moq-msf-02 §11.4), then withdraws the namespace with
    /// PUBLISH_NAMESPACE_DONE (draft-14 §9.26). The media sources stop: their
    /// pushes fail from now on. Every step runs even when one fails, as once
    /// the session ended; the first failure is returned.
    pub async fn close(self) -> anyhow::Result<()> {
        self.tracks.broadcast.close().await
    }
}

impl Drop for LocalBroadcast {
    fn drop(&mut self) {
        if self.tracks.broadcast.is_closed() {
            return;
        }
        let closing = self.tracks.broadcast.close();
        let track_namespace = self.tracks.broadcast.namespace().join("/");
        executor::spawn("moq-wasm-broadcast-close", async move {
            if let Err(error) = closing.await {
                tracing::warn!(error = %format!("{error:#}"), track_namespace, "closing the broadcast failed");
            }
        });
    }
}

struct BroadcastTracks {
    client: Arc<client::Session>,
    broadcast: Broadcast,
    handler: HandlerId,
}

impl LocalBroadcast {
    pub(crate) fn broadcast(&self) -> &Broadcast {
        &self.tracks.broadcast
    }
}

impl BroadcastTracks {
    async fn publish_track(
        &self,
        name: &str,
        options: PublishTrackOptions,
    ) -> anyhow::Result<TrackWriter> {
        self.client
            .publish_track(self.broadcast.namespace(), name, options)
            .await
    }

    async fn event_timeline(
        &self,
        name: &str,
        retention: Retention,
    ) -> anyhow::Result<EventTimeline> {
        let options = PublishTrackOptions {
            retention,
            ..PublishTrackOptions::default()
        };
        EventTimeline::open(self.publish_track(name, options).await?).await
    }
}

impl Drop for BroadcastTracks {
    fn drop(&mut self) {
        self.client.remove_handler(self.handler);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        media::MediaSourceError,
        test_support::{TEST_TIMEOUT, TestRelay},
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
    async fn close_ends_the_media_tracks_before_withdrawing_the_namespace() {
        // Arrange: a media source whose video the relay took
        let mut relay = TestRelay::spawn("close-media");
        let session = relay.connect().await;
        let broadcast = create_broadcast(&session, &["anon", "robot"])
            .announce()
            .await
            .unwrap();
        let source = broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            ..MediaSourceOptions::new("camera")
        });
        source.configure_video("vp8").unwrap();
        source
            .push_video(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 64, 0, 48, 0][..], 0)
            .unwrap();
        while relay.next_request().await != "PUBLISH anon/robot/video" {}

        // Act
        broadcast.close().await.unwrap();
        let mut requests = Vec::new();
        loop {
            let request = relay.next_request().await;
            if request == "PUBLISH_NAMESPACE_DONE anon/robot" {
                break;
            }
            requests.push(request);
        }

        // Assert: the video and the catalog, whether or not the relay answered their PUBLISH yet
        let ended = requests
            .iter()
            .filter(|request| request.starts_with("PUBLISH_DONE "))
            .count();
        assert!(ended >= 2, "{requests:?}");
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
