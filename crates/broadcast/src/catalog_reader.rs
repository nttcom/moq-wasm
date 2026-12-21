use anyhow::{Context, Result};
use moqt::{
    Session, Subscriber, Subscription, TrackName, TrackNamespace, TrackReader, client,
    subscribe::SubscribeOption,
};
use msf::Catalog;
use secure_objects::FullTrackName;

use crate::{
    e2ee::{NamespaceKeys, ensure_draft18, unprotect_received_object},
    namespace_path::parse_namespace_path,
    selection::{Selection, TrackChoice, select_tracks},
};

/// Yields the catalog's current group from the joining FETCH
/// (draft-ietf-moq-msf-02 §5), then later objects from the subscription,
/// whose first stream arrives with the next catalog object, up to 30 s later.
/// Dropping it ends the subscription.
pub struct CatalogReader {
    track_namespace: TrackNamespace,
    reader: TrackReader,
    active: Option<ActiveSubscription>,
    keys: Option<NamespaceKeys>,
    full_track_name: Option<FullTrackName>,
}

struct ActiveSubscription {
    subscriber: Subscriber,
    subscription: Subscription,
}

impl ActiveSubscription {
    async fn unsubscribe(&self) {
        if let Err(error) = self.subscriber.unsubscribe(&self.subscription).await {
            tracing::debug!(
                request_id = self.subscription.request_id(),
                %error,
                "catalog UNSUBSCRIBE failed"
            );
        }
    }
}

impl CatalogReader {
    pub async fn open(session: &Session, namespace: &str) -> Result<Self> {
        Self::open_with_subscriber(session.subscriber(), namespace).await
    }

    /// Opens the catalog track and decrypts its objects with `keys`; fails on
    /// a session that did not negotiate MoQT draft-18.
    pub async fn open_with_keys(
        session: &client::Session,
        namespace: &str,
        keys: NamespaceKeys,
    ) -> Result<Self> {
        ensure_draft18(session.version())?;
        Self::open_inner(session.subscriber(), namespace, Some(keys)).await
    }

    pub(crate) async fn open_with_subscriber(
        subscriber: Subscriber,
        namespace: &str,
    ) -> Result<Self> {
        Self::open_inner(subscriber, namespace, None).await
    }

    pub(crate) async fn open_with_subscriber_and_keys(
        subscriber: Subscriber,
        namespace: &str,
        keys: NamespaceKeys,
    ) -> Result<Self> {
        Self::open_inner(subscriber, namespace, Some(keys)).await
    }

    async fn open_inner(
        mut subscriber: Subscriber,
        namespace: &str,
        keys: Option<NamespaceKeys>,
    ) -> Result<Self> {
        let track_namespace = parse_namespace_path(namespace);
        let full_track_name = keys
            .as_ref()
            .map(|_| {
                FullTrackName::new(
                    track_namespace.clone(),
                    TrackName::from(msf::CATALOG_TRACK_NAME),
                )
            })
            .transpose()?;
        let (subscription, reader) = subscriber
            .subscribe_current_group(
                track_namespace.clone(),
                TrackName::from(msf::CATALOG_TRACK_NAME),
                SubscribeOption::default(),
            )
            .await
            .with_context(|| {
                format!(
                    "failed to subscribe {namespace}/{}",
                    msf::CATALOG_TRACK_NAME
                )
            })?;
        Ok(Self {
            track_namespace,
            reader,
            active: Some(ActiveSubscription {
                subscriber,
                subscription,
            }),
            keys,
            full_track_name,
        })
    }

    /// Unsubscribes the catalog track and returns `subscriber` for the tracks
    /// read next.
    pub(crate) async fn into_subscriber(mut self) -> Subscriber {
        let active = self
            .active
            .take()
            .expect("a CatalogReader holds its subscription until consumed");
        active.unsubscribe().await;
        active.subscriber
    }

    /// `Ok(None)` once the catalog track has ended.
    pub async fn next(&mut self) -> Result<Option<Catalog>> {
        loop {
            let Some(object) = self.reader.next_object().await? else {
                return Ok(None);
            };
            let object = match (&self.keys, &self.full_track_name) {
                (Some(keys), Some(track)) => {
                    match unprotect_received_object(track, keys, object.into()) {
                        Ok(object) => object,
                        Err(_) => continue,
                    }
                }
                _ => object.into(),
            };
            return Catalog::parse(&object.payload)
                .map(Some)
                .context("catalog is not MSF JSON");
        }
    }

    /// The tracks `choice` selects from the next catalog that lists any,
    /// skipping catalogs that list none; `Ok(None)` once the catalog track has
    /// ended. Fails as `next` and `select_tracks` do.
    pub async fn next_selection(&mut self, choice: TrackChoice<'_>) -> Result<Option<Selection>> {
        while let Some(catalog) = self.next().await? {
            if let Some(selection) = select_tracks(&catalog, choice)? {
                return Ok(Some(selection));
            }
            tracing::info!(
                track_namespace = %self.track_namespace,
                "waiting for the catalog to list a selectable track"
            );
        }
        Ok(None)
    }
}

impl Drop for CatalogReader {
    fn drop(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        drop(moqt::executor::spawn(
            "broadcast-catalog-unsubscribe",
            async move { active.unsubscribe().await },
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, LazyLock},
        time::Duration,
    };

    use bytes::Bytes;
    use mediapack::loc::VideoCodec;
    use moqt::publish::{GroupBoundary, OutgoingObject, Retention};
    use msf::{KnownPackaging, KnownTrackRole, Track};

    use super::*;
    use crate::selection::VideoTrack;
    use crate::test_support::{FakePublisher, connect};

    const NAMESPACE: &str = "anon/room/alice";
    static TRACK_NAMESPACE: LazyLock<TrackNamespace> =
        LazyLock::new(|| parse_namespace_path(NAMESPACE));
    static CATALOG: LazyLock<TrackName> =
        LazyLock::new(|| TrackName::from(msf::CATALOG_TRACK_NAME));

    fn catalog(generated_at_ms: u64) -> Bytes {
        Bytes::from(serde_json::to_vec(&Catalog::new(Vec::new(), generated_at_ms)).unwrap())
    }

    fn catalog_with_video() -> Bytes {
        let mut track = Track::new("video", KnownPackaging::Loc, true);
        track.role = Some(KnownTrackRole::Video.into());
        track.codec = Some("avc1.42C01E".to_string());
        track.bitrate = Some(1_000_000);
        track.framerate = Some(30.0);
        Bytes::from(serde_json::to_vec(&Catalog::new(vec![track], 0)).unwrap())
    }

    async fn open_reader(publisher: &mut FakePublisher) -> (Arc<Session>, CatalogReader) {
        let session = connect(&publisher.url).await;
        let reader = CatalogReader::open(&session, NAMESPACE).await.unwrap();
        assert_eq!(publisher.next_served().await, msf::CATALOG_TRACK_NAME);
        (session, reader)
    }

    async fn next_selection(reader: &mut CatalogReader) -> Option<Selection> {
        tokio::time::timeout(
            Duration::from_secs(5),
            reader.next_selection(TrackChoice::default()),
        )
        .await
        .expect("no selection arrived")
        .unwrap()
    }

    async fn next_catalog(reader: &mut CatalogReader) -> Catalog {
        tokio::time::timeout(Duration::from_secs(5), reader.next())
            .await
            .expect("no catalog object arrived")
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn the_joined_group_is_read_from_the_fetch_then_from_the_subscription() {
        // Arrange
        let mut publisher = FakePublisher::spawn("catalog-reader-joined");
        let origin = publisher.origin.clone();
        origin
            .ensure_track(&TRACK_NAMESPACE, &CATALOG, 0, Retention::NewestOnly)
            .await
            .unwrap();
        let write = |group, payload| {
            origin.write(
                &TRACK_NAMESPACE,
                &CATALOG,
                OutgoingObject::plain(group, payload),
            )
        };
        write(GroupBoundary::Next, catalog(1)).await.unwrap();
        let session = connect(&publisher.url).await;
        let mut reader = CatalogReader::open(&session, NAMESPACE).await.unwrap();
        assert_eq!(publisher.next_served().await, msf::CATALOG_TRACK_NAME);

        // Act
        let fetched = next_catalog(&mut reader).await;
        write(GroupBoundary::Within, catalog(2)).await.unwrap();
        let subscribed = next_catalog(&mut reader).await;

        // Assert
        assert_eq!(fetched, Catalog::new(Vec::new(), 1));
        assert_eq!(subscribed, Catalog::new(Vec::new(), 2));
        session.close().await;
    }

    #[tokio::test]
    async fn next_selection_skips_catalogs_that_list_no_selectable_track() {
        // Arrange
        let mut publisher = FakePublisher::spawn("catalog-reader-skips");
        let origin = publisher.origin.clone();
        origin
            .ensure_track(&TRACK_NAMESPACE, &CATALOG, 0, Retention::NewestOnly)
            .await
            .unwrap();
        let write = |group, payload| {
            origin.write(
                &TRACK_NAMESPACE,
                &CATALOG,
                OutgoingObject::plain(group, payload),
            )
        };
        write(GroupBoundary::Next, catalog(1)).await.unwrap();
        let (session, mut reader) = open_reader(&mut publisher).await;

        // Act
        write(GroupBoundary::Within, catalog_with_video())
            .await
            .unwrap();
        let selection = next_selection(&mut reader).await;

        // Assert
        assert_eq!(
            selection,
            Some(Selection {
                video: Some(VideoTrack {
                    name: "video".to_string(),
                    codec: VideoCodec::H264,
                }),
                audio: None,
            })
        );
        session.close().await;
    }

    #[tokio::test]
    async fn dropping_a_reader_ends_its_catalog_subscription() {
        // Arrange
        let mut publisher = FakePublisher::spawn("catalog-reader-drop");
        let origin = publisher.origin.clone();
        origin
            .ensure_track(&TRACK_NAMESPACE, &CATALOG, 0, Retention::NewestOnly)
            .await
            .unwrap();
        origin
            .write(
                &TRACK_NAMESPACE,
                &CATALOG,
                OutgoingObject::plain(GroupBoundary::Next, catalog(1)),
            )
            .await
            .unwrap();
        let mut subscribed = origin.subscribed(&TRACK_NAMESPACE, &CATALOG).await;
        let (session, first) = open_reader(&mut publisher).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !*subscribed.borrow_and_update() {
                subscribed.changed().await.unwrap();
            }
        })
        .await
        .expect("the publisher did not see the first subscription");

        // Act: drop the first reader, then open a second one on the same session
        drop(first);
        let unsubscribed = tokio::time::timeout(Duration::from_secs(5), async {
            while *subscribed.borrow_and_update() {
                subscribed.changed().await.unwrap();
            }
        })
        .await;
        let second = CatalogReader::open(&session, NAMESPACE).await.unwrap();
        assert_eq!(publisher.next_served().await, msf::CATALOG_TRACK_NAME);
        let live_after_reopen = *subscribed.borrow_and_update();
        drop(second);
        let unsubscribed_again = tokio::time::timeout(Duration::from_secs(5), async {
            while *subscribed.borrow_and_update() {
                subscribed.changed().await.unwrap();
            }
        })
        .await;

        // Assert: no subscription stays live after its reader is dropped
        assert!(
            unsubscribed.is_ok(),
            "the first catalog subscription is still live after dropping its reader"
        );
        assert!(
            live_after_reopen,
            "the second catalog subscription is not live"
        );
        assert!(
            unsubscribed_again.is_ok(),
            "the second catalog subscription is still live after dropping its reader"
        );
        session.close().await;
    }

    #[tokio::test]
    async fn next_selection_is_none_once_the_catalog_track_ends() {
        // Arrange
        let mut publisher = FakePublisher::spawn("catalog-reader-ends");
        let origin = publisher.origin.clone();
        origin
            .ensure_track(&TRACK_NAMESPACE, &CATALOG, 0, Retention::NewestOnly)
            .await
            .unwrap();
        let write = |group, payload| {
            origin.write(
                &TRACK_NAMESPACE,
                &CATALOG,
                OutgoingObject::plain(group, payload),
            )
        };
        write(GroupBoundary::Next, catalog(1)).await.unwrap();
        let (session, mut reader) = open_reader(&mut publisher).await;

        // Act: a subscription stream lets PUBLISH_DONE end the track without the 10 s grace
        write(GroupBoundary::Within, catalog(2)).await.unwrap();
        origin.end_track(&TRACK_NAMESPACE, &CATALOG).await.unwrap();
        let selection = next_selection(&mut reader).await;

        // Assert
        assert_eq!(selection, None);
        session.close().await;
    }
}
