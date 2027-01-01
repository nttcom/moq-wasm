mod catalog_refresh_task;
mod catalog_track;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use moqt::{
    RequestErrorCode, SessionEvent, TrackName, TrackNamespace, TransportStats,
    client::{self, EventHandler, HandlerFuture, HandlerId},
    publish::{OriginalPublisher, OutgoingObject, Retention, TrackDemand, WriteOutcome},
    subscribe::SubscribeHandler,
};
use msf::{CATALOG_TRACK_NAME, Track};
use secure_objects::{FullTrackName, ObjectMetadata, PlainObject};
use tokio::sync::{Mutex, Notify, mpsc, watch};

use crate::{
    broadcast::{AnnounceError, AudioDelivery, CatalogMetadata, build_catalog},
    e2ee::{BroadcastTrackWriter, E2eeError, NamespaceKeys, first_group_id},
    namespace_path::join_namespace,
    stream_ledger::{StreamLedger, StreamRecord},
};
use catalog_refresh_task::CatalogRefreshTask;
use catalog_track::CatalogTrack;

const FETCH_CACHE_RETENTION: Duration = Duration::from_secs(60);

#[derive(Default)]
struct NamespaceState {
    announced: bool,
    catalog: Option<CatalogMetadata>,
    catalog_sent_since_tick: Option<bool>,
    declared_tracks: HashSet<String>,
    published_tracks: HashSet<String>,
    subscribed: Option<watch::Sender<bool>>,
    /// The tracks the caller registered with `publish_track` or offered as an
    /// event timeline, with the retention each one keeps.
    offered_retentions: HashMap<String, Retention>,
    delivery_stated: HashSet<String>,
    disconnected: bool,
    closed: bool,
}

impl NamespaceState {
    fn disconnect(&mut self) {
        self.disconnected = true;
        self.subscribed = None;
    }

    fn close(&mut self) {
        self.closed = true;
        self.subscribed = None;
    }

    fn ensure_open(&self) -> Result<()> {
        if self.disconnected {
            bail!("MoQ publisher disconnected");
        }
        if self.closed {
            bail!("the broadcast was closed");
        }
        Ok(())
    }

    fn tracks(&self) -> Result<Vec<String>> {
        let mut tracks: BTreeSet<String> = match &self.catalog {
            Some(metadata) => catalog_track_names(metadata)?,
            None => HashSet::new(),
        }
        .into_iter()
        .collect();
        tracks.extend(self.declared_tracks.iter().cloned());
        tracks.extend(self.published_tracks.iter().cloned());
        tracks.extend(self.offered_retentions.keys().cloned());
        tracks.remove(CATALOG_TRACK_NAME);
        Ok(tracks.into_iter().collect())
    }

    fn subscribed_sender(&mut self) -> &watch::Sender<bool> {
        self.subscribed
            .get_or_insert_with(|| watch::channel(false).0)
    }

    fn subscribable(&self, track_name: &str) -> bool {
        if track_name == CATALOG_TRACK_NAME {
            return self.catalog.is_some();
        }
        if self.declared_tracks.contains(track_name) {
            return true;
        }
        self.catalog
            .as_ref()
            .and_then(|metadata| catalog_track_names(metadata).ok())
            .is_some_and(|track_names| track_names.contains(track_name))
    }

    /// A track the caller registered keeps its retention, including a hand-written
    /// catalog. The broadcast's own catalog is kept for as long as the publisher
    /// runs, because a viewer that joins a subscription the relay already holds
    /// can only obtain it by FETCH, however long ago it was published.
    fn retention(&self, track_name: &str) -> Retention {
        self.offered_retentions.get(track_name).copied().unwrap_or(
            if track_name == CATALOG_TRACK_NAME {
                Retention::NewestOnly
            } else {
                Retention::For(FETCH_CACHE_RETENTION)
            },
        )
    }

    /// The catalog's audio entry names how the track travels, so the track
    /// sends datagrams exactly when the catalog says it does.
    fn sends_datagrams(&self, track_name: &str) -> bool {
        self.catalog
            .as_ref()
            .and_then(|metadata| metadata.audio_tracks.get(track_name))
            .is_some_and(|info| info.delivery == AudioDelivery::Datagram)
    }

    fn remove_track(&mut self, track_name: &str) -> Result<Option<Vec<String>>> {
        let Some(metadata) = self.catalog.as_mut() else {
            return Ok(None);
        };
        let before = catalog_track_names(metadata)?;
        if !metadata.remove_track(track_name) {
            return Ok(None);
        }
        let after = catalog_track_names(metadata)?;
        Ok(Some(before.difference(&after).cloned().collect()))
    }

    fn take_refresh_due(&mut self) -> bool {
        self.catalog_sent_since_tick
            .as_mut()
            .is_some_and(|sent| !std::mem::take(sent))
    }

    fn catalog_sent(&self) -> bool {
        self.catalog_sent_since_tick.is_some()
    }
}

/// Shared by the broadcast's handler, catalog and track writers. Track writers
/// hold it, so it must not hold the client session, which would keep the
/// session alive after its last handle is dropped.
pub(crate) struct BroadcastContext {
    origin: OriginalPublisher,
    namespace: Vec<String>,
    track_namespace: TrackNamespace,
    state: Mutex<NamespaceState>,
    ledger: StreamLedger,
    keys: Option<NamespaceKeys>,
}

impl BroadcastContext {
    async fn register_track(&self, track_name: &str) -> Result<()> {
        let retention = self.state.lock().await.retention(track_name);
        self.ensure_track(track_name, retention).await
    }

    async fn ensure_track(&self, track_name: &str, retention: Retention) -> Result<()> {
        ensure_origin_track(&self.origin, &self.track_namespace, track_name, retention).await
    }

    async fn origin_track(&self, track_name: &str) -> Result<()> {
        let (retention, unstated_delivery) = {
            let state = self.state.lock().await;
            state.ensure_open()?;
            (
                state.retention(track_name),
                (!state.delivery_stated.contains(track_name))
                    .then(|| state.sends_datagrams(track_name)),
            )
        };
        self.ensure_track(track_name, retention).await?;
        if let Some(datagrams) = unstated_delivery {
            self.origin
                .set_delivery(
                    &self.track_namespace,
                    &TrackName::from(track_name),
                    datagrams,
                )
                .await?;
            self.state
                .lock()
                .await
                .delivery_stated
                .insert(track_name.to_string());
        }
        Ok(())
    }

    pub(crate) async fn send_object(
        &self,
        track_name: &str,
        object: OutgoingObject,
    ) -> Result<(WriteOutcome, bool)> {
        self.origin_track(track_name).await?;
        let finishes = self.ledger.finishes(track_name);
        let (outcome, bytes) = self.write_object(track_name, object).await?;
        let sent = self
            .ledger
            .record_object(track_name, finishes, &outcome, bytes);
        Ok((outcome, sent))
    }

    pub(crate) async fn send_group(
        &self,
        track_name: &str,
        payload: Bytes,
    ) -> Result<(WriteOutcome, bool)> {
        self.origin_track(track_name).await?;
        let (outcome, bytes) = self.write_group(track_name, payload).await?;
        let sent = self.ledger.record_group(track_name, &outcome, bytes);
        Ok((outcome, sent))
    }

    pub(crate) async fn write_track_object(
        &self,
        track_name: &str,
        object: OutgoingObject,
    ) -> Result<WriteOutcome> {
        self.state.lock().await.ensure_open()?;
        Ok(self.write_object(track_name, object).await?.0)
    }

    pub(crate) async fn write_track_group(
        &self,
        track_name: &str,
        payload: Bytes,
    ) -> Result<WriteOutcome> {
        self.state.lock().await.ensure_open()?;
        Ok(self.write_group(track_name, payload).await?.0)
    }

    async fn write_object(
        &self,
        track_name: &str,
        object: OutgoingObject,
    ) -> Result<(WriteOutcome, usize)> {
        let track = TrackName::from(track_name);
        let mut bytes = object.payload.len();
        let outcome = if let Some(keys) = &self.keys {
            let full_track_name = FullTrackName::new(self.track_namespace.clone(), track.clone())?;
            let OutgoingObject {
                group,
                extension_headers,
                payload,
            } = object;
            let plain = PlainObject::from_loc(extension_headers, payload);
            let outcome = self
                .origin
                .write_transform(
                    &self.track_namespace,
                    &track,
                    group,
                    |location, publisher_priority| {
                        let result = keys.protect(
                            &full_track_name,
                            ObjectMetadata {
                                location,
                                publisher_priority,
                            },
                            &plain,
                        )?;
                        bytes = result.object.payload.len();
                        Ok::<_, E2eeError>((result.object.extension_headers, result.object.payload))
                    },
                )
                .await?;
            outcome?
        } else {
            self.origin
                .write(&self.track_namespace, &track, object)
                .await?
        };
        Ok((outcome, bytes))
    }

    async fn write_group(&self, track_name: &str, payload: Bytes) -> Result<(WriteOutcome, usize)> {
        let track = TrackName::from(track_name);
        let mut bytes = payload.len();
        let outcome = if let Some(keys) = &self.keys {
            let full_track_name = FullTrackName::new(self.track_namespace.clone(), track.clone())?;
            let plain = PlainObject::plain(payload);
            let outcome = self
                .origin
                .write_group_transform(
                    &self.track_namespace,
                    &track,
                    |location, publisher_priority| {
                        let result = keys.protect(
                            &full_track_name,
                            ObjectMetadata {
                                location,
                                publisher_priority,
                            },
                            &plain,
                        )?;
                        bytes = result.object.payload.len();
                        Ok::<_, E2eeError>((result.object.extension_headers, result.object.payload))
                    },
                )
                .await?;
            outcome?
        } else {
            self.origin
                .write_group(&self.track_namespace, &track, payload)
                .await?
        };
        Ok((outcome, bytes))
    }
}

pub(crate) struct ConnectedRelay {
    client: Arc<client::Session>,
    context: Arc<BroadcastContext>,
    handler: HandlerId,
    announcing: Mutex<()>,
    abandoned: watch::Sender<bool>,
    catalog: Arc<CatalogTrack>,
    _catalog_refresh: CatalogRefreshTask,
}

/// The session owns this handler, so holding the session here would be a
/// reference cycle.
struct RelayEvents {
    context: Arc<BroadcastContext>,
}

impl ConnectedRelay {
    // The browser session is !Send, but wasm32 runs on one thread.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn new(
        client: &Arc<client::Session>,
        namespace: Vec<String>,
        keys: Option<NamespaceKeys>,
    ) -> Self {
        let context = Arc::new(BroadcastContext {
            origin: client.original_publisher().clone(),
            track_namespace: TrackNamespace::from(namespace.as_slice()),
            namespace,
            state: Mutex::new(NamespaceState::default()),
            ledger: StreamLedger::default(),
            keys,
        });
        let handler = client.add_handler(Arc::new(RelayEvents {
            context: context.clone(),
        }));
        let catalog = Arc::new(CatalogTrack::new(context.clone(), client.clone()));
        let catalog_refresh = CatalogRefreshTask::run(catalog.clone(), context.keys.as_ref());
        Self {
            client: client.clone(),
            context,
            handler,
            announcing: Mutex::new(()),
            abandoned: watch::Sender::new(false),
            _catalog_refresh: catalog_refresh,
            catalog,
        }
    }

    pub(crate) fn client(&self) -> &Arc<client::Session> {
        &self.client
    }

    pub(crate) fn namespace(&self) -> &[String] {
        &self.context.namespace
    }

    pub(crate) fn streams(&self) -> Vec<StreamRecord> {
        self.context.ledger.snapshot()
    }

    pub(crate) fn transport_stats(&self) -> TransportStats {
        self.client.transport_stats()
    }

    fn stop_answering(&self) {
        self.client.remove_handler(self.handler);
    }

    pub(crate) async fn close(&self) -> Result<()> {
        let tracks = {
            let mut state = self.context.state.lock().await;
            if state.closed {
                return Ok(());
            }
            state.close();
            state.tracks()
        };
        let (tracks, mut result) = split_tracks_error(tracks);
        result = result.and(self.end_tracks(&tracks).await);
        result = result.and(self.catalog.end().await);
        result = result.and(self.withdraw_namespace().await);
        self.stop_answering();
        tracing::info!(track_namespace = %self.context.track_namespace, "broadcast closed");
        result
    }

    /// Ends the broadcast after the steps of `close` were dropped: withdraws
    /// every PUBLISH still unanswered, the catalog's too, so that none holds
    /// the session's publishing lock, then ends the namespace and the tracks.
    /// The caller bounds the wait, as PUBLISH_DONE takes that lock, which the
    /// application or another broadcast may hold.
    pub(crate) async fn abandon(&self) -> Result<()> {
        self.abandoned.send_replace(true);
        let tracks = {
            let mut state = self.context.state.lock().await;
            state.close();
            state.tracks()
        };
        let (tracks, mut result) = split_tracks_error(tracks);
        self.withdraw_publishes(&tracks).await;
        self.withdraw_publishes(&[CATALOG_TRACK_NAME.to_string()])
            .await;
        self.stop_answering();
        result = result.and(self.withdraw_namespace().await);
        result = result.and(self.end_tracks(&tracks).await);
        result.and(self.catalog.end().await)
    }

    /// Ends every track, even after one fails, and returns the first error.
    async fn end_tracks(&self, track_names: &[String]) -> Result<()> {
        let mut result = Ok(());
        for track_name in track_names {
            result = result.and(
                self.context
                    .origin
                    .end_track(&self.context.track_namespace, &TrackName::from(track_name))
                    .await,
            );
            self.context.ledger.finish(track_name);
        }
        result
    }

    /// Waits for an announce still running, then sends PUBLISH_NAMESPACE_DONE
    /// if the session still announces the namespace.
    async fn withdraw_namespace(&self) -> Result<()> {
        let _announcing = self.announcing.lock().await;
        if self.client.announces(&self.context.namespace) {
            self.client.unannounce(&self.context.namespace).await?;
        }
        Ok(())
    }

    pub(crate) async fn withdraw_publishes(&self, track_names: &[String]) {
        for track_name in track_names {
            self.context
                .origin
                .withdraw_publish(&self.context.track_namespace, &TrackName::from(track_name))
                .await;
        }
    }

    /// Drops `step` once the broadcast is abandoned.
    async fn unless_abandoned<T>(&self, step: impl Future<Output = T>) -> Result<T> {
        let mut abandoned = self.abandoned.subscribe();
        tokio::select! {
            biased;
            _ = abandoned.wait_for(|abandoned| *abandoned) => bail!("the broadcast was closed"),
            done = step => Ok(done),
        }
    }

    pub(crate) async fn announce(&self) -> Result<(), AnnounceError> {
        self.unless_abandoned(self.announce_namespace())
            .await
            .map_err(AnnounceError::Other)?
    }

    async fn announce_namespace(&self) -> Result<(), AnnounceError> {
        let _announcing = self.announcing.lock().await;
        let announce_needed = {
            let mut guard = self.context.state.lock().await;
            guard.ensure_open().map_err(AnnounceError::Other)?;
            guard.catalog.get_or_insert_default();
            !guard.announced
        };

        if announce_needed {
            self.client
                .announce(&self.context.namespace)
                .await
                .map_err(|error| AnnounceError::Request {
                    namespace: join_namespace(&self.context.namespace),
                    failure: error.failure,
                })?;
            self.context.state.lock().await.announced = true;
        }
        Ok(())
    }

    pub(crate) async fn send_object(
        &self,
        track_name: &str,
        object: OutgoingObject,
    ) -> Result<bool> {
        Ok(self.context.send_object(track_name, object).await?.1)
    }

    pub(crate) async fn send_group(&self, track_name: &str, payload: Bytes) -> Result<bool> {
        Ok(self.context.send_group(track_name, payload).await?.1)
    }

    pub(crate) fn has_keys(&self) -> bool {
        self.context.keys.is_some()
    }

    pub(crate) fn keys(&self) -> Option<&NamespaceKeys> {
        self.context.keys.as_ref()
    }

    pub(crate) async fn publish_track(
        &self,
        track_name: &str,
        options: client::PublishTrackOptions,
    ) -> Result<BroadcastTrackWriter> {
        self.context.state.lock().await.ensure_open()?;
        self.context
            .ensure_track(track_name, options.retention)
            .await?;
        self.context
            .state
            .lock()
            .await
            .offered_retentions
            .insert(track_name.to_string(), options.retention);
        let writer = self
            .client
            .publish_track(&self.context.namespace, track_name, options)
            .await?;
        self.context
            .state
            .lock()
            .await
            .delivery_stated
            .insert(track_name.to_string());
        Ok(BroadcastTrackWriter::new(
            self.context.clone(),
            track_name.to_string(),
            writer,
        ))
    }

    pub(crate) async fn end_group(&self, track_name: &str) -> Result<()> {
        self.context.origin_track(track_name).await?;
        self.context
            .origin
            .end_group(&self.context.track_namespace, &TrackName::from(track_name))
            .await?;
        self.context.ledger.finish(track_name);
        Ok(())
    }

    pub(crate) async fn accept_new_group_requests(
        &self,
        track_name: &str,
        requested: Arc<Notify>,
    ) -> Result<()> {
        self.context.register_track(track_name).await?;
        self.context
            .origin
            .accept_new_group_requests(
                &self.context.track_namespace,
                &TrackName::from(track_name),
                requested,
            )
            .await
    }

    pub(crate) async fn subscribed(&self, track_name: &str) -> watch::Receiver<bool> {
        self.context
            .origin
            .subscribed(&self.context.track_namespace, &TrackName::from(track_name))
            .await
    }

    pub(crate) async fn publish_on_demand(
        &self,
        track_name: &str,
        demand_sender: mpsc::UnboundedSender<TrackDemand>,
    ) -> Result<()> {
        self.context.register_track(track_name).await?;
        self.context
            .origin
            .publish_on_demand(
                &self.context.track_namespace,
                &TrackName::from(track_name),
                demand_sender,
            )
            .await
    }

    pub(crate) async fn declare_tracks(&self, track_names: &[String]) -> Result<()> {
        self.context
            .state
            .lock()
            .await
            .declared_tracks
            .extend(track_names.iter().cloned());
        Ok(self.announce().await?)
    }

    pub(crate) async fn wait_for_subscriber(&self) -> Result<()> {
        let mut subscribed = {
            let mut guard = self.context.state.lock().await;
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

    pub(crate) async fn offer_event_timeline(
        &self,
        track: Track,
        publisher_priority: u8,
        retention: Retention,
    ) -> Result<()> {
        self.context.ensure_track(&track.name, retention).await?;
        self.context
            .state
            .lock()
            .await
            .offered_retentions
            .insert(track.name.clone(), retention);
        self.context
            .origin
            .set_publisher_priority(
                &self.context.track_namespace,
                &TrackName::from(&track.name),
                publisher_priority,
            )
            .await?;
        self.update_metadata(|metadata| metadata.offer_event_timeline(track))
            .await
    }

    pub(crate) async fn update_metadata(
        &self,
        update: impl FnOnce(&mut CatalogMetadata) -> bool,
    ) -> Result<()> {
        self.announce().await?;
        {
            let mut guard = self.context.state.lock().await;
            guard.ensure_open()?;
            if !update(guard.catalog.get_or_insert_default()) {
                return Ok(());
            }
        }
        self.catalog.send().await
    }

    pub(crate) async fn remove_track(&self, track_name: &str) -> Result<()> {
        self.unless_abandoned(self.end_removed_track(track_name))
            .await?
    }

    async fn end_removed_track(&self, track_name: &str) -> Result<()> {
        let dropped = {
            let mut guard = self.context.state.lock().await;
            guard.ensure_open()?;
            guard.remove_track(track_name)?
        };
        let Some(dropped) = dropped else {
            return Ok(());
        };
        self.catalog.send().await?;
        for name in dropped {
            self.context
                .origin
                .end_track(&self.context.track_namespace, &TrackName::from(&name))
                .await?;
            self.context.ledger.finish(&name);
            tracing::info!(track_namespace = %self.context.track_namespace, track_name = %name, "track removed");
        }
        Ok(())
    }
}

impl EventHandler for RelayEvents {
    fn handle(&self, event: SessionEvent) -> HandlerFuture<'_> {
        Box::pin(async move {
            match event {
                SessionEvent::Subscribe(handler) => self
                    .serve_subscribe(handler)
                    .await
                    .map(SessionEvent::Subscribe),
                SessionEvent::Unsubscribe(handler) => {
                    let request_id = handler.subscribe_id();
                    let subscribed = self.context.origin.subscribed_track(&handler).await;
                    let owned = match &subscribed {
                        Some((namespace, track_name)) => self.owns(namespace, track_name).await,
                        None => false,
                    };
                    if !owned {
                        // A write still in flight may yet open a record of the track.
                        if let Some((namespace, track_name)) = &subscribed
                            && *namespace == self.context.track_namespace
                            && let Some(track_name) = track_name.to_str()
                        {
                            self.context.ledger.finish(track_name);
                        }
                        return Some(SessionEvent::Unsubscribe(handler));
                    }
                    // Released meanwhile, by `end_track` or another handler.
                    let Some((namespace, track_name)) = self.context.origin.release(&handler).await
                    else {
                        return Some(SessionEvent::Unsubscribe(handler));
                    };
                    if let Some(track_name) = track_name.to_str() {
                        self.context.ledger.finish(track_name);
                    }
                    tracing::info!(request_id, track_namespace = %namespace, %track_name, "UNSUBSCRIBE received; track released");
                    None
                }
                event @ (SessionEvent::Disconnected() | SessionEvent::ProtocolViolation()) => {
                    self.context.state.lock().await.disconnect();
                    Some(event)
                }
                event => self.context.origin.handle(event).await,
            }
        })
    }
}

impl RelayEvents {
    /// Whether this broadcast, and not another one on the session, answers for
    /// a subscription to the track: it serves it, or has a stream record of it
    /// to finish.
    async fn owns(&self, namespace: &TrackNamespace, track_name: &TrackName) -> bool {
        if *namespace != self.context.track_namespace {
            return false;
        }
        let Some(track_name) = track_name.to_str() else {
            return false;
        };
        let state = self.context.state.lock().await;
        state.subscribable(track_name)
            || state.published_tracks.contains(track_name)
            || self.context.ledger.has_open(track_name)
    }

    async fn serve_subscribe(&self, handler: SubscribeHandler) -> Option<SubscribeHandler> {
        let namespace = handler.track_namespace.clone();
        if namespace != self.context.track_namespace {
            return Some(handler);
        }
        let Some(track_name) = handler.track_name.to_str().map(str::to_string) else {
            return Some(handler);
        };
        let (subscribable, published, retention) = {
            let state = self.context.state.lock().await;
            (
                state.subscribable(&track_name),
                state.published_tracks.contains(&track_name),
                state.retention(&track_name),
            )
        };
        if !(subscribable || published) {
            return Some(handler);
        }
        let servable = if subscribable {
            ensure_origin_track(&self.context.origin, &namespace, &track_name, retention)
                .await
                .map_err(|error| (RequestErrorCode::InternalError, error.to_string()))
        } else {
            Err((
                RequestErrorCode::TrackDoesNotExist,
                format!("{track_name} is not in the catalog any more"),
            ))
        };
        if let Err((code, reason)) = servable {
            if let Err(err) = handler.error(code, reason).await {
                tracing::warn!(track_namespace = %namespace, %track_name, error = ?err, "failed to reject SUBSCRIBE");
            }
            return None;
        }
        match self.context.origin.accept_subscribe(handler).await {
            Ok(None) => {}
            Ok(Some(handler)) => return Some(handler),
            Err(err) => {
                tracing::warn!(track_namespace = %namespace, %track_name, error = ?err, "failed to accept SUBSCRIBE");
                return None;
            }
        }
        self.context
            .state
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

/// Lets the broadcast finish ending when its tracks cannot be listed.
fn split_tracks_error(tracks: Result<Vec<String>>) -> (Vec<String>, Result<()>) {
    match tracks {
        Ok(tracks) => (tracks, Ok(())),
        Err(error) => (Vec::new(), Err(error)),
    }
}

fn catalog_track_names(metadata: &CatalogMetadata) -> Result<HashSet<String>> {
    // Track names do not depend on the namespace.
    Ok(build_catalog("", metadata)?
        .tracks
        .into_iter()
        .map(|track| track.name)
        .collect())
}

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
            first_group_id(),
            retention,
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use moqt::{
        RequestFailure, Session, Subscription,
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
            source_audio_delivery: AudioDelivery::Subgroup,
            source_audio_dred: false,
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
        // Arrange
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

        // Act
        session_a.go_away(relay_b.url.clone()).await.unwrap();
        let mut requests_b = relay_b.wait_for_request("PUBLISH_NAMESPACE live/cam").await;
        for expected in [
            format!("PUBLISH live/cam/{VIDEO_TRACK_NAME}"),
            format!("PUBLISH live/cam/{CATALOG_TRACK_NAME}"),
        ] {
            if !requests_b.contains(&expected) {
                requests_b.extend(relay_b.wait_for_request(&expected).await);
            }
        }

        // Assert
        assert!(
            requests_b.contains(&"PUBLISH_NAMESPACE live/cam".to_string()),
            "{requests_b:?}"
        );
        assert!(
            requests_b.contains(&format!("PUBLISH live/cam/{VIDEO_TRACK_NAME}")),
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

        // Act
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

    fn sent_catalog(sent_since_tick: Option<bool>) -> NamespaceState {
        NamespaceState {
            catalog_sent_since_tick: sent_since_tick,
            ..NamespaceState::default()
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
        let unannounced = NamespaceState::default();
        let announced = NamespaceState {
            catalog: Some(CatalogMetadata::default()),
            ..NamespaceState::default()
        };

        // Act / Assert
        assert!(!unannounced.subscribable(CATALOG_TRACK_NAME));
        assert!(announced.subscribable(CATALOG_TRACK_NAME));
        assert!(!announced.subscribable("video"));
    }

    #[test]
    fn a_declared_track_is_subscribable_before_the_catalog_lists_it() {
        // Arrange
        let mut state = NamespaceState::default();
        state.declared_tracks.insert("video/profile_1".to_string());

        // Act / Assert
        assert!(state.subscribable("video/profile_1"));
        assert!(!state.subscribable("video/profile_2"));
    }

    #[tokio::test]
    async fn a_wait_for_a_subscriber_ends_on_subscribe_or_disconnect() {
        // Arrange
        let mut state = NamespaceState::default();
        let mut subscribed = state.subscribed_sender().subscribe();
        let mut other = NamespaceState::default();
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

    struct NextHandler {
        passed_on: mpsc::UnboundedSender<String>,
    }

    impl EventHandler for NextHandler {
        fn handle(&self, event: SessionEvent) -> HandlerFuture<'_> {
            Box::pin(async move {
                let handler = match event {
                    SessionEvent::Subscribe(handler) => handler,
                    SessionEvent::Unsubscribe(_) => {
                        let _ = self.passed_on.send("UNSUBSCRIBE".to_string());
                        return Some(event);
                    }
                    _ => return Some(event),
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
            })
        }
    }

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

    async fn answered_subscribe(
        relay_session: &Session,
        namespace: &str,
        track: &str,
    ) -> Option<Result<Subscription, RequestFailure>> {
        let mut subscriber = relay_session.subscriber();
        tokio::time::timeout(
            TEST_TIMEOUT,
            subscriber.subscribe(
                parse_namespace_path(namespace),
                TrackName::from(track),
                moqt::subscribe::SubscribeOption::default(),
            ),
        )
        .await
        .ok()
    }

    async fn relay_subscribe(relay_session: &Session, namespace: &str, track: &str) -> bool {
        matches!(
            answered_subscribe(relay_session, namespace, track).await,
            Some(Ok(_))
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
    async fn a_listed_name_in_another_namespace_is_passed_on() {
        // Arrange
        let mut relay = FakeRelay::spawn("listed-name-elsewhere");
        let (_broadcast, mut passed_on) = broadcast_with_next_handler(&relay).await;
        relay.received_catalogs().await;
        let relay_session = relay.session().await;

        // Act
        relay_subscribe(&relay_session, "other/ns", "video_cmaf").await;

        // Assert
        assert_eq!(
            passed_on.try_recv().ok().as_deref(),
            Some("other/ns/video_cmaf")
        );
    }

    #[tokio::test]
    async fn a_removed_track_is_rejected_as_not_in_the_catalog_any_more() {
        // Arrange
        let mut relay = FakeRelay::spawn("removed-track-code");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        broadcast.remove_track(VIDEO_TRACK_NAME).await.unwrap();
        relay
            .wait_for_publish_done("live/cam", &[VIDEO_TRACK_NAME])
            .await;
        let relay_session = relay.session().await;

        // Act
        let answer = answered_subscribe(&relay_session, "live/cam", VIDEO_TRACK_NAME).await;

        // Assert
        let Some(Err(RequestFailure::Rejected { code, reason, .. })) = answer else {
            panic!("the SUBSCRIBE must be rejected: {answer:?}");
        };
        assert_eq!(code, RequestErrorCode::TrackDoesNotExist);
        assert_eq!(reason, "video is not in the catalog any more");
    }

    #[tokio::test]
    async fn a_listed_track_the_origin_keeps_otherwise_is_rejected_as_an_internal_error() {
        // Arrange: the session registered the track with another retention than the broadcast's
        let mut relay = FakeRelay::spawn("other-retention");
        let broadcast = connected_broadcast(&relay).await;
        broadcast
            .session()
            .publish_track(
                &["live", "cam"],
                "prompt",
                client::PublishTrackOptions {
                    retention: Retention::NewestOnly,
                    ..client::PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        broadcast
            .declare_tracks(&["prompt".to_string()])
            .await
            .unwrap();
        relay.received_catalogs().await;
        let relay_session = relay.session().await;

        // Act
        let answer = answered_subscribe(&relay_session, "live/cam", "prompt").await;

        // Assert
        let Some(Err(RequestFailure::Rejected { code, reason, .. })) = answer else {
            panic!("the SUBSCRIBE must be rejected: {answer:?}");
        };
        assert_eq!(code, RequestErrorCode::InternalError);
        assert!(reason.contains("prompt keeps"), "{reason}");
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
    async fn a_catalog_registered_with_publish_track_keeps_its_retention() {
        // Arrange
        let mut relay = FakeRelay::spawn("own-catalog-retention");
        let broadcast = live_cam(&relay).await;
        broadcast.announce().await.unwrap();
        let catalog = broadcast
            .publish_track(CATALOG_TRACK_NAME, client::PublishTrackOptions::default())
            .await
            .unwrap();
        let relay_session = relay.session().await;

        // Act
        let written = catalog.write_group(Bytes::from_static(b"{}")).await;
        let subscribed = relay_subscribe(&relay_session, "live/cam", CATALOG_TRACK_NAME).await;

        // Assert
        assert!(written.is_ok(), "{:?}", written.err());
        assert!(
            subscribed,
            "the catalog keeps the retention it was registered with"
        );
    }

    #[tokio::test]
    async fn publishing_a_catalog_the_broadcast_sent_with_another_retention_is_refused() {
        // Arrange
        let mut relay = FakeRelay::spawn("own-catalog-after-sent");
        let broadcast = connected_broadcast(&relay).await;
        relay.received_catalogs().await;

        // Act
        let published = broadcast
            .publish_track(CATALOG_TRACK_NAME, client::PublishTrackOptions::default())
            .await;

        // Assert: the catalog the broadcast sent keeps its NewestOnly retention
        let Some(error) = published.err() else {
            panic!("the catalog already keeps NewestOnly");
        };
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

    /// Returns once the publisher handled the UNSUBSCRIBE: it answers the
    /// TRACK_STATUS sent after it.
    async fn unsubscribe_and_wait(
        relay: &mut FakeRelay,
        subscription: &Subscription,
        namespace: &str,
        track_name: &str,
    ) {
        let subscriber = relay.session().await.subscriber();
        subscriber.unsubscribe(subscription).await.unwrap();
        tokio::time::timeout(
            TEST_TIMEOUT,
            subscriber.track_status(
                parse_namespace_path(namespace),
                TrackName::from(track_name),
                Vec::new(),
            ),
        )
        .await
        .expect("the TRACK_STATUS must be answered")
        .unwrap();
    }

    #[tokio::test]
    async fn an_unsubscribe_from_a_listed_track_with_nothing_sent_is_not_passed_on() {
        // Arrange
        let mut relay = FakeRelay::spawn("unsubscribe-listed-unsent");
        let (_broadcast, mut passed_on) = broadcast_with_next_handler(&relay).await;
        relay.received_catalogs().await;
        let subscription = relay.subscribe("live/cam", "video_cmaf").await;

        // Act
        unsubscribe_and_wait(&mut relay, &subscription, "live/cam", "video_cmaf").await;

        // Assert
        assert!(passed_on.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_unsubscribe_from_a_track_the_broadcast_does_not_own_is_passed_on() {
        // Arrange: the session serves `prompt`, which the broadcast never listed
        let mut relay = FakeRelay::spawn("unsubscribe-unowned");
        let broadcast = connected_broadcast(&relay).await;
        let _writer = broadcast
            .session()
            .publish_track(
                &["live", "cam"],
                "prompt",
                client::PublishTrackOptions::default(),
            )
            .await
            .unwrap();
        relay.received_catalogs().await;
        let subscription = relay.subscribe("live/cam", "prompt").await;
        // Added after the SUBSCRIBE, which it would refuse
        let (passed_on_sender, mut passed_on) = mpsc::unbounded_channel();
        broadcast.session().add_handler(Arc::new(NextHandler {
            passed_on: passed_on_sender,
        }));

        // Act
        unsubscribe_and_wait(&mut relay, &subscription, "live/cam", "prompt").await;

        // Assert
        assert_eq!(passed_on.try_recv().ok().as_deref(), Some("UNSUBSCRIBE"));
    }

    /// Two broadcasts on one session, each sending an open group of the CMAF
    /// track of its video track, which the relay takes by SUBSCRIBE. The first
    /// one's handler sees every UNSUBSCRIBE before the second one's.
    async fn two_subscribed_broadcasts(
        relay: &mut FakeRelay,
        tracks: [(&str, &str); 2],
    ) -> ([Broadcast; 2], Vec<Subscription>) {
        let session = relay.connect().await;
        let broadcasts =
            tracks.map(|(namespace, _)| Broadcast::new(&session, vec![namespace.to_string()]));
        let mut subscriptions = Vec::new();
        for (broadcast, (namespace, video_track)) in broadcasts.iter().zip(tracks) {
            broadcast
                .update_video_catalog(video_track, video_track_info())
                .await
                .unwrap();
            let cmaf_track = format!("{video_track}_cmaf");
            subscriptions.push(relay.subscribe(namespace, &cmaf_track).await);
            broadcast
                .send_object(&cmaf_track, keyframe_object(1))
                .await
                .unwrap();
        }
        (broadcasts, subscriptions)
    }

    fn assert_stream_open(broadcast: &Broadcast, track_name: &str, open: bool) {
        let streams = broadcast.streams();
        assert!(
            streams
                .iter()
                .any(|stream| stream.track_name == track_name && stream.is_open() == open),
            "{track_name} open={open}: {streams:?}"
        );
    }

    #[tokio::test]
    async fn an_unsubscribe_leaves_the_same_named_track_of_another_broadcast_open() {
        // Arrange
        let mut relay = FakeRelay::spawn("unsubscribe-other-broadcast");
        let ([first, _second], subscriptions) =
            two_subscribed_broadcasts(&mut relay, [("first", "video"), ("second", "video")]).await;

        // Act
        unsubscribe_and_wait(&mut relay, &subscriptions[1], "second", "video_cmaf").await;

        // Assert
        assert_stream_open(&first, "video_cmaf", true);
    }

    #[tokio::test]
    async fn an_unsubscribe_finishes_the_stream_record_of_the_broadcast_it_names() {
        // Arrange
        let mut relay = FakeRelay::spawn("unsubscribe-second-broadcast");
        let ([_first, second], subscriptions) =
            two_subscribed_broadcasts(&mut relay, [("first", "video"), ("second", "video")]).await;

        // Act
        unsubscribe_and_wait(&mut relay, &subscriptions[1], "second", "video_cmaf").await;

        // Assert
        assert_stream_open(&second, "video_cmaf", false);
    }

    #[tokio::test]
    async fn an_unsubscribe_finishes_the_stream_record_of_the_broadcast_that_owns_the_track() {
        // Arrange: two broadcasts of one namespace with different tracks
        let mut relay = FakeRelay::spawn("unsubscribe-same-namespace");
        let ([first, second], subscriptions) =
            two_subscribed_broadcasts(&mut relay, [("live", "front"), ("live", "back")]).await;

        // Act
        unsubscribe_and_wait(&mut relay, &subscriptions[1], "live", "back_cmaf").await;

        // Assert
        assert_stream_open(&second, "back_cmaf", false);
        assert_stream_open(&first, "front_cmaf", true);
    }

    #[tokio::test]
    async fn a_group_ended_while_its_first_object_is_being_sent_is_not_recorded_as_open() {
        // Arrange: the relay subscribes, and the next send waits for its stream
        let mut relay = FakeRelay::spawn("end-group-in-flight");
        let broadcast = relay.broadcast(&["live"]).await;
        broadcast.announce().await.unwrap();
        broadcast
            .send_object("data", keyframe_object(1))
            .await
            .unwrap();
        let _subscription = relay.subscribe("live", "data").await;
        let mut send = std::pin::pin!(broadcast.send_object("data", keyframe_object(2)));
        assert!(futures_util::poll!(&mut send).is_pending());

        // Act
        broadcast.end_group("data").await.unwrap();
        let sent = send.await.unwrap();

        // Assert
        assert!(sent);
        assert!(!broadcast.streams().iter().any(|stream| stream.is_open()));
    }

    #[tokio::test]
    async fn an_unsubscribe_while_an_uncataloged_track_s_object_is_being_sent_leaves_none_open() {
        // Arrange: no record is open, so the broadcast does not own the track
        let mut relay = FakeRelay::spawn("unsubscribe-in-flight");
        let broadcast = relay.broadcast(&["live"]).await;
        broadcast.announce().await.unwrap();
        broadcast
            .send_object("data", keyframe_object(1))
            .await
            .unwrap();
        let subscription = relay.subscribe("live", "data").await;
        let mut send = std::pin::pin!(broadcast.send_object("data", keyframe_object(2)));
        assert!(futures_util::poll!(&mut send).is_pending());

        // Act
        unsubscribe_and_wait(&mut relay, &subscription, "live", "data").await;
        let sent = send.await.unwrap();

        // Assert
        assert!(sent);
        assert!(!broadcast.streams().iter().any(|stream| stream.is_open()));
    }

    #[tokio::test]
    async fn an_unsubscribe_finishes_the_stream_record_of_a_track_outside_the_catalog() {
        // Arrange: `send_object` registers the track, which `serve_subscribe` leaves
        // to the session
        let mut relay = FakeRelay::spawn("unsubscribe-uncataloged");
        let broadcast = relay.broadcast(&["live"]).await;
        broadcast.announce().await.unwrap();
        broadcast
            .send_object("data", keyframe_object(1))
            .await
            .unwrap();
        let subscription = relay.subscribe("live", "data").await;
        broadcast
            .send_object("data", keyframe_object(2))
            .await
            .unwrap();
        assert_stream_open(&broadcast, "data", true);

        // Act
        unsubscribe_and_wait(&mut relay, &subscription, "live", "data").await;

        // Assert
        assert_stream_open(&broadcast, "data", false);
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

        // Assert: the catalog after the media tracks and before the namespace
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
    async fn close_ends_tracks_registered_with_publish_track_before_the_namespace() {
        // Arrange
        let mut relay = FakeRelay::spawn("close-published-track");
        let broadcast = live_cam(&relay).await;
        broadcast.announce().await.unwrap();
        broadcast
            .publish_track(
                "events",
                client::PublishTrackOptions {
                    publish: true,
                    ..client::PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        relay.wait_for_request("PUBLISH live/cam/events").await;

        // Act
        broadcast.close().await.unwrap();
        let requests = relay
            .wait_for_request("PUBLISH_NAMESPACE_DONE live/cam")
            .await;

        // Assert: PUBLISH_DONE for the track, then for the namespace
        let events_done = requests
            .iter()
            .position(|request| request == "PUBLISH_DONE live/cam/events");
        let namespace_done = requests
            .iter()
            .position(|request| request == "PUBLISH_NAMESPACE_DONE live/cam");
        assert!(events_done.is_some(), "{requests:?}");
        assert!(events_done < namespace_done, "{requests:?}");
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
        let closed_again = tokio::time::timeout(TEST_TIMEOUT, broadcast.close())
            .await
            .expect("a second close returns the first close's result");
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
        let second_error = tokio::time::timeout(TEST_TIMEOUT, second)
            .await
            .expect("the later close returns once the first finished")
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
            let mut state = connected.context.state.lock().await;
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
            .context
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
    async fn an_idle_catalog_is_resent_at_every_second_tick() {
        // Arrange: the catalog is sent once, after the refresh started
        let mut relay = FakeRelay::spawn("refresh-idle-catalog");
        let _broadcast = connected_broadcast(&relay).await;
        assert_eq!(relay.received_catalogs().await.len(), 1);

        // Act: four 15 s ticks pass
        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(61)).await;
        tokio::time::resume();
        let resent = relay.received_catalogs().await;

        // Assert: the second and fourth ticks resend; the first and third follow a send
        assert_eq!(resent.len(), 2);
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
                    delivery: AudioDelivery::Subgroup,
                    dred: false,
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
    async fn a_subscribe_the_broadcast_accepts_reaches_the_catalog_writer_s_next_subscriber() {
        // Arrange
        let mut relay = FakeRelay::spawn("catalog-next-subscriber");
        let broadcast = connected_broadcast(&relay).await;
        let writer = broadcast
            .publish_track(
                CATALOG_TRACK_NAME,
                client::PublishTrackOptions {
                    retention: Retention::NewestOnly,
                    ..client::PublishTrackOptions::default()
                },
            )
            .await
            .unwrap();
        relay.received_catalogs().await;
        let relay_session = relay.session().await;
        relay.unsubscribe_published(&relay_session).await;

        // Act
        let subscribed = relay_subscribe(&relay_session, "live/cam", CATALOG_TRACK_NAME).await;
        let woken = tokio::time::timeout(TEST_TIMEOUT, writer.next_subscriber()).await;

        // Assert
        assert!(subscribed);
        assert!(woken.is_ok_and(|woken| woken));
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

    #[tokio::test]
    async fn a_failed_announce_names_the_request_failure_as_its_source() {
        // Arrange: the relay holds its PUBLISH_NAMESPACE answer
        let (_answer_namespace, namespace_gate) = oneshot::channel();
        let mut relay = FakeRelay::spawn_gated("announce-failure", Some(namespace_gate), None);
        let broadcast = live_cam(&relay).await;
        let announcing = tokio::spawn({
            let broadcast = broadcast.clone();
            async move { broadcast.announce().await }
        });
        relay.wait_for_request("PUBLISH_NAMESPACE live/cam").await;

        // Act
        relay.session().await.close().await;
        let error = tokio::time::timeout(TEST_TIMEOUT, announcing)
            .await
            .expect("the announce ends with the session")
            .unwrap()
            .unwrap_err();

        // Assert
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<RequestFailure>());
        assert!(
            matches!(source, Some(RequestFailure::SessionClosed(_))),
            "{error:?}"
        );
    }
}
