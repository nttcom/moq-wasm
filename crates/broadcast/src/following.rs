use std::{collections::VecDeque, sync::Arc, time::Duration};

use anyhow::Context;
use futures_util::FutureExt;
use moqt::{
    TrackName, TrackNamespace,
    client::{
        self, GroupStartOptions, ReceivedObject, RequestError, SubscribeOptions, Subscription,
    },
    executor,
};
use msf::Catalog;
use serde_json::Value;

use crate::e2ee::{E2eeError, NamespaceKeys, TrackDecryption};

/// How long a followed track waits before subscribing again after the track
/// ends or a `SUBSCRIBE` fails.
pub const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);

/// The default DELIVERY TIMEOUT (draft-14 §9.2.1.2) of a followed track: the
/// relay drops an object that would arrive later.
pub const DEFAULT_DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);

/// How a followed track starts its `SUBSCRIBE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackStart {
    /// A plain `SUBSCRIBE` from the largest object (draft-14 §9.7).
    LargestObject {
        /// The Subscriber Priority (draft-14 §7.2).
        priority: u8,
        /// The DELIVERY TIMEOUT (draft-14 §9.2.1.2); `None` has every object
        /// sent.
        delivery_timeout: Option<Duration>,
    },
    /// A joining `FETCH` of the current group (draft-14 §9.16.2).
    CurrentGroup {
        priority: u8,
        delivery_timeout: Option<Duration>,
    },
}

/// Follows a remote track: starts with `TrackStart`, and subscribes again
/// `RESUBSCRIBE_DELAY` after the track ends or a `SUBSCRIBE` fails.
pub struct TrackFollower {
    client: Arc<client::Session>,
    namespace: Vec<String>,
    track_name: String,
    start: TrackStart,
    subscription: Option<Subscription>,
    decryption: Option<TrackDecryption>,
}

impl TrackFollower {
    /// Follows `track_name` in `namespace`, starting with `start`; the first
    /// `next` subscribes.
    pub fn new(
        client: Arc<client::Session>,
        namespace: Vec<String>,
        track_name: impl Into<String>,
        start: TrackStart,
    ) -> Self {
        Self {
            client,
            namespace,
            track_name: track_name.into(),
            start,
            subscription: None,
            decryption: None,
        }
    }

    /// Requires MoQT draft-18 and a track name accepted by Secure Objects.
    pub fn with_keys(mut self, keys: NamespaceKeys) -> Result<Self, E2eeError> {
        self.decryption = TrackDecryption::for_track(
            Some(&keys),
            self.client.version(),
            TrackNamespace::from(self.namespace.as_slice()),
            TrackName::from(self.track_name.as_str()),
        )?;
        Ok(self)
    }

    fn track_namespace(&self) -> String {
        self.namespace.join("/")
    }

    /// The next object. It never ends by itself: once the session is over, it
    /// stays pending.
    pub async fn next(&mut self) -> ReceivedObject {
        loop {
            if self.subscription.is_none() {
                // A session that is over takes no SUBSCRIBE. `unconstrained`:
                // an exhausted task budget would report it as open.
                if tokio::task::unconstrained(self.client.closed())
                    .now_or_never()
                    .is_some()
                {
                    std::future::pending::<()>().await;
                }
                match self.subscribe().await {
                    Ok(subscription) => self.subscription = Some(subscription),
                    Err(error) => {
                        tracing::info!(%error, track_namespace = self.track_namespace(), track_name = self.track_name, "SUBSCRIBE failed, subscribing again")
                    }
                }
            }
            if let Some(subscription) = &self.subscription {
                match subscription.next().await {
                    Ok(Some(object)) => {
                        if let Some(object) =
                            TrackDecryption::decrypt(self.decryption.as_ref(), object)
                        {
                            return object;
                        }
                        continue;
                    }
                    end => {
                        tracing::info!(error = ?end.err().map(|error| format!("{error:#}")), track_namespace = self.track_namespace(), track_name = self.track_name, "track ended, subscribing again")
                    }
                }
            }
            self.subscription = None;
            executor::sleep(RESUBSCRIBE_DELAY).await;
        }
    }

    async fn subscribe(&self) -> Result<Subscription, RequestError> {
        match self.start {
            TrackStart::LargestObject {
                priority,
                delivery_timeout,
            } => {
                let options = SubscribeOptions {
                    priority,
                    delivery_timeout,
                    ..SubscribeOptions::default()
                };
                self.client
                    .subscribe(&self.namespace, &self.track_name, options)
                    .await
            }
            TrackStart::CurrentGroup {
                priority,
                delivery_timeout,
            } => {
                let options = GroupStartOptions {
                    priority,
                    delivery_timeout,
                    ..GroupStartOptions::default()
                };
                self.client
                    .subscribe_current_group(&self.namespace, &self.track_name, options)
                    .await
            }
        }
    }
}

/// The catalogs of a remote broadcast, starting from the one the relay holds
/// (a joining `FETCH`, draft-ietf-moq-msf-02 §5); dropping it unsubscribes.
pub struct CatalogStream {
    subscription: Subscription,
    track_namespace: String,
    newest_group: Option<u64>,
    decryption: Option<TrackDecryption>,
}

impl CatalogStream {
    /// Subscribes to the broadcast's catalog track from its current group.
    /// With `keys`, decrypts with them; requires MoQT draft-18 and a namespace
    /// accepted by Secure Objects.
    pub async fn open(
        client: &client::Session,
        namespace: &[String],
        keys: Option<NamespaceKeys>,
    ) -> Result<Self, E2eeError> {
        let decryption = TrackDecryption::for_track(
            keys.as_ref(),
            client.version(),
            TrackNamespace::from(namespace),
            TrackName::from(msf::CATALOG_TRACK_NAME),
        )?;
        let subscription = client
            .subscribe_current_group(
                namespace,
                msf::CATALOG_TRACK_NAME,
                GroupStartOptions::default(),
            )
            .await?;
        Ok(Self {
            subscription,
            track_namespace: namespace.join("/"),
            newest_group: None,
            decryption,
        })
    }

    /// The next catalog; one from a group older than the newest yielded, or
    /// one that cannot be decrypted, is logged and skipped. `None` once the
    /// catalog track ends. Fails with the reason on a catalog
    /// `msf::Catalog::parse` refuses; a later call reads on after it.
    pub async fn next(&mut self) -> anyhow::Result<Option<Catalog>> {
        while let Some(object) = self.subscription.next().await? {
            let Some(object) = TrackDecryption::decrypt(self.decryption.as_ref(), object) else {
                continue;
            };
            if self
                .newest_group
                .is_some_and(|newest| object.group_id < newest)
            {
                tracing::debug!(
                    track_namespace = %self.track_namespace,
                    group_id = object.group_id,
                    "catalog from older group ignored"
                );
                continue;
            }
            let catalog = Catalog::parse(&object.payload).context("cannot read the catalog")?;
            self.newest_group = Some(object.group_id);
            return Ok(Some(catalog));
        }
        Ok(None)
    }
}

/// The records of an MSF event timeline track (draft-ietf-moq-msf-02 §8),
/// read from the current group's joining `FETCH` and subscribed again on
/// end/failure, skipping objects whose location is not newer than the last
/// one read.
pub struct EventTimelineFollower {
    follower: TrackFollower,
    records: VecDeque<Value>,
    last: Option<(u64, u64)>,
    track_namespace: String,
    track_name: String,
}

impl EventTimelineFollower {
    /// Follows `track_name` in `namespace` with `priority` and
    /// `delivery_timeout` (draft-14 §7.2, §9.2.1.2) on its joining FETCH.
    pub fn new(
        client: Arc<client::Session>,
        namespace: Vec<String>,
        track_name: impl Into<String>,
        priority: u8,
        delivery_timeout: Option<Duration>,
    ) -> Self {
        let track_name = track_name.into();
        Self {
            follower: TrackFollower::new(
                client,
                namespace.clone(),
                track_name.clone(),
                TrackStart::CurrentGroup {
                    priority,
                    delivery_timeout,
                },
            ),
            records: VecDeque::new(),
            last: None,
            track_namespace: namespace.join("/"),
            track_name,
        }
    }

    /// Requires MoQT draft-18 and a track name accepted by Secure Objects.
    pub fn with_keys(mut self, keys: NamespaceKeys) -> Result<Self, E2eeError> {
        self.follower = self.follower.with_keys(keys)?;
        Ok(self)
    }

    /// The next record. An object that is not a JSON array is logged and
    /// skipped. It never ends by itself: once the session is over, it stays
    /// pending.
    pub async fn next(&mut self) -> Value {
        loop {
            if let Some(record) = self.records.pop_front() {
                return record;
            }
            let object = self.follower.next().await;
            let location = (object.group_id, object.object_id);
            if self.last.is_some_and(|last| location <= last) {
                continue;
            }
            self.last = Some(location);
            match serde_json::from_slice::<Vec<Value>>(&object.payload) {
                Ok(records) => self.records.extend(records),
                Err(error) => tracing::warn!(
                    %error,
                    track_namespace = %self.track_namespace,
                    track_name = %self.track_name,
                    "event timeline object ignored"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use moqt::{
        Endpoint, NATIVE, SessionEvent, TrackName,
        client::GroupStartOptions,
        client::SubscribeOptions,
        object::ContentExists,
        publish::{GroupBoundary, OutgoingObject, PublishDoneCode, Retention},
    };
    use msf::{KnownPackaging, KnownTrackRole, Track};
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        parse_namespace_path,
        test_support::{
            FakePublisher, TEST_TIMEOUT, capture_logs, connect, self_signed_server_config,
        },
    };

    const NAMESPACE: &str = "anon/remote";

    fn namespace() -> Vec<String> {
        vec!["anon".into(), "remote".into()]
    }

    async fn client_session(publisher: &FakePublisher) -> Arc<client::Session> {
        Arc::new(client::Session::new(
            Arc::into_inner(connect(&publisher.url).await)
                .expect("the test holds the only reference"),
        ))
    }

    async fn write_track(
        publisher: &FakePublisher,
        track_name: &str,
        first_group_id: u64,
        payload: &[u8],
        group: GroupBoundary,
    ) {
        let namespace = parse_namespace_path(NAMESPACE);
        let name = TrackName::from(track_name);
        publisher
            .origin
            .ensure_track(
                &namespace,
                &name,
                first_group_id,
                Retention::For(TEST_TIMEOUT),
            )
            .await
            .unwrap();
        publisher
            .origin
            .write(
                &namespace,
                &name,
                OutgoingObject::plain(group, Bytes::copy_from_slice(payload)),
            )
            .await
            .unwrap();
    }

    fn catalog_with_track(name: &str) -> Bytes {
        let mut track = Track::new(name, KnownPackaging::Loc, true);
        track.role = Some(KnownTrackRole::Video.into());
        track.codec = Some("avc1.42e01f".to_string());
        track.bitrate = Some(1_000_000);
        track.framerate = Some(30.0);
        Bytes::from(msf::Catalog::new(vec![track], 0).to_json())
    }

    fn follow_start() -> TrackStart {
        TrackStart::LargestObject {
            priority: SubscribeOptions::default().priority,
            delivery_timeout: Some(DEFAULT_DELIVERY_TIMEOUT),
        }
    }

    async fn wait_subscribed(publisher: &FakePublisher, track_name: &str) {
        let mut subscribed = publisher
            .origin
            .subscribed(
                &parse_namespace_path(NAMESPACE),
                &TrackName::from(track_name),
            )
            .await;
        tokio::time::timeout(TEST_TIMEOUT, async {
            while !*subscribed.borrow_and_update() {
                subscribed.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    fn timeline(session: &Arc<client::Session>, name: &str) -> EventTimelineFollower {
        EventTimelineFollower::new(
            session.clone(),
            namespace(),
            name,
            GroupStartOptions::default().priority,
            None,
        )
    }

    #[tokio::test]
    async fn catalogs_start_from_the_one_the_relay_holds_and_fail_on_one_that_is_refused() {
        // Arrange
        let publisher = FakePublisher::spawn("following-catalogs");
        let session = client_session(&publisher).await;
        let catalog = Bytes::from(msf::Catalog::new(Vec::new(), 0).to_json());
        write_track(&publisher, "catalog", 0, &catalog, GroupBoundary::Next).await;
        let mut catalogs = CatalogStream::open(&session, &namespace(), None)
            .await
            .unwrap();

        // Act
        let first = tokio::time::timeout(TEST_TIMEOUT, catalogs.next()).await;
        let draft_03 = br#"{"version":"draft-03","tracks":[]}"#;
        write_track(&publisher, "catalog", 0, draft_03, GroupBoundary::Next).await;
        let refused = tokio::time::timeout(TEST_TIMEOUT, catalogs.next()).await;
        write_track(&publisher, "catalog", 0, &catalog, GroupBoundary::Next).await;
        let later = tokio::time::timeout(TEST_TIMEOUT, catalogs.next()).await;

        // Assert
        assert!(first.unwrap().unwrap().is_some());
        let error = format!("{:#}", refused.unwrap().unwrap_err());
        assert!(
            error.starts_with("cannot read the catalog: ") && error.contains("draft-03"),
            "{error}"
        );
        assert!(later.unwrap().unwrap().is_some());
    }

    #[tokio::test]
    async fn catalogs_skip_a_group_older_than_the_newest_group_read_before() {
        // Arrange: an `OriginalPublisher` never goes back a group, so this
        // publisher numbers each group with a writer of its own
        let endpoint = Endpoint::<NATIVE>::create_server(&self_signed_server_config(
            "following-catalogs-older-group",
        ))
        .unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let (subscribed_sender, mut subscribed) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let session = Arc::new(handshake.accept(&tracing::Span::current()).await.unwrap());
            while let Ok(event) = session.receive_event().await {
                if let SessionEvent::Subscribe(handler) = event {
                    let track_alias = handler
                        .ok(Duration::ZERO, ContentExists::False)
                        .await
                        .unwrap();
                    let subscription = handler.into_subscription(track_alias);
                    let _ = subscribed_sender.send((session.clone(), subscription));
                }
            }
        });
        let session = client::Session::new(
            Arc::into_inner(connect(&url).await).expect("the test holds the only reference"),
        );
        let mut catalogs = CatalogStream::open(&session, &namespace(), None)
            .await
            .unwrap();
        let (server, subscription) = subscribed.recv().await.unwrap();
        let write_group = async |group_id, track_name| {
            let factory = server.publisher().create_stream(&subscription);
            moqt::TrackWriter::new(factory, group_id)
                .write_group(catalog_with_track(track_name))
                .await
                .unwrap();
        };
        write_group(43, "video-newest").await;
        let newest = tokio::time::timeout(TEST_TIMEOUT, catalogs.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Act: the track ends after its second stream
        write_group(42, "video-retired").await;
        server
            .publisher()
            .publish_done(&subscription, PublishDoneCode::TrackEnded, 2, String::new())
            .await
            .unwrap();
        let after_older = tokio::time::timeout(TEST_TIMEOUT, catalogs.next())
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(newest.tracks[0].name, "video-newest");
        assert!(after_older.is_none(), "{after_older:?}");
    }

    async fn next_written(
        publisher: &FakePublisher,
        followed: &mut TrackFollower,
        payload: &[u8],
    ) -> ReceivedObject {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let next = followed.next();
            tokio::pin!(next);
            loop {
                tokio::select! {
                    object = &mut next => return object,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {
                        write_track(publisher, "status", 0, payload, GroupBoundary::Next).await;
                    }
                }
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn follow_stays_pending_without_subscribing_once_the_session_is_over() {
        // Arrange
        let (logs, _guard) = capture_logs(tracing::Level::INFO);
        let publisher = FakePublisher::spawn("following-session-over");
        let session = client_session(&publisher).await;
        write_track(&publisher, "status", 0, b"old", GroupBoundary::Next).await;
        let mut followed =
            TrackFollower::new(session.clone(), namespace(), "status", follow_start());
        next_written(&publisher, &mut followed, b"new").await;
        session.close().await;
        tokio::time::pause();

        // Act / Assert: long enough for many attempts, and dropped and resumed
        // as a `select!` loop would
        for _ in 0..3 {
            let next = tokio::time::timeout(RESUBSCRIBE_DELAY * 10, followed.next()).await;
            assert!(next.is_err(), "{next:?}");
        }
        let logs = logs.text();
        assert!(logs.contains("track ended"), "{logs}");
        assert!(!logs.contains("SUBSCRIBE failed"), "{logs}");
    }

    #[tokio::test]
    async fn follow_yields_the_objects_written_after_it_subscribed() {
        // Arrange
        let publisher = FakePublisher::spawn("following-follow");
        let session = client_session(&publisher).await;
        write_track(&publisher, "status", 0, b"old", GroupBoundary::Next).await;
        let mut followed =
            TrackFollower::new(session.clone(), namespace(), "status", follow_start());

        // Act: the subscription starts after the largest object
        let object = next_written(&publisher, &mut followed, b"new").await;

        // Assert
        assert_eq!(object.payload.as_ref(), b"new");
    }

    #[tokio::test]
    async fn a_followed_track_is_subscribed_again_after_it_ends() {
        // Arrange
        let publisher = FakePublisher::spawn("following-follow-ended");
        let session = client_session(&publisher).await;
        let mut followed =
            TrackFollower::new(session.clone(), namespace(), "status", follow_start());
        next_written(&publisher, &mut followed, b"before").await;

        // Act
        publisher
            .origin
            .end_track(&parse_namespace_path(NAMESPACE), &TrackName::from("status"))
            .await
            .unwrap();
        let object = next_written(&publisher, &mut followed, b"after").await;

        // Assert
        assert_eq!(object.payload.as_ref(), b"after");
    }

    #[tokio::test]
    async fn a_track_followed_before_it_exists_is_received_once_it_is_published() {
        // Arrange: the SUBSCRIBE fails, there is no such track yet
        let publisher = FakePublisher::spawn("following-follow-missing");
        let session = client_session(&publisher).await;
        let mut followed =
            TrackFollower::new(session.clone(), namespace(), "status", follow_start());

        // Act
        let object = next_written(&publisher, &mut followed, b"first").await;

        // Assert
        assert_eq!(object.payload.as_ref(), b"first");
    }

    #[tokio::test]
    async fn a_followed_track_subscribes_with_the_priority_and_delivery_timeout_it_starts_with() {
        for start in [
            TrackStart::LargestObject {
                priority: 7,
                delivery_timeout: Some(Duration::from_millis(300)),
            },
            TrackStart::CurrentGroup {
                priority: 7,
                delivery_timeout: Some(Duration::from_millis(300)),
            },
        ] {
            // Arrange: the track does not exist, so following never yields an object
            let mut publisher = FakePublisher::spawn("following-subscribe-options");
            let session = client_session(&publisher).await;
            let mut followed = TrackFollower::new(session, namespace(), "status", start);

            // Act
            let subscribe = tokio::select! {
                subscribe = publisher.next_subscribe() => subscribe,
                object = followed.next() => panic!("{start:?} yielded {object:?}"),
            };

            // Assert
            assert_eq!(
                (subscribe.priority, subscribe.delivery_timeout),
                (7, Some(Duration::from_millis(300))),
                "{start:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_event_timeline_starts_with_the_records_the_relay_keeps() {
        // Arrange
        let publisher = FakePublisher::spawn("following-event-timeline");
        let session = client_session(&publisher).await;
        write_track(&publisher, "events", 0, b"[]", GroupBoundary::Next).await;
        write_track(
            &publisher,
            "events",
            0,
            br#"[{"T":1,"data":"a"}]"#,
            GroupBoundary::Within,
        )
        .await;
        let mut timeline = timeline(&session, "events");

        // Act
        let kept = tokio::time::timeout(TEST_TIMEOUT, timeline.next())
            .await
            .unwrap();
        write_track(
            &publisher,
            "events",
            0,
            br#"[{"T":2,"data":"b"}]"#,
            GroupBoundary::Within,
        )
        .await;
        let later = tokio::time::timeout(TEST_TIMEOUT, timeline.next())
            .await
            .unwrap();

        // Assert
        assert_eq!(kept, json!({"T": 1, "data": "a"}));
        assert_eq!(later, json!({"T": 2, "data": "b"}));
    }

    #[tokio::test]
    async fn an_event_timeline_skips_objects_read_before_subscribing_again() {
        // Arrange: the current group's first object is empty, and the next is
        // read live after the joining FETCH
        let publisher = FakePublisher::spawn("following-event-timeline-dedup");
        let session = client_session(&publisher).await;
        write_track(&publisher, "events", 0, b"[]", GroupBoundary::Next).await;
        let mut timeline = timeline(&session, "events");
        let first = tokio::time::timeout(TEST_TIMEOUT, async {
            let write_record = async {
                wait_subscribed(&publisher, "events").await;
                write_track(
                    &publisher,
                    "events",
                    0,
                    br#"[{"T":1,"data":"a"}]"#,
                    GroupBoundary::Within,
                )
                .await;
            };
            let (record, ()) = tokio::join!(timeline.next(), write_record);
            record
        })
        .await
        .unwrap();

        // Act: the track ends and the next joining FETCH replays the group
        publisher
            .origin
            .end_track(&parse_namespace_path(NAMESPACE), &TrackName::from("events"))
            .await
            .unwrap();
        write_track(
            &publisher,
            "events",
            0,
            br#"[{"T":2,"data":"b"}]"#,
            GroupBoundary::Within,
        )
        .await;
        let next = tokio::time::timeout(TEST_TIMEOUT, timeline.next())
            .await
            .unwrap();

        // Assert: the replayed objects are skipped
        assert_eq!(first, json!({"T": 1, "data": "a"}));
        assert_eq!(next, json!({"T": 2, "data": "b"}));
    }
}
