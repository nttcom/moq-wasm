use std::{sync::Arc, time::Duration};

use broadcast::following::{
    CatalogStream, DEFAULT_DELIVERY_TIMEOUT, EventTimelineFollower, TrackFollower, TrackStart,
};
use moqt::{
    Version,
    client::{self, GroupStartOptions, ReceivedObject, SubscribeOptions},
};
use serde_json::Value;

use super::catalog::Catalog;
use crate::e2ee::{E2eeError, NamespaceKeys};

/// A namespace another publisher publishes, handed to a `watch_broadcasts`
/// handler.
#[derive(Clone)]
pub struct RemoteBroadcast {
    client: Arc<client::Session>,
    namespace: Vec<String>,
    keys: Option<NamespaceKeys>,
}

/// How `RemoteBroadcast::follow` subscribes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowOptions {
    /// The Subscriber Priority (draft-14 §7.1);
    /// `SubscribeOptions::default().priority` by default.
    pub priority: u8,
    /// The DELIVERY TIMEOUT (draft-14 §9.2.1.2), 2 s by default: on a
    /// congested link the relay drops an object that would arrive later.
    /// `None` has every object sent.
    pub delivery_timeout: Option<Duration>,
}

impl Default for FollowOptions {
    fn default() -> Self {
        Self {
            priority: SubscribeOptions::default().priority,
            delivery_timeout: Some(DEFAULT_DELIVERY_TIMEOUT),
        }
    }
}

/// How `RemoteBroadcast::event_timeline` subscribes. `delivery_timeout` is
/// `None` by default, so every record arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventTimelineOptions {
    pub priority: u8,
    pub delivery_timeout: Option<Duration>,
}

impl Default for EventTimelineOptions {
    fn default() -> Self {
        let defaults = GroupStartOptions::default();
        Self {
            priority: defaults.priority,
            delivery_timeout: defaults.delivery_timeout,
        }
    }
}

impl RemoteBroadcast {
    pub(super) fn new(client: Arc<client::Session>, namespace: Vec<String>) -> Self {
        Self {
            client,
            namespace,
            keys: None,
        }
    }

    /// Decrypts every object with `keys`; requires MoQT draft-18.
    pub fn with_keys(mut self, keys: NamespaceKeys) -> Result<Self, E2eeError> {
        let version = self.client.version();
        if version != Version::Draft18 {
            return Err(E2eeError::UnsupportedMoqtVersion(version));
        }
        self.keys = Some(keys);
        Ok(self)
    }

    pub fn namespace(&self) -> &[String] {
        &self.namespace
    }

    /// Each catalog the publisher writes, starting from the one the relay
    /// holds (a joining FETCH). Fails when the SUBSCRIBE fails.
    pub async fn catalogs(&self) -> Result<Catalogs, E2eeError> {
        let stream = match &self.keys {
            Some(keys) => {
                CatalogStream::open_with_keys(&self.client, &self.namespace, None, keys.clone())
                    .await?
            }
            None => CatalogStream::open(&self.client, &self.namespace, None).await?,
        };
        Ok(Catalogs { stream })
    }

    /// Subscribe to objects written after subscribe, retrying 1 s after track end or failure.
    pub fn follow(&self, name: &str, options: FollowOptions) -> Result<FollowedTrack, E2eeError> {
        let follower = TrackFollower::new(
            self.client.clone(),
            self.namespace.clone(),
            name,
            TrackStart::LargestObject {
                priority: options.priority,
                delivery_timeout: options.delivery_timeout,
            },
        );
        Ok(FollowedTrack {
            follower: match &self.keys {
                Some(keys) => follower.with_keys(keys.clone())?,
                None => follower,
            },
        })
    }

    /// Subscribe to an MSF event timeline (`draft-ietf-moq-msf-02` §8) from the current group via joining `FETCH`,
    /// retrying on end/failure like `follow()`.
    pub fn event_timeline(
        &self,
        name: &str,
        options: EventTimelineOptions,
    ) -> Result<RemoteEventTimeline, E2eeError> {
        let follower = EventTimelineFollower::new(
            self.client.clone(),
            self.namespace.clone(),
            name,
            options.priority,
            options.delivery_timeout,
        );
        Ok(RemoteEventTimeline {
            follower: match &self.keys {
                Some(keys) => follower.with_keys(keys.clone())?,
                None => follower,
            },
        })
    }
}

/// The catalogs of a `RemoteBroadcast`; dropping it unsubscribes.
pub struct Catalogs {
    stream: CatalogStream,
}

impl Catalogs {
    /// The next catalog; one from an older group or one that does not parse
    /// is logged and skipped. `None` once the catalog track ends.
    pub async fn next(&mut self) -> anyhow::Result<Option<Catalog>> {
        Ok(self.stream.next().await?.map(Catalog::from_msf))
    }
}

/// A followed track, read with `next`; dropping it unsubscribes.
pub struct FollowedTrack {
    follower: TrackFollower,
}

impl FollowedTrack {
    /// The next object. It never ends by itself.
    pub async fn next(&mut self) -> ReceivedObject {
        self.follower.next().await
    }
}

/// The records of an event timeline track, read with `next`; dropping it
/// unsubscribes.
pub struct RemoteEventTimeline {
    follower: EventTimelineFollower,
}

impl RemoteEventTimeline {
    /// The next record. An object that is not a JSON array is logged and
    /// skipped. It never ends by itself.
    pub async fn next(&mut self) -> Value {
        self.follower.next().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        e2ee::{CipherSuite, KeyId, NamespaceKeys, TrackBaseKey},
        test_support::TestRelay,
    };

    fn base_key(byte: u8) -> TrackBaseKey {
        TrackBaseKey::from_bytes(CipherSuite::Aes128GcmSha256_128, &[byte; 16]).unwrap()
    }

    #[tokio::test]
    async fn with_keys_refuses_draft14_on_a_remote_broadcast() {
        // Arrange: TestRelay speaks draft-14 only
        let relay = TestRelay::spawn("e2ee-draft14-remote");
        let session = relay.connect().await;
        let remote = RemoteBroadcast::new(
            session.client().clone(),
            vec!["anon".to_string(), "room".to_string()],
        );
        let keys = NamespaceKeys::new(KeyId::new(1), base_key(1));

        // Act
        let result = remote.with_keys(keys);

        // Assert
        assert!(matches!(
            result,
            Err(E2eeError::UnsupportedMoqtVersion(Version::Draft14))
        ));
    }
}
