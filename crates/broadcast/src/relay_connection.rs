mod catalog_refresh_task;
mod catalog_track;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use moqt::{
    RequestErrorCode, SessionEvent, TrackName, TrackNamespace, TransportStats,
    client::{self, EventHandler, HandlerId},
    executor,
    publish::{OriginalPublisher, OutgoingObject, Retention, TrackDemand},
    subscribe::SubscribeHandler,
};
use msf::{CATALOG_TRACK_NAME, Track};
use tokio::sync::{Mutex, Notify, mpsc, watch};

use crate::{
    broadcast::{AnnounceError, CatalogMetadata, build_catalog},
    namespace_path::join_namespace,
    stream_ledger::{StreamLedger, StreamRecord},
};
use catalog_refresh_task::CatalogRefreshTask;
use catalog_track::CatalogTrack;

/// Matches the relay's default RELAY_CACHE_TTL_SECS, so a FETCH the relay
/// forwards for a range it never cached can still be answered here.
const FETCH_CACHE_RETENTION: Duration = Duration::from_secs(60);

/// What one broadcast publishes in its namespace.
#[derive(Default)]
struct NamespaceState {
    track_namespace: TrackNamespace,
    /// The fields joined with `/`, as the catalog names the namespace.
    namespace_path: String,
    announced: bool,
    /// From the announce on, until `CatalogTrack::end`.
    catalog: Option<CatalogMetadata>,
    /// Once the catalog has been sent, whether it was sent since the previous
    /// `CatalogRefreshTask` tick.
    catalog_sent_since_tick: Option<bool>,
    /// The tracks a SUBSCRIBE is accepted for before the catalog lists them.
    declared_tracks: HashSet<String>,
    /// The tracks PUBLISH has been sent for. The origin keeps them after
    /// `remove_track`, so `serve_subscribe` rejects a SUBSCRIBE for one that
    /// is not subscribable, which the origin would serve.
    published_tracks: HashSet<String>,
    /// Whether a SUBSCRIBE has been accepted. Dropped on disconnect and on
    /// close, which ends every wait for one.
    subscribed: Option<watch::Sender<bool>>,
    /// The retention each offered event timeline was offered with, which the
    /// origin keeps it for instead of `FETCH_CACHE_RETENTION`.
    offered_retentions: HashMap<String, Retention>,
    /// The tracks `send_object` and `send_group` set to subgroup delivery.
    subgroup_tracks: HashSet<String>,
    disconnected: bool,
    /// Set by `ConnectedRelay::close`; nothing is added or sent after it.
    closed: bool,
}

impl NamespaceState {
    fn new(track_namespace: TrackNamespace, namespace_path: String) -> Self {
        Self {
            track_namespace,
            namespace_path,
            ..Self::default()
        }
    }

    fn disconnect(&mut self) {
        self.disconnected = true;
        self.subscribed = None;
    }

    fn close(&mut self) {
        self.closed = true;
        self.subscribed = None;
    }

    /// Fails once the session ended or the broadcast was closed.
    fn ensure_open(&self) -> Result<()> {
        if self.disconnected {
            bail!("MoQ publisher disconnected");
        }
        if self.closed {
            bail!("the broadcast was closed");
        }
        Ok(())
    }

    /// Every track a subscriber may hold but the catalog: the ones it lists,
    /// declares or has sent PUBLISH for.
    fn tracks(&self) -> Result<Vec<String>> {
        let mut tracks: BTreeSet<String> = match &self.catalog {
            Some(metadata) => catalog_track_names(&self.namespace_path, metadata)?,
            None => HashSet::new(),
        }
        .into_iter()
        .collect();
        tracks.extend(self.declared_tracks.iter().cloned());
        tracks.extend(self.published_tracks.iter().cloned());
        tracks.remove(CATALOG_TRACK_NAME);
        Ok(tracks.into_iter().collect())
    }

    fn subscribed_sender(&mut self) -> &watch::Sender<bool> {
        self.subscribed
            .get_or_insert_with(|| watch::channel(false).0)
    }

    /// The catalog once the announce has started, the declared tracks, and
    /// the tracks the catalog lists, published or not: a relay that no longer
    /// takes a track from its PUBLISH subscribes to it.
    fn subscribable(&self, track_name: &str) -> bool {
        if track_name == CATALOG_TRACK_NAME {
            return self.catalog.is_some();
        }
        if self.declared_tracks.contains(track_name) {
            return true;
        }
        self.catalog
            .as_ref()
            .and_then(|metadata| catalog_track_names(&self.namespace_path, metadata).ok())
            .is_some_and(|track_names| track_names.contains(track_name))
    }

    /// The retention the origin keeps the track's objects for. The catalog
    /// is kept for as long as the publisher runs, because a viewer that
    /// joins a subscription the relay already holds can only obtain it by
    /// FETCH, however long ago it was published.
    fn retention(&self, track_name: &str) -> Retention {
        if track_name == CATALOG_TRACK_NAME {
            return Retention::NewestOnly;
        }
        self.offered_retentions
            .get(track_name)
            .copied()
            .unwrap_or(Retention::For(FETCH_CACHE_RETENTION))
    }

    /// Takes `track_name` out of the catalog and returns the tracks the
    /// catalog no longer lists, or `None` when it did not list the track.
    fn remove_track(&mut self, track_name: &str) -> Result<Option<Vec<String>>> {
        let Some(metadata) = self.catalog.as_mut() else {
            return Ok(None);
        };
        let before = catalog_track_names(&self.namespace_path, metadata)?;
        if !metadata.remove_track(track_name) {
            return Ok(None);
        }
        let after = catalog_track_names(&self.namespace_path, metadata)?;
        Ok(Some(before.difference(&after).cloned().collect()))
    }

    /// Whether a tick resends the catalog: one sent before, but not since the
    /// previous tick. Marks it unsent for the next tick.
    fn take_refresh_due(&mut self) -> bool {
        self.catalog_sent_since_tick
            .as_mut()
            .is_some_and(|sent| !std::mem::take(sent))
    }

    fn catalog_sent(&self) -> bool {
        self.catalog_sent_since_tick.is_some()
    }
}

/// What a `Broadcast` publishes on its client session: the requests it
/// answers there through its handler, and the catalog it keeps fresh.
pub(crate) struct ConnectedRelay {
    client: Arc<client::Session>,
    handler: HandlerId,
    origin: OriginalPublisher,
    namespace: Vec<String>,
    track_namespace: TrackNamespace,
    namespace_path: String,
    state: Arc<Mutex<NamespaceState>>,
    /// Held from checking `announced` until the answer, so concurrent
    /// announces share one PUBLISH_NAMESPACE and `close` withdraws the
    /// namespace of one still running.
    announcing: Mutex<()>,
    catalog: Arc<CatalogTrack>,
    _catalog_refresh: CatalogRefreshTask,
    ledger: StreamLedger,
}

/// Answers the requests for the tracks of a `ConnectedRelay` before the
/// session's `OriginalPublisher` does.
struct RelayEvents {
    origin: OriginalPublisher,
    state: Arc<Mutex<NamespaceState>>,
    ledger: StreamLedger,
}

impl ConnectedRelay {
    /// Adds its handler to `client`, after the handlers added before, and
    /// writes into `client`'s `OriginalPublisher`. Natively, call inside a
    /// tokio runtime: it spawns the catalog refresh.
    // The browser session is !Send, but wasm32 runs on one thread.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn new(client: &Arc<client::Session>, namespace: Vec<String>) -> Self {
        let origin = client.original_publisher().clone();
        let track_namespace = TrackNamespace::from(namespace.as_slice());
        let namespace_path = join_namespace(&namespace);
        let ledger = StreamLedger::default();
        let state = Arc::new(Mutex::new(NamespaceState::new(
            track_namespace.clone(),
            namespace_path.clone(),
        )));
        let handler = client.add_handler(Arc::new(RelayEvents {
            origin: origin.clone(),
            state: state.clone(),
            ledger: ledger.clone(),
        }));
        let catalog = Arc::new(CatalogTrack::new(
            client.clone(),
            origin.clone(),
            namespace.clone(),
            track_namespace.clone(),
            state.clone(),
            ledger.clone(),
        ));
        Self {
            client: client.clone(),
            handler,
            origin,
            namespace,
            track_namespace,
            namespace_path,
            state,
            announcing: Mutex::new(()),
            _catalog_refresh: CatalogRefreshTask::run(catalog.clone()),
            catalog,
            ledger,
        }
    }

    pub(crate) fn client(&self) -> &Arc<client::Session> {
        &self.client
    }

    pub(crate) fn namespace(&self) -> &[String] {
        &self.namespace
    }

    pub(crate) fn streams(&self) -> Vec<StreamRecord> {
        self.ledger.snapshot()
    }

    pub(crate) fn transport_stats(&self) -> TransportStats {
        self.client.transport_stats()
    }

    /// Later requests for the tracks reach the session's `OriginalPublisher`.
    fn stop_answering(&self) {
        self.client.remove_handler(self.handler);
    }

    /// MSF draft-02 §11.4: PUBLISH_DONE for every track but the catalog, then
    /// for the catalog, then PUBLISH_NAMESPACE_DONE unless the session
    /// withdrew the namespace already; then stops answering. Nothing is added
    /// or sent from the start. A failed step does not stop the others; the
    /// first failure is returned. Does nothing the second time.
    pub(crate) async fn close(&self) -> Result<()> {
        let tracks = {
            let mut state = self.state.lock().await;
            if state.closed {
                return Ok(());
            }
            state.close();
            state.tracks()
        };
        let (tracks, mut result) = match tracks {
            Ok(tracks) => (tracks, Ok(())),
            Err(error) => (Vec::new(), Err(error)),
        };
        for track_name in &tracks {
            result = result.and(
                self.origin
                    .end_track(&self.track_namespace, &TrackName::from(track_name))
                    .await,
            );
            self.ledger.finish(track_name);
        }
        result = result.and(self.catalog.end().await);
        {
            // An announce that passed `ensure_open` before the close counts as
            // announced only once its PUBLISH_NAMESPACE is written: wait for it.
            let _announcing = self.announcing.lock().await;
            if self.client.announces(&self.namespace) {
                result = result.and(self.client.unannounce(&self.namespace).await);
            }
        }
        self.stop_answering();
        tracing::info!(track_namespace = %self.track_namespace, "broadcast closed");
        result
    }

    /// Runs `OriginalPublisher::withdraw_publish` for each of `track_names`.
    pub(crate) async fn withdraw_publishes(&self, track_names: &[String]) {
        for track_name in track_names {
            self.origin
                .withdraw_publish(&self.track_namespace, &TrackName::from(track_name))
                .await;
        }
    }

    pub(crate) async fn announce(&self) -> Result<(), AnnounceError> {
        let _announcing = self.announcing.lock().await;
        let announce_needed = {
            let mut guard = self.state.lock().await;
            guard.ensure_open().map_err(AnnounceError::Other)?;
            guard.catalog.get_or_insert_default();
            !guard.announced
        };

        if announce_needed {
            self.client
                .announce(&self.namespace)
                .await
                .map_err(|error| AnnounceError::Request {
                    namespace: self.namespace_path.clone(),
                    failure: error.failure,
                })?;
            self.state.lock().await.announced = true;
        }
        Ok(())
    }

    pub(crate) async fn send_object(
        &self,
        track_name: &str,
        object: OutgoingObject,
    ) -> Result<bool> {
        self.origin_track(track_name).await?;
        let bytes = object.payload.len();
        let outcome = self
            .origin
            .write(&self.track_namespace, &TrackName::from(track_name), object)
            .await?;
        Ok(self.ledger.record_object(track_name, &outcome, bytes))
    }

    pub(crate) async fn send_group(&self, track_name: &str, payload: Bytes) -> Result<bool> {
        self.origin_track(track_name).await?;
        let bytes = payload.len();
        let outcome = self
            .origin
            .write_group(&self.track_namespace, &TrackName::from(track_name), payload)
            .await?;
        Ok(self.ledger.record_group(track_name, &outcome, bytes))
    }

    /// Registers the track with the origin to send the objects this writes
    /// on subgroup streams. Fails once disconnected or closed, and for a
    /// track a `client::Session` registered under the same name with another
    /// retention or sent datagrams on, as `ensure_origin_track` and
    /// `OriginalPublisher::set_delivery` do.
    async fn origin_track(&self, track_name: &str) -> Result<()> {
        let (retention, on_subgroups) = {
            let state = self.state.lock().await;
            state.ensure_open()?;
            (
                state.retention(track_name),
                state.subgroup_tracks.contains(track_name),
            )
        };
        ensure_origin_track(&self.origin, &self.track_namespace, track_name, retention).await?;
        if !on_subgroups {
            self.origin
                .set_delivery(&self.track_namespace, &TrackName::from(track_name), false)
                .await?;
            self.state
                .lock()
                .await
                .subgroup_tracks
                .insert(track_name.to_string());
        }
        Ok(())
    }

    /// `ensure_origin_track` with the retention the broadcast keeps the
    /// track for.
    async fn register_track(&self, track_name: &str) -> Result<()> {
        let retention = self.state.lock().await.retention(track_name);
        ensure_origin_track(&self.origin, &self.track_namespace, track_name, retention).await
    }

    pub(crate) async fn accept_new_group_requests(
        &self,
        track_name: &str,
        requested: Arc<Notify>,
    ) -> Result<()> {
        self.register_track(track_name).await?;
        self.origin
            .accept_new_group_requests(
                &self.track_namespace,
                &TrackName::from(track_name),
                requested,
            )
            .await
    }

    pub(crate) async fn subscribed(&self, track_name: &str) -> watch::Receiver<bool> {
        self.origin
            .subscribed(&self.track_namespace, &TrackName::from(track_name))
            .await
    }

    pub(crate) async fn publish_on_demand(
        &self,
        track_name: &str,
        demand_sender: mpsc::UnboundedSender<TrackDemand>,
    ) -> Result<()> {
        self.register_track(track_name).await?;
        self.origin
            .publish_on_demand(
                &self.track_namespace,
                &TrackName::from(track_name),
                demand_sender,
            )
            .await
    }

    /// Registers the tracks before the announce, after which the relay may
    /// forward a SUBSCRIBE for them at once.
    pub(crate) async fn declare_tracks(&self, track_names: &[String]) -> Result<()> {
        self.state
            .lock()
            .await
            .declared_tracks
            .extend(track_names.iter().cloned());
        Ok(self.announce().await?)
    }

    pub(crate) async fn wait_for_subscriber(&self) -> Result<()> {
        let mut subscribed = {
            let mut guard = self.state.lock().await;
            guard.ensure_open()?;
            guard.subscribed_sender().subscribe()
        };
        subscribed
            .wait_for(|subscribed| *subscribed)
            .await
            .context("MoQ publisher disconnected")?;
        Ok(())
    }

    pub(crate) async fn update_catalog<T: PartialEq>(
        &self,
        track_name: &str,
        info: T,
        tracks: fn(&mut CatalogMetadata) -> &mut BTreeMap<String, T>,
    ) -> Result<()> {
        self.update_metadata(|metadata| {
            let tracks = tracks(metadata);
            if tracks.get(track_name) == Some(&info) {
                return false;
            }
            tracks.insert(track_name.to_string(), info);
            true
        })
        .await
    }

    /// Registers the track before the catalog that lists it publishes it, so
    /// the subscription its PUBLISH starts carries `publisher_priority`.
    pub(crate) async fn offer_event_timeline(
        &self,
        track: Track,
        publisher_priority: u8,
        retention: Retention,
    ) -> Result<()> {
        ensure_origin_track(&self.origin, &self.track_namespace, &track.name, retention).await?;
        self.state
            .lock()
            .await
            .offered_retentions
            .insert(track.name.clone(), retention);
        self.origin
            .set_publisher_priority(
                &self.track_namespace,
                &TrackName::from(&track.name),
                publisher_priority,
            )
            .await?;
        self.update_metadata(|metadata| metadata.offer_event_timeline(track))
            .await
    }

    /// Sends the catalog when `update` reports that it changed the metadata.
    pub(crate) async fn update_metadata(
        &self,
        update: impl FnOnce(&mut CatalogMetadata) -> bool,
    ) -> Result<()> {
        self.announce().await?;
        {
            let mut guard = self.state.lock().await;
            guard.ensure_open()?;
            if !update(guard.catalog.get_or_insert_default()) {
                return Ok(());
            }
        }
        self.catalog.send().await
    }

    pub(crate) async fn remove_track(&self, track_name: &str) -> Result<()> {
        let dropped = {
            let mut guard = self.state.lock().await;
            guard.ensure_open()?;
            guard.remove_track(track_name)?
        };
        let Some(dropped) = dropped else {
            return Ok(());
        };
        self.catalog.send().await?;
        for name in dropped {
            self.origin
                .end_track(&self.track_namespace, &TrackName::from(&name))
                .await?;
            self.ledger.finish(&name);
            tracing::info!(track_namespace = %self.track_namespace, track_name = %name, "track removed");
        }
        Ok(())
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl EventHandler for RelayEvents {
    async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
        // Answered here instead of by `origin.handle`: a SUBSCRIBE is checked
        // against the catalog and raises the subscribed signal, and an
        // UNSUBSCRIBE finishes the track in the stream ledger.
        match event {
            SessionEvent::Subscribe(handler) => self
                .serve_subscribe(handler)
                .await
                .map(SessionEvent::Subscribe),
            SessionEvent::Unsubscribe(handler) => {
                let request_id = handler.subscribe_id();
                let Some((namespace, track_name)) = self.origin.release(&handler).await else {
                    return Some(SessionEvent::Unsubscribe(handler));
                };
                if let Some(track_name) = track_name.to_str() {
                    self.ledger.finish(track_name);
                }
                tracing::info!(request_id, track_namespace = %namespace, %track_name, "UNSUBSCRIBE received; track released");
                None
            }
            event @ (SessionEvent::Disconnected() | SessionEvent::ProtocolViolation()) => {
                self.state.lock().await.disconnect();
                Some(event)
            }
            event => self.origin.handle(event).await,
        }
    }
}

impl RelayEvents {
    /// Returns `handler` for another namespace, for a track the broadcast has
    /// not published and for one that ends before `accept_subscribe` serves
    /// it.
    async fn serve_subscribe(&self, handler: SubscribeHandler) -> Option<SubscribeHandler> {
        let namespace = handler.track_namespace.clone();
        // The broadcast names its tracks in UTF-8, so no other track is its.
        let Some(track_name) = handler.track_name.to_str().map(str::to_string) else {
            return Some(handler);
        };
        let (subscribable, published, retention) = {
            let state = self.state.lock().await;
            if namespace != state.track_namespace {
                return Some(handler);
            }
            (
                state.subscribable(&track_name),
                state.published_tracks.contains(&track_name),
                state.retention(&track_name),
            )
        };
        if !(subscribable || published) {
            return Some(handler);
        }
        if !subscribable {
            if let Err(err) = handler
                .error(
                    RequestErrorCode::TrackDoesNotExist,
                    format!("{track_name} is not in the catalog any more"),
                )
                .await
            {
                tracing::warn!(track_namespace = %namespace, %track_name, ?err, "failed to reject SUBSCRIBE");
            }
            return None;
        }
        if let Err(error) =
            ensure_origin_track(&self.origin, &namespace, &track_name, retention).await
        {
            if let Err(err) = handler
                .error(RequestErrorCode::InternalError, error.to_string())
                .await
            {
                tracing::warn!(track_namespace = %namespace, %track_name, ?err, "failed to reject SUBSCRIBE");
            }
            return None;
        }
        match self.origin.accept_subscribe(handler).await {
            Ok(None) => {}
            Ok(Some(handler)) => return Some(handler),
            Err(err) => {
                tracing::warn!(track_namespace = %namespace, %track_name, ?err, "failed to accept SUBSCRIBE");
                return None;
            }
        }
        self.state
            .lock()
            .await
            .subscribed_sender()
            .send_replace(true);
        None
    }
}

impl Drop for ConnectedRelay {
    fn drop(&mut self) {
        self.stop_answering();
    }
}

fn catalog_track_names(
    namespace_path: &str,
    metadata: &CatalogMetadata,
) -> Result<HashSet<String>> {
    Ok(build_catalog(namespace_path, metadata)?
        .tracks
        .into_iter()
        .map(|track| track.name)
        .collect())
}

/// Fails with `PublishTrackError::OtherRetention` for a track a
/// `client::Session` registered under the same name with another retention.
async fn ensure_origin_track(
    origin: &OriginalPublisher,
    track_namespace: &TrackNamespace,
    track_name: &str,
    retention: Retention,
) -> Result<()> {
    origin
        .ensure_track(
            track_namespace,
            &TrackName::from(track_name),
            executor::system_time().as_micros() as u64,
            retention,
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use moqt::{
        Session, Subscription,
        fetch::{Fetch, FetchOption},
        object::Location,
        publish::{GroupBoundary, PublishOption},
    };
    use std::collections::{BTreeSet, HashMap};

    use msf::{Catalog, KnownPackaging};
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use mediapack::{AudioConfig, VideoConfig, vp8::Vp8Config};

    use crate::broadcast::{AudioTrackInfo, Broadcast, VIDEO_TRACK_NAME, VideoTrackInfo};
    use crate::namespace_path::parse_namespace_path;
    use crate::test_support::{FakeRelay, TEST_TIMEOUT, utf8_name, utf8_path};

    fn video_track_info() -> VideoTrackInfo {
        VideoTrackInfo {
            label: "Video".to_string(),
            codec: "avc1.42e01e".to_string(),
            width: 640,
            height: 360,
            config: VideoConfig::Vp8(Vp8Config {
                width: 640,
                height: 360,
            }),
            bitrate: None,
            framerate: None,
            still_frame_repeat: None,
            cmaf: true,
            switching_set: VIDEO_TRACK_NAME.to_string(),
            source: VIDEO_TRACK_NAME.to_string(),
            source_audio: Some("audio".to_string()),
        }
    }

    fn keyframe_object(group_id: u64) -> OutgoingObject {
        OutgoingObject::plain(GroupBoundary::At(group_id), Bytes::from_static(b"keyframe"))
    }

    fn delta_object() -> OutgoingObject {
        OutgoingObject::plain(GroupBoundary::Within, Bytes::from_static(b"delta"))
    }

    async fn live_cam(relay: &FakeRelay) -> Broadcast {
        relay.broadcast(&["live", "cam"]).await
    }

    async fn connected_broadcast(relay: &FakeRelay) -> Broadcast {
        let broadcast = live_cam(relay).await;
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        broadcast
    }

    /// The sleep gives the relay's answer to the PUBLISH time to arrive.
    async fn wait_until_moved(relay_b: &mut FakeRelay) {
        relay_b
            .wait_for_request(&format!("PUBLISH live/cam/{VIDEO_TRACK_NAME}"))
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn a_track_published_on_demand_asks_for_forward_state_0_and_its_catalog_for_1() {
        // Arrange
        let mut relay = FakeRelay::spawn("on-demand");
        let broadcast = live_cam(&relay).await;
        let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();

        // Act
        broadcast
            .publish_on_demand(VIDEO_TRACK_NAME, demand_sender)
            .await
            .unwrap();
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        let mut forward = HashMap::new();
        while !(forward.contains_key(VIDEO_TRACK_NAME) && forward.contains_key(CATALOG_TRACK_NAME))
        {
            let published = tokio::time::timeout(Duration::from_secs(5), relay.published.recv())
                .await
                .expect("the video and the catalog are published")
                .unwrap();
            let Subscription::PublisherInitiated(published) = published else {
                panic!("a PUBLISH_OK gives a publisher-initiated subscription");
            };
            forward.insert(
                utf8_name(&published.track_name).to_string(),
                published.forward,
            );
        }

        // Assert: a catalog written before anyone subscribes still reaches the relay
        assert!(!forward[VIDEO_TRACK_NAME]);
        assert!(forward[CATALOG_TRACK_NAME]);
        assert!(!demand_receiver.recv().await.unwrap().wanted);
    }

    #[tokio::test]
    async fn a_subscribe_for_the_cmaf_sibling_of_an_encoded_video_reports_its_demand() {
        // Arrange
        let mut relay = FakeRelay::spawn("cmaf-demand");
        let broadcast = live_cam(&relay).await;
        let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
        broadcast
            .prepare_encoded_video(VIDEO_TRACK_NAME, true, None, Some(&demand_sender))
            .await
            .unwrap();
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        relay.received_catalogs().await;
        let relay_session = relay.session().await;

        // Act
        let subscribed = relay_subscribe(&relay_session, "live/cam", "video_cmaf").await;

        // Assert
        assert!(subscribed);
        let wanted = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let demand = demand_receiver.recv().await.unwrap();
                if demand.wanted {
                    return demand.track_name;
                }
            }
        })
        .await
        .expect("the SUBSCRIBE makes the CMAF sibling wanted");
        assert_eq!(wanted, "video_cmaf");
    }

    #[tokio::test]
    async fn go_away_moves_the_broadcast_to_the_named_relay_and_closes_the_old_session() {
        // Arrange: the broadcast announces and publishes its catalog on relay A
        let mut relay_a = FakeRelay::spawn("goaway-a");
        let mut relay_b = FakeRelay::spawn("goaway-b");
        let broadcast = live_cam(&relay_a).await;
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        let session_a = relay_a.session().await;
        assert!(
            relay_a
                .received_requests()
                .contains(&"PUBLISH_NAMESPACE live/cam".to_string())
        );

        // Act: relay A sends GOAWAY naming relay B
        session_a.go_away(relay_b.url.clone()).await.unwrap();
        let moved = tokio::time::timeout(TEST_TIMEOUT, async {
            let mut group_id = 1;
            loop {
                broadcast
                    .send_object(VIDEO_TRACK_NAME, keyframe_object(group_id))
                    .await
                    .unwrap();
                group_id += 1;
                if relay_b.session.try_recv().is_ok() || !relay_b.requests.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;

        // Assert
        assert!(moved.is_ok(), "the broadcast must move to relay B");
        let requests_b = relay_b.received_requests();
        assert!(
            requests_b.contains(&"PUBLISH_NAMESPACE live/cam".to_string()),
            "{requests_b:?}"
        );
        assert!(
            requests_b.contains(&"PUBLISH live/cam/video".to_string()),
            "{requests_b:?}"
        );
        assert!(
            requests_b.contains(&format!("PUBLISH live/cam/{CATALOG_TRACK_NAME}")),
            "{requests_b:?}"
        );
        relay_a.unsubscribe_published(&session_a).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(100))
            .await
            .unwrap();
        let close = tokio::time::timeout(TEST_TIMEOUT, session_a.closed())
            .await
            .expect("the old session must be closed once relay A unsubscribed");
        assert_eq!(close.code, Some(0x0));
    }

    #[tokio::test]
    async fn the_relay_a_go_away_names_gets_the_catalog_while_no_media_flows() {
        // Arrange: the broadcast has sent its catalog to relay A and sends no media
        let mut relay_a = FakeRelay::spawn("goaway-catalog-a");
        let mut relay_b = FakeRelay::spawn("goaway-catalog-b");
        let _broadcast = connected_broadcast(&relay_a).await;
        let session_a = relay_a.session().await;

        // Act
        session_a.go_away(relay_b.url.clone()).await.unwrap();
        let catalog = tokio::time::timeout(TEST_TIMEOUT, relay_b.catalog_objects.recv()).await;

        // Assert
        let catalog = catalog
            .expect("relay B must get the catalog")
            .expect("relay B keeps reading the catalog");
        let catalog: Catalog = serde_json::from_slice(&catalog.payload).unwrap();
        assert!(
            catalog
                .tracks
                .iter()
                .any(|track| track.name == VIDEO_TRACK_NAME),
            "{catalog:?}"
        );
    }

    #[tokio::test]
    async fn tracks_relay_a_unsubscribed_from_before_its_go_away_are_published_on_relay_b() {
        // Arrange
        let mut relay_a = FakeRelay::spawn("goaway-unsubscribed-a");
        let mut relay_b = FakeRelay::spawn("goaway-unsubscribed-b");
        let broadcast = connected_broadcast(&relay_a).await;
        relay_a.received_catalogs().await;
        let session_a = relay_a.session().await;
        relay_a.unsubscribe_published(&session_a).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Act
        session_a.go_away(relay_b.url.clone()).await.unwrap();
        let catalog = tokio::time::timeout(TEST_TIMEOUT, relay_b.catalog_objects.recv()).await;
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(1))
            .await
            .unwrap();

        // Assert
        assert!(
            matches!(catalog, Ok(Some(_))),
            "relay B must get the catalog, got {catalog:?}"
        );
        relay_b.wait_for_video_group(1).await;
    }

    #[tokio::test]
    async fn announces_made_at_once_send_one_publish_namespace() {
        // Arrange: the relay holds its PUBLISH_NAMESPACE_OK, so the second
        // announce starts while the first awaits its answer
        let (accept_namespace, namespace_gate) = oneshot::channel();
        let mut relay = FakeRelay::spawn_gated("announce-once", Some(namespace_gate), None);
        let broadcast = live_cam(&relay).await;
        let first = tokio::spawn({
            let broadcast = broadcast.clone();
            async move { broadcast.announce().await }
        });
        relay.wait_for_request("PUBLISH_NAMESPACE live/cam").await;
        let second = tokio::spawn(async move { broadcast.announce().await });

        // Act
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = accept_namespace.send(());
        for announce in [first, second] {
            tokio::time::timeout(TEST_TIMEOUT, announce)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }

        // Assert: no PUBLISH_NAMESPACE followed the first one, taken above
        let again = relay
            .received_requests()
            .into_iter()
            .filter(|request| request == "PUBLISH_NAMESPACE live/cam")
            .count();
        assert_eq!(again, 0);
    }

    #[tokio::test]
    async fn a_track_is_published_only_after_the_relay_accepts_its_namespace() {
        // Arrange: the relay holds its PUBLISH_NAMESPACE_OK
        let (accept_namespace, namespace_gate) = oneshot::channel();
        let mut relay =
            FakeRelay::spawn_gated("namespace-before-publish", Some(namespace_gate), None);
        let broadcast = live_cam(&relay).await;
        let catalog_update = tokio::spawn(async move {
            broadcast
                .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
                .await
        });
        relay.wait_for_request("PUBLISH_NAMESPACE live/cam").await;

        // Act
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before_ok = relay.received_requests();
        let _ = accept_namespace.send(());
        relay
            .wait_for_request(&format!("PUBLISH live/cam/{CATALOG_TRACK_NAME}"))
            .await;

        // Assert
        assert_eq!(before_ok, Vec::<String>::new());
        tokio::time::timeout(TEST_TIMEOUT, catalog_update)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_group_sent_whole_reaches_the_relay_with_its_stream_finished() {
        // Arrange
        let mut relay = FakeRelay::spawn("send-group");
        let broadcast = connected_broadcast(&relay).await;
        wait_until_moved(&mut relay).await;

        // Act
        let sent = broadcast
            .send_group(VIDEO_TRACK_NAME, Bytes::from_static(b"state"))
            .await
            .unwrap();

        // Assert
        assert!(sent);
        let object = tokio::time::timeout(TEST_TIMEOUT, relay.video_objects.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&object.payload[..], b"state");
        let streams = broadcast.streams();
        let video = streams
            .iter()
            .find(|record| record.track_name == VIDEO_TRACK_NAME)
            .unwrap();
        assert_eq!((video.group_id, video.bytes), (object.group_id, 5));
        assert!(!video.is_open());
    }

    #[tokio::test]
    async fn go_away_with_an_unreachable_relay_keeps_the_current_session() {
        // Arrange
        let mut relay_a = FakeRelay::spawn("goaway-unreachable");
        let broadcast = relay_a.broadcast(&["live"]).await;
        broadcast.announce().await.unwrap();
        let session_a = relay_a.session().await;

        // Act: the named relay does not exist
        session_a
            .go_away("ftp://relay.invalid".to_string())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sent = broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(1))
            .await;

        // Assert: the send still goes to relay A, which was not closed
        assert!(sent.is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(200), session_a.closed())
                .await
                .is_err()
        );
    }

    fn namespace_state(path: &str) -> NamespaceState {
        NamespaceState::new(parse_namespace_path(path), path.to_string())
    }

    fn sent_catalog(sent_since_tick: Option<bool>) -> NamespaceState {
        NamespaceState {
            catalog_sent_since_tick: sent_since_tick,
            ..namespace_state("live/test")
        }
    }

    #[test]
    fn a_tick_refreshes_only_a_catalog_sent_before_but_not_since_the_previous_tick() {
        // Arrange
        let mut changed = sent_catalog(Some(true));
        let mut idle = sent_catalog(Some(false));
        let mut never_sent = sent_catalog(None);

        // Act / Assert
        assert!(!changed.take_refresh_due());
        assert!(idle.take_refresh_due());
        assert!(!never_sent.take_refresh_due());
    }

    #[test]
    fn a_catalog_sent_since_one_tick_is_refreshed_at_the_next() {
        // Arrange
        let mut state = sent_catalog(Some(true));
        state.take_refresh_due();

        // Act
        let due = state.take_refresh_due();

        // Assert
        assert!(due);
    }

    #[test]
    fn the_catalog_is_subscribable_from_the_announce_on() {
        // Arrange
        let unannounced = namespace_state("live/test");
        let announced = NamespaceState {
            catalog: Some(CatalogMetadata::default()),
            ..namespace_state("live/test")
        };

        // Act / Assert
        assert!(!unannounced.subscribable(CATALOG_TRACK_NAME));
        assert!(announced.subscribable(CATALOG_TRACK_NAME));
        assert!(!announced.subscribable("video"));
    }

    #[test]
    fn a_declared_track_is_subscribable_before_the_catalog_lists_it() {
        // Arrange
        let mut state = namespace_state("onvif/client");
        state.declared_tracks.insert("video/profile_1".to_string());

        // Act / Assert
        assert!(state.subscribable("video/profile_1"));
        assert!(!state.subscribable("video/profile_2"));
    }

    #[tokio::test]
    async fn a_wait_for_a_subscriber_ends_on_subscribe_or_disconnect() {
        // Arrange
        let mut state = namespace_state("live/test");
        let mut subscribed = state.subscribed_sender().subscribe();
        let mut other = namespace_state("live/other");
        let mut abandoned = other.subscribed_sender().subscribe();

        // Act
        state.subscribed_sender().send_replace(true);
        state.disconnect();
        other.disconnect();

        // Assert
        assert!(subscribed.wait_for(|subscribed| *subscribed).await.is_ok());
        assert!(
            tokio::time::timeout(TEST_TIMEOUT, abandoned.wait_for(|subscribed| *subscribed))
                .await
                .is_ok_and(|waited| waited.is_err())
        );
    }

    /// Takes every SUBSCRIBE that reaches it, after the broadcast's handler,
    /// sends it to `passed_on` as `namespace/track` and rejects it.
    struct NextHandler {
        passed_on: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl EventHandler for NextHandler {
        async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
            let SessionEvent::Subscribe(handler) = event else {
                return Some(event);
            };
            let _ = self.passed_on.send(format!(
                "{}/{}",
                utf8_path(&handler.track_namespace),
                utf8_name(&handler.track_name)
            ));
            let _ = handler
                .error(RequestErrorCode::TrackDoesNotExist, String::new())
                .await;
            None
        }
    }

    /// A broadcast that lists its video, with a handler after its own on the
    /// session: what the broadcast passes on reaches `passed_on`.
    async fn broadcast_with_next_handler(
        relay: &FakeRelay,
    ) -> (Broadcast, mpsc::UnboundedReceiver<String>) {
        let broadcast = connected_broadcast(relay).await;
        let (passed_on_sender, passed_on) = mpsc::unbounded_channel();
        broadcast.session().add_handler(Arc::new(NextHandler {
            passed_on: passed_on_sender,
        }));
        (broadcast, passed_on)
    }

    async fn relay_subscribe(relay_session: &Session, namespace: &str, track: &str) -> bool {
        let mut subscriber = relay_session.subscriber();
        matches!(
            tokio::time::timeout(
                TEST_TIMEOUT,
                subscriber.subscribe(
                    parse_namespace_path(namespace),
                    TrackName::from(track),
                    moqt::subscribe::SubscribeOption::default(),
                ),
            )
            .await,
            Ok(Ok(_))
        )
    }

    #[tokio::test]
    async fn a_subscribe_in_a_namespace_the_broadcast_does_not_publish_is_passed_on() {
        // Arrange
        let mut relay = FakeRelay::spawn("other-namespace");
        let (_broadcast, mut passed_on) = broadcast_with_next_handler(&relay).await;
        relay.received_catalogs().await;
        let relay_session = relay.session().await;

        // Act: the relay holds the catalog by PUBLISH, so it subscribes to the
        // CMAF track, which waits for a SUBSCRIBE (draft-18 §5.1)
        let subscribed = relay_subscribe(&relay_session, "live/cam", "video_cmaf").await;
        relay_subscribe(&relay_session, "other/ns", "track").await;

        // Assert
        assert!(subscribed, "the broadcast answers its own SUBSCRIBE");
        assert_eq!(passed_on.try_recv().ok().as_deref(), Some("other/ns/track"));
    }

    #[tokio::test]
    async fn a_subscribe_for_a_track_the_broadcast_never_listed_is_passed_on() {
        // Arrange
        let mut relay = FakeRelay::spawn("unlisted-track");
        let (_broadcast, mut passed_on) = broadcast_with_next_handler(&relay).await;
        relay.received_catalogs().await;
        let relay_session = relay.session().await;

        // Act
        relay_subscribe(&relay_session, "live/cam", "prompt").await;

        // Assert
        assert_eq!(
            passed_on.try_recv().ok().as_deref(),
            Some("live/cam/prompt")
        );
    }

    #[tokio::test]
    async fn the_broadcast_takes_its_subscribes_before_the_origin_answers_the_session_s_tracks() {
        // Arrange
        let mut relay = FakeRelay::spawn("client-session");
        let broadcast = connected_broadcast(&relay).await;
        broadcast
            .session()
            .publish_track(
                &["live", "cam"],
                "prompt",
                client::PublishTrackOptions::default(),
            )
            .await
            .unwrap();
        relay.received_catalogs().await;
        let relay_session = relay.session().await;

        // Act: the relay holds the catalog by PUBLISH, so it subscribes to the
        // CMAF track, which waits for a SUBSCRIBE (draft-18 §5.1)
        let cmaf_subscribed = relay_subscribe(&relay_session, "live/cam", "video_cmaf").await;
        let prompt_subscribed = relay_subscribe(&relay_session, "live/cam", "prompt").await;

        // Assert: only the broadcast raises its subscriber signal; the
        // session's own track is answered by the OriginalPublisher
        assert!(cmaf_subscribed);
        assert!(
            tokio::time::timeout(TEST_TIMEOUT, broadcast.wait_for_subscriber())
                .await
                .is_ok_and(|waited| waited.is_ok())
        );
        assert!(prompt_subscribed);
    }

    #[tokio::test]
    async fn a_subscribe_for_a_removed_track_is_rejected_without_being_passed_on() {
        // Arrange
        let mut relay = FakeRelay::spawn("removed-track");
        let (broadcast, mut passed_on) = broadcast_with_next_handler(&relay).await;
        relay.received_catalogs().await;
        broadcast.remove_track(VIDEO_TRACK_NAME).await.unwrap();
        let relay_session = relay.session().await;

        // Act
        let subscribed = relay_subscribe(&relay_session, "live/cam", VIDEO_TRACK_NAME).await;

        // Assert
        assert!(!subscribed);
        assert!(passed_on.try_recv().is_err());
    }

    #[tokio::test]
    async fn after_close_the_broadcast_s_subscribes_are_passed_on_and_the_session_stays_open() {
        // Arrange
        let mut relay = FakeRelay::spawn("close-passes-on");
        let (broadcast, mut passed_on) = broadcast_with_next_handler(&relay).await;
        relay.received_catalogs().await;
        let relay_session = relay.session().await;

        // Act: the relay holds the catalog by PUBLISH, so it subscribes to the
        // CMAF track, which waits for a SUBSCRIBE (draft-18 §5.1)
        broadcast.close().await.unwrap();
        relay_subscribe(&relay_session, "live/cam", "video_cmaf").await;
        let still_open =
            tokio::time::timeout(Duration::from_millis(300), relay_session.closed()).await;

        // Assert
        assert_eq!(
            passed_on.try_recv().ok().as_deref(),
            Some("live/cam/video_cmaf")
        );
        assert!(still_open.is_err(), "close must leave the session open");
    }

    #[tokio::test]
    async fn dropping_the_last_clone_passes_the_broadcast_s_subscribes_on() {
        // Arrange
        let mut relay = FakeRelay::spawn("drop-passes-on");
        let (broadcast, mut passed_on) = broadcast_with_next_handler(&relay).await;
        relay.received_catalogs().await;
        let session = broadcast.session().clone();
        let relay_session = relay.session().await;

        // Act: the relay holds the catalog by PUBLISH, so it subscribes to the
        // CMAF track, which waits for a SUBSCRIBE (draft-18 §5.1)
        drop(broadcast);
        relay_subscribe(&relay_session, "live/cam", "video_cmaf").await;

        // Assert
        assert_eq!(
            passed_on.try_recv().ok().as_deref(),
            Some("live/cam/video_cmaf")
        );
        drop(session);
    }

    fn events_object() -> OutgoingObject {
        OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"[]"))
    }

    #[tokio::test]
    async fn sending_on_a_track_the_session_registered_with_another_retention_is_refused() {
        // Arrange
        let relay = FakeRelay::spawn("other-retention");
        let session = relay.connect().await;
        let broadcast = Broadcast::new(&session, vec!["live".to_string(), "cam".to_string()]);
        let newest_only = client::PublishTrackOptions {
            retention: Retention::NewestOnly,
            ..client::PublishTrackOptions::default()
        };
        let _writer = session
            .publish_track(&["live", "cam"], "events", newest_only)
            .await
            .unwrap();

        // Act
        let sent = broadcast.send_object("events", events_object()).await;

        // Assert
        let error = sent.expect_err("the track keeps the session's retention");
        assert!(
            matches!(
                error.downcast_ref::<client::PublishTrackError>(),
                Some(client::PublishTrackError::OtherRetention {
                    retention: Retention::NewestOnly,
                    ..
                })
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn an_event_timeline_keeps_the_retention_it_was_offered_with() {
        // Arrange
        let relay = FakeRelay::spawn("offered-retention");
        let session = relay.connect().await;
        let broadcast = Broadcast::new(&session, vec!["live".to_string(), "cam".to_string()]);
        broadcast
            .offer_event_timeline(
                Track::new("events", KnownPackaging::EventTimeline, true),
                128,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        let newest_only = client::PublishTrackOptions {
            retention: Retention::NewestOnly,
            ..client::PublishTrackOptions::default()
        };

        // Act: offering the chat sends the catalog again, registering every track it lists
        let published = session
            .publish_track(&["live", "cam"], "events", newest_only)
            .await;
        let resent = broadcast.offer_chat().await;
        let sent = broadcast.send_object("events", events_object()).await;

        // Assert
        assert!(published.is_ok(), "{:?}", published.err());
        assert!(resent.is_ok(), "{resent:?}");
        assert!(sent.is_ok(), "{sent:?}");
    }

    #[tokio::test]
    async fn sending_on_a_track_the_session_sent_datagrams_on_is_refused() {
        // Arrange
        let relay = FakeRelay::spawn("other-delivery");
        let session = relay.connect().await;
        let broadcast = Broadcast::new(&session, vec!["live".to_string(), "cam".to_string()]);
        let datagram = client::PublishTrackOptions {
            datagram: true,
            ..client::PublishTrackOptions::default()
        };
        let writer = session
            .publish_track(&["live", "cam"], "events", datagram)
            .await
            .unwrap();
        writer
            .write(
                Bytes::from_static(b"d"),
                true,
                moqt::object::ExtensionHeaders::default(),
            )
            .await
            .unwrap();

        // Act
        let sent = broadcast.send_object("events", events_object()).await;

        // Assert: the broadcast sends on subgroup streams only
        let error = sent.expect_err("the track keeps its datagrams");
        assert!(
            matches!(
                error.downcast_ref::<client::PublishTrackError>(),
                Some(client::PublishTrackError::OtherDelivery { datagram: true, .. })
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_publish_to_the_broadcast_s_session_is_refused_as_uninterested() {
        // Arrange
        let mut relay = FakeRelay::spawn("publish-refused");
        let _broadcast = connected_broadcast(&relay).await;
        let relay_session = relay.session().await;

        // Act
        let published = tokio::time::timeout(
            TEST_TIMEOUT,
            relay_session.publisher().publish(
                parse_namespace_path("live/cam"),
                TrackName::from("prompt"),
                PublishOption::default(),
            ),
        )
        .await
        .expect("the PUBLISH must be answered");

        // Assert
        assert!(
            matches!(
                published,
                Err(moqt::RequestFailure::Rejected {
                    code: RequestErrorCode::Uninterested,
                    ..
                })
            ),
            "{published:?}"
        );
    }

    #[tokio::test]
    async fn a_relay_that_unsubscribed_from_a_published_track_gets_it_by_subscribe() {
        // Arrange: the relay no longer takes `video` from its PUBLISH, so it
        // forwards a viewer's SUBSCRIBE for it
        let mut relay = FakeRelay::spawn("resubscribe-published");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        let relay_session = relay.session().await;
        relay.unsubscribe_published(&relay_session).await;

        // Act
        let subscription = relay.subscribe("live/cam", VIDEO_TRACK_NAME).await;
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(1))
            .await
            .unwrap();

        // Assert
        let object = relay.first_object(&subscription).await;
        assert_eq!(object.payload, Bytes::from_static(b"keyframe"));
    }

    #[tokio::test]
    async fn remove_track_ends_it_with_the_tracks_listed_only_with_it_and_an_update_publishes_it_again()
     {
        // Arrange: the audio placeholder and the chat are listed only because of `video`, and
        // the rendition keeps the source's timeline
        let mut relay = FakeRelay::spawn("remove-track");
        let broadcast = connected_broadcast(&relay).await;
        broadcast
            .update_video_catalog("video_480p", video_track_info())
            .await
            .unwrap();
        relay.wait_for_request("PUBLISH live/cam/video_480p").await;
        relay.received_catalogs().await;

        // Act
        broadcast.remove_track(VIDEO_TRACK_NAME).await.unwrap();
        let ended = tokio::time::timeout(TEST_TIMEOUT, async {
            let mut ended = BTreeSet::new();
            while ended.len() < 3 {
                let request = relay.requests.recv().await.unwrap();
                if let Some(track) = request.strip_prefix("PUBLISH_DONE ") {
                    ended.insert(track.to_string());
                }
            }
            ended
        })
        .await
        .expect("PUBLISH_DONE must arrive for every dropped track");
        let catalogs = relay.received_catalogs().await;
        let after_removal = relay.received_requests();
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();

        // Assert
        assert_eq!(
            ended,
            BTreeSet::from(
                ["audio", "chat", VIDEO_TRACK_NAME].map(|name| format!("live/cam/{name}"))
            )
        );
        assert!(
            !after_removal
                .iter()
                .any(|request| request.starts_with("PUBLISH_DONE")),
            "{after_removal:?}"
        );
        let newest: Catalog =
            serde_json::from_slice(&catalogs.last().expect("a catalog must arrive").payload)
                .unwrap();
        let names: Vec<&str> = newest
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(names, ["video_480p", "video_480p_cmaf", "video_timeline"]);
        relay
            .wait_for_request(&format!("PUBLISH live/cam/{VIDEO_TRACK_NAME}"))
            .await;
    }

    #[tokio::test]
    async fn close_ends_the_tracks_then_the_catalog_then_the_namespace() {
        // Arrange
        let mut relay = FakeRelay::spawn("close-order");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        relay.received_requests();

        // Act
        broadcast.close().await.unwrap();
        let requests = relay
            .wait_for_request("PUBLISH_NAMESPACE_DONE live/cam")
            .await;

        // Assert: §11.4, the catalog after the media tracks and before the namespace
        let catalog_done = format!("PUBLISH_DONE live/cam/{CATALOG_TRACK_NAME}");
        assert_eq!(
            requests.iter().rfind(|r| r.starts_with("PUBLISH_DONE")),
            Some(&catalog_done),
            "{requests:?}"
        );
        assert!(
            requests.contains(&format!("PUBLISH_DONE live/cam/{VIDEO_TRACK_NAME}")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn after_close_nothing_is_added_and_a_second_close_sends_nothing() {
        // Arrange
        let mut relay = FakeRelay::spawn("close-twice");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        broadcast.close().await.unwrap();
        relay
            .wait_for_request("PUBLISH_NAMESPACE_DONE live/cam")
            .await;

        // Act
        let updated = broadcast
            .update_video_catalog("video_2", video_track_info())
            .await;
        let sent = broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(9))
            .await;
        let closed_again = broadcast.close().await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Assert
        assert!(updated.is_err());
        assert!(sent.is_err());
        assert!(closed_again.is_ok());
        assert_eq!(relay.received_requests(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_later_close_awaits_the_first_and_sees_its_failure() {
        // Arrange: the session has ended, so the close fails
        let mut relay = FakeRelay::spawn("close-concurrent-failure");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        relay.session().await.close().await;
        let disconnected = tokio::time::timeout(TEST_TIMEOUT, broadcast.wait_for_subscriber())
            .await
            .expect("the broadcast sees the session end");
        assert!(disconnected.is_err());

        // Act: the second close waits for the first, which is polled after it
        let first = broadcast.close();
        tokio::pin!(first);
        let second = broadcast.close();
        tokio::pin!(second);
        if let Ok(result) = tokio::time::timeout(Duration::from_millis(50), second.as_mut()).await {
            panic!("the later close must wait for the first, returned {result:?}");
        }
        let first_error = first
            .await
            .expect_err("the close fails after the session ends");
        let second_error = second
            .await
            .expect_err("the later close sees the first failure");

        // Assert
        let first_message = format!("{first_error:#}");
        assert!(
            first_message.contains("MoQ publisher disconnected"),
            "{first_message}"
        );
        assert_eq!(format!("{second_error:#}"), first_message);
    }

    #[tokio::test]
    async fn close_leaves_a_namespace_the_session_withdrew_alone() {
        // Arrange
        let mut relay = FakeRelay::spawn("close-withdrawn");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        broadcast
            .session()
            .unannounce(broadcast.namespace())
            .await
            .unwrap();
        relay
            .wait_for_request("PUBLISH_NAMESPACE_DONE live/cam")
            .await;

        // Act
        let closed = broadcast.close().await;
        relay
            .wait_for_request(&format!("PUBLISH_DONE live/cam/{CATALOG_TRACK_NAME}"))
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Assert
        assert!(closed.is_ok());
        assert!(
            !relay
                .received_requests()
                .iter()
                .any(|request| request.starts_with("PUBLISH_NAMESPACE_DONE")),
        );
    }

    #[tokio::test]
    async fn ending_the_catalog_stops_resending_it() {
        // Arrange
        let mut relay = FakeRelay::spawn("end-catalog");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        let connected = broadcast.relay().clone();

        // Act: end the catalog, then ask whether a refresh tick and a GOAWAY move would resend
        // it, and send it as a refresh that was due before the end
        connected.catalog.end().await.unwrap();
        relay
            .wait_for_request(&format!("PUBLISH_DONE live/cam/{CATALOG_TRACK_NAME}"))
            .await;
        let (refresh_due, resent_on_move) = {
            let mut state = connected.state.lock().await;
            (state.take_refresh_due(), state.catalog_sent())
        };
        connected.catalog.send().await.unwrap();
        let after_end = relay.received_requests();

        // Assert: a send that was due before the end publishes nothing again
        assert!(!refresh_due);
        assert!(!resent_on_move);
        assert!(
            !after_end
                .iter()
                .any(|request| request.starts_with("PUBLISH ")),
            "{after_end:?}"
        );
    }

    #[tokio::test]
    async fn a_refresh_whose_send_fails_keeps_refreshing() {
        // Arrange: the catalog lists the video, whose first PUBLISH the relay refuses
        let mut relay =
            FakeRelay::spawn_refusing_publish("refresh-after-refusal", VIDEO_TRACK_NAME);
        let broadcast = live_cam(&relay).await;
        broadcast.announce().await.unwrap();
        let connected = broadcast.relay().clone();
        connected
            .state
            .lock()
            .await
            .catalog
            .get_or_insert_default()
            .video_tracks
            .insert(VIDEO_TRACK_NAME.to_string(), video_track_info());

        // Act
        let after_refusal = CatalogRefreshTask::resend(&connected.catalog).await;
        let after_retry = CatalogRefreshTask::resend(&connected.catalog).await;
        let catalog = relay.newest_catalog().await;
        let video_publishes = relay
            .received_requests()
            .into_iter()
            .filter(|request| *request == format!("PUBLISH live/cam/{VIDEO_TRACK_NAME}"))
            .count();

        // Assert: the second refresh publishes the video again and sends the catalog
        assert!(after_refusal);
        assert!(after_retry);
        assert_eq!(video_publishes, 2);
        assert!(
            catalog
                .tracks
                .iter()
                .any(|track| track.name == VIDEO_TRACK_NAME)
        );
    }

    #[tokio::test]
    async fn the_refresh_ends_once_the_broadcast_closed() {
        // Arrange
        let relay = FakeRelay::spawn("refresh-after-close");
        let broadcast = connected_broadcast(&relay).await;
        broadcast.close().await.unwrap();

        // Act
        let refreshing = CatalogRefreshTask::resend(&broadcast.relay().catalog).await;

        // Assert
        assert!(!refreshing);
    }

    #[tokio::test]
    async fn removing_the_default_audio_ends_it_without_a_placeholder_while_video_stays() {
        // Arrange
        let mut relay = FakeRelay::spawn("remove-default-audio");
        let broadcast = connected_broadcast(&relay).await;
        broadcast
            .update_audio_catalog(
                "audio",
                AudioTrackInfo {
                    label: "Audio".to_string(),
                    config: AudioConfig::Opus {
                        sample_rate: 48_000,
                        channels: 1,
                    },
                    cmaf: false,
                    switching_set: VIDEO_TRACK_NAME.to_string(),
                    source: VIDEO_TRACK_NAME.to_string(),
                },
            )
            .await
            .unwrap();
        relay.received_catalogs().await;

        // Act
        broadcast.remove_track("audio").await.unwrap();
        relay.wait_for_request("PUBLISH_DONE live/cam/audio").await;
        let catalogs = relay.received_catalogs().await;

        // Assert
        let newest: Catalog =
            serde_json::from_slice(&catalogs.last().expect("a catalog must arrive").payload)
                .unwrap();
        assert!(
            newest.tracks.iter().all(|track| track.name != "audio"),
            "{newest:?}"
        );
        assert!(
            !relay
                .received_requests()
                .iter()
                .any(|request| request.starts_with("PUBLISH_DONE")),
            "only the audio track ends"
        );
    }

    #[tokio::test]
    async fn a_catalog_update_during_a_catalog_send_is_the_newest_group() {
        // Arrange: the first catalog exceeds the stream window, so its send
        // waits until the relay reads the catalog track
        let (release_catalog, catalog_gate) = oneshot::channel();
        let mut relay = FakeRelay::spawn_gated("catalog-concurrent", None, Some(catalog_gate));
        let broadcast = live_cam(&relay).await;
        let large_video = VideoTrackInfo {
            label: "A".repeat(2 * 1024 * 1024),
            ..video_track_info()
        };
        let update = |track_name: &'static str, info: VideoTrackInfo| {
            let broadcast = broadcast.clone();
            tokio::spawn(async move { broadcast.update_video_catalog(track_name, info).await })
        };
        let first = update("video_1080p", large_video);
        relay
            .wait_for_request(&format!("PUBLISH live/cam/{CATALOG_TRACK_NAME}"))
            .await;

        // Act
        let second = update("video_360p", video_track_info());
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = release_catalog.send(());
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();

        // Assert
        let catalogs = relay.received_catalogs().await;
        let newest = catalogs
            .iter()
            .max_by_key(|object| object.group_id)
            .expect("a catalog must arrive");
        let catalog = String::from_utf8_lossy(&newest.payload);
        assert!(
            catalog.contains("\"video_1080p\"") && catalog.contains("\"video_360p\""),
            "the newest of groups {:?} lacks a track",
            catalogs
                .iter()
                .map(|object| object.group_id)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn sends_keep_going_to_the_old_relay_while_the_new_one_is_slow() {
        // Arrange: relay B holds its PUBLISH_NAMESPACE answer
        let mut relay_a = FakeRelay::spawn("goaway-slow-a");
        let (release_b, gate) = oneshot::channel();
        let mut relay_b = FakeRelay::spawn_gated("goaway-slow-b", Some(gate), None);
        let broadcast = connected_broadcast(&relay_a).await;
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(1))
            .await
            .unwrap();
        let session_a = relay_a.session().await;
        session_a.go_away(relay_b.url.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Act
        let sent = tokio::time::timeout(
            Duration::from_secs(1),
            broadcast.send_object(VIDEO_TRACK_NAME, delta_object()),
        )
        .await;

        // Assert: the send did not wait for relay B, and no track moved yet
        assert!(sent.is_ok(), "a send must not wait for the move");
        assert_eq!(
            relay_b.received_requests(),
            vec!["PUBLISH_NAMESPACE live/cam".to_string()]
        );
        let _ = release_b.send(());
        wait_until_moved(&mut relay_b).await;
    }

    #[tokio::test]
    async fn objects_go_to_both_relays_until_the_old_one_unsubscribes() {
        // Arrange
        let mut relay_a = FakeRelay::spawn("goaway-both-a");
        let mut relay_b = FakeRelay::spawn("goaway-both-b");
        let broadcast = connected_broadcast(&relay_a).await;
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(1))
            .await
            .unwrap();
        let session_a = relay_a.session().await;
        session_a.go_away(relay_b.url.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        broadcast
            .send_object(VIDEO_TRACK_NAME, delta_object())
            .await
            .unwrap();
        wait_until_moved(&mut relay_b).await;

        // Act: two more groups, then relay A unsubscribes
        for group_id in [2, 3] {
            broadcast
                .send_object(VIDEO_TRACK_NAME, keyframe_object(group_id))
                .await
                .unwrap();
        }
        let old_still_open = tokio::time::timeout(Duration::from_millis(200), session_a.closed())
            .await
            .is_err();
        relay_a.unsubscribe_published(&session_a).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(4))
            .await
            .unwrap();

        // Assert
        relay_a.wait_for_video_group(3).await;
        relay_b.wait_for_video_group(3).await;
        assert!(old_still_open, "relay A must stay open while it subscribes");
        let close = tokio::time::timeout(TEST_TIMEOUT, session_a.closed())
            .await
            .expect("relay A must be closed once it unsubscribed");
        assert_eq!(close.code, Some(0x0));
    }

    async fn relay_fetch_group_ids(
        relay_session: &Session,
        track: &str,
        start: Location,
        end: Location,
    ) -> Vec<u64> {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut subscriber = relay_session.subscriber();
            let handle = subscriber
                .fetch(
                    parse_namespace_path("live/cam"),
                    TrackName::from(track),
                    start,
                    end,
                    FetchOption::default(),
                )
                .await
                .unwrap();
            let mut receiver = subscriber.accept_fetch_receiver(&handle).await.unwrap();
            let mut group_ids = Vec::new();
            while let Fetch::Object(object) = receiver.receive().await.unwrap() {
                group_ids.push(object.location.group_id);
            }
            group_ids
        })
        .await
        .expect("the FETCH must be answered")
    }

    #[tokio::test]
    async fn a_fetch_reaches_media_groups_older_than_the_newest() {
        // Arrange
        let mut relay = FakeRelay::spawn("fetch-media");
        let broadcast = connected_broadcast(&relay).await;
        for object in [keyframe_object(1), delta_object(), keyframe_object(2)] {
            broadcast
                .send_object(VIDEO_TRACK_NAME, object)
                .await
                .unwrap();
        }
        let relay_session = relay.session().await;

        // Act
        let group_ids = relay_fetch_group_ids(
            &relay_session,
            VIDEO_TRACK_NAME,
            Location {
                group_id: 1,
                object_id: 0,
            },
            Location {
                group_id: 2,
                object_id: 0,
            },
        )
        .await;

        // Assert
        assert_eq!(group_ids, [1, 1, 2]);
    }

    #[tokio::test]
    async fn streams_lists_the_groups_sent_to_the_relay() {
        // Arrange
        let relay = FakeRelay::spawn("streams");
        let broadcast = connected_broadcast(&relay).await;

        // Act
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(1))
            .await
            .unwrap();

        // Assert
        assert!(
            broadcast
                .streams()
                .iter()
                .any(|record| record.track_name == VIDEO_TRACK_NAME && record.group_id == 1)
        );
    }

    #[tokio::test]
    async fn a_declared_track_takes_a_subscribe_before_any_catalog() {
        // Arrange
        let mut relay = FakeRelay::spawn("declared-track");
        let broadcast = live_cam(&relay).await;
        broadcast
            .declare_tracks(&["video/profile_1".to_string()])
            .await
            .unwrap();
        let relay_session = relay.session().await;

        // Act
        let subscribed = relay_subscribe(&relay_session, "live/cam", "video/profile_1").await;

        // Assert
        assert!(subscribed);
    }

    #[tokio::test]
    async fn a_wait_for_a_subscriber_stays_pending_until_a_subscribe_arrives() {
        // Arrange
        let mut relay = FakeRelay::spawn("wait-for-subscriber");
        let broadcast = connected_broadcast(&relay).await;
        let relay_session = relay.session().await;

        // Act: the relay holds the catalog by PUBLISH, so it subscribes to the
        // CMAF track, which waits for a SUBSCRIBE (draft-18 §5.1)
        let before_subscribe =
            tokio::time::timeout(Duration::from_millis(200), broadcast.wait_for_subscriber()).await;
        relay_subscribe(&relay_session, "live/cam", "video_cmaf").await;
        let after_subscribe =
            tokio::time::timeout(TEST_TIMEOUT, broadcast.wait_for_subscriber()).await;

        // Assert
        assert!(before_subscribe.is_err());
        assert!(after_subscribe.is_ok_and(|waited| waited.is_ok()));
    }
    #[tokio::test]
    async fn a_new_group_request_for_an_encoded_video_reaches_its_source() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("new-group-request");
        let broadcast = live_cam(&relay).await;
        let requested = Arc::new(Notify::new());
        broadcast
            .prepare_encoded_video(VIDEO_TRACK_NAME, false, Some(&requested), None)
            .await
            .unwrap();
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        let video = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let published = relay.published.recv().await.unwrap();
                if matches!(&published, Subscription::PublisherInitiated(published) if published.track_name == VIDEO_TRACK_NAME)
                {
                    return published;
                }
            }
        })
        .await
        .expect("the video must be published");
        let relay_session = relay.session().await;

        // Act
        let sent = relay_session
            .subscriber()
            .request_new_group(&video, None)
            .await
            .unwrap();

        // Assert
        assert!(sent, "the video must be published with dynamic groups");
        assert!(
            tokio::time::timeout(TEST_TIMEOUT, requested.notified())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_namespace_field_with_a_percent_sign_publishes_its_catalog() {
        // Arrange
        let mut relay = FakeRelay::spawn("percent-namespace");
        let broadcast = relay.broadcast(&["live", "100%"]).await;

        // Act
        let updated = broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await;

        // Assert: the catalog names the fields as they are (MSF draft-02 §5.2.2)
        updated.unwrap();
        relay
            .wait_for_request(&format!("PUBLISH live/100%25/{CATALOG_TRACK_NAME}"))
            .await;
        let catalog = relay.newest_catalog().await;
        let namespaces: BTreeSet<_> = catalog
            .tracks
            .iter()
            .map(|track| track.namespace.as_deref())
            .collect();
        assert_eq!(namespaces, BTreeSet::from([Some("live/100%")]));
    }

    #[tokio::test]
    async fn a_namespace_field_with_a_percent_sign_takes_a_subscribe_for_a_declared_track() {
        // Arrange
        let mut relay = FakeRelay::spawn("percent-namespace-subscribe");
        let broadcast = relay.broadcast(&["live", "100%"]).await;
        broadcast
            .declare_tracks(&[VIDEO_TRACK_NAME.to_string()])
            .await
            .unwrap();
        let relay_session = relay.session().await;

        // Act
        let subscribed = relay_subscribe(&relay_session, "live/100%25", VIDEO_TRACK_NAME).await;

        // Assert
        assert!(subscribed);
    }

    #[tokio::test]
    async fn a_namespace_field_with_a_slash_is_announced_as_one_field() {
        // Arrange
        let mut relay = FakeRelay::spawn("slash-namespace");
        let broadcast = relay.broadcast(&["live", "a/b"]).await;

        // Act
        let announced = broadcast.announce().await;

        // Assert
        assert!(announced.is_ok());
        relay.wait_for_request("PUBLISH_NAMESPACE live/a%2Fb").await;
    }
}
