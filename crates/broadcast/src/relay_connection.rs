mod catalog_refresh_task;
mod catalog_track;
mod token_refresh_task;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use moqt::{
    AuthorizationTokenSource, CertificateVerification, ClientConfig, Endpoint, RequestErrorCode,
    Session, SessionEvent, TransportStats,
    client::{self, EventHandler},
    executor::{self, AbortOnDrop, JoinHandle},
    publish::{Origin, OutgoingObject, Retention, TrackDemand, WriteOutcome},
    subscribe::SubscribeHandler,
};
use msf::{CATALOG_TRACK_NAME, Track};
use tokio::sync::{Mutex, Notify, mpsc, watch};

use crate::{
    broadcast::{CatalogMetadata, build_catalog},
    stream_ledger::{StreamLedger, StreamRecord},
};
use catalog_refresh_task::CatalogRefreshTask;
use catalog_track::CatalogTrack;
pub use token_refresh_task::TokenRefreshTask;

/// Matches the relay's default RELAY_CACHE_TTL_SECS, so a FETCH the relay
/// forwards for a range it never cached can still be answered here.
const FETCH_CACHE_RETENTION: Duration = Duration::from_secs(60);

#[cfg(not(target_arch = "wasm32"))]
type RelayTransport = moqt::NATIVE;
#[cfg(target_arch = "wasm32")]
type RelayTransport = moqt::BROWSER;

#[derive(Debug, Clone)]
pub struct MoqtTarget {
    pub url: String,
    pub auth_token: Option<String>,
    pub verify_certificate: bool,
}

/// Connects on first use, or publishes on a session it is given; without
/// either nothing is ever sent.
#[derive(Clone)]
pub struct RelayConnection {
    target: Option<MoqtTarget>,
    /// Read by every CLIENT_SETUP.
    auth_token: Option<Arc<Mutex<String>>>,
    connected: Arc<Mutex<Option<Arc<ConnectedRelay>>>>,
    ledger: StreamLedger,
}

type TrackKey = (String, String);

#[derive(Default)]
struct RelayState {
    announced_namespaces: HashSet<String>,
    catalogs: HashMap<String, CatalogMetadata>,
    /// Per namespace path whose catalog has been sent, whether it was sent
    /// since the previous `CatalogRefreshTask` tick.
    catalog_sent_since_tick: HashMap<String, bool>,
    /// Per namespace path, the tracks a SUBSCRIBE is accepted for before the
    /// catalog lists them.
    declared_tracks: HashMap<String, HashSet<String>>,
    /// Per namespace path, the tracks PUBLISH has been sent for. The origin
    /// keeps them after `remove_track`, so `serve_subscribe` rejects a
    /// SUBSCRIBE for one that is not subscribable; the owner would hand it to
    /// the origin.
    published_tracks: HashMap<String, HashSet<String>>,
    /// Whether a SUBSCRIBE in the namespace has been accepted. Dropped on
    /// disconnect, which ends every wait for one.
    subscribed: HashMap<String, watch::Sender<bool>>,
    disconnected: bool,
}

impl RelayState {
    fn disconnect(&mut self) {
        self.disconnected = true;
        self.subscribed.clear();
    }

    fn subscribed_sender(&mut self, namespace_path: &str) -> &watch::Sender<bool> {
        self.subscribed
            .entry(namespace_path.to_string())
            .or_insert_with(|| watch::channel(false).0)
    }

    /// The catalog once the announce has started, the declared tracks, and
    /// the tracks the catalog lists, published or not: a relay that no longer
    /// takes a track from its PUBLISH subscribes to it.
    fn subscribable(&self, namespace_path: &str, track_name: &str) -> bool {
        if track_name == CATALOG_TRACK_NAME {
            return self.catalogs.contains_key(namespace_path);
        }
        if self
            .declared_tracks
            .get(namespace_path)
            .is_some_and(|tracks| tracks.contains(track_name))
        {
            return true;
        }
        self.catalogs
            .get(namespace_path)
            .and_then(|metadata| catalog_track_names(namespace_path, metadata).ok())
            .is_some_and(|track_names| track_names.contains(track_name))
    }

    fn published(&self, namespace_path: &str, track_name: &str) -> bool {
        self.published_tracks
            .get(namespace_path)
            .is_some_and(|tracks| tracks.contains(track_name))
    }

    /// Returns the namespaces whose catalog was not sent since the previous
    /// tick, and marks every namespace unsent for the next tick.
    fn take_catalogs_to_refresh(&mut self) -> Vec<String> {
        self.catalog_sent_since_tick
            .iter_mut()
            .filter_map(|(namespace_path, sent)| {
                (!std::mem::take(sent)).then(|| namespace_path.clone())
            })
            .collect()
    }

    fn sent_catalogs(&self) -> Vec<String> {
        self.catalog_sent_since_tick.keys().cloned().collect()
    }
}

pub(crate) struct ConnectedRelay {
    owned: Option<OwnedSession>,
    session: Arc<Session>,
    origin: Origin,
    state: Arc<Mutex<RelayState>>,
    /// Held from checking `announced_namespaces` until the answer, so
    /// concurrent announces share one PUBLISH_NAMESPACE.
    announcing: Mutex<()>,
    catalog: Arc<CatalogTrack>,
    _catalog_refresh: CatalogRefreshTask,
    ledger: StreamLedger,
    events: RelayEvents,
}

struct OwnedSession {
    _event_task: AbortOnDrop,
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl EventHandler for RelayConnection {
    async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
        RelayConnection::handle(self, event).await
    }
}

#[derive(Clone)]
struct RelayEvents {
    origin: Origin,
    state: Arc<Mutex<RelayState>>,
    ledger: StreamLedger,
}

impl RelayConnection {
    // The browser session is !Send, but wasm32 runs on one thread; natively
    // the Arc is shared across tokio worker threads.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub fn new(target: Option<MoqtTarget>) -> Self {
        let auth_token = target
            .as_ref()
            .and_then(|target| target.auth_token.clone())
            .map(|token| Arc::new(Mutex::new(token)));
        Self {
            target,
            auth_token,
            connected: Arc::new(Mutex::new(None)),
            ledger: StreamLedger::default(),
        }
    }

    /// Publishes on `session`, whose owner keeps reading its events and passes
    /// each to `handle` first. The broadcasts write into `origin`, which the
    /// owner may share with tracks of its own. `close` leaves the session open.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub fn with_session(session: Arc<Session>, origin: Origin) -> Self {
        let ledger = StreamLedger::default();
        let relay = ConnectedRelay::new(false, session, origin, ledger.clone());
        Self {
            target: None,
            auth_token: None,
            connected: Arc::new(Mutex::new(Some(Arc::new(relay)))),
            ledger,
        }
    }

    /// `with_session` on `session`'s connection and `Origin`. Add it to
    /// `session` with `add_handler` before a broadcast on it announces, so it
    /// takes the broadcasts' requests before the `Origin` does.
    pub fn with_client_session(session: &client::Session) -> Self {
        Self::with_session(session.moqt_session().clone(), session.origin().clone())
    }

    /// Answers SUBSCRIBE, UNSUBSCRIBE, FETCH, FETCH_CANCEL and TRACK_STATUS
    /// for the broadcasts on a session given to `with_session`, and returns
    /// every other event. That includes a SUBSCRIBE in a namespace no
    /// broadcast here publishes, a SUBSCRIBE for a track no broadcast here
    /// has published (the owner may publish it with the `origin` given to
    /// `with_session`), and an UNSUBSCRIBE that this `origin` does not know.
    /// `Disconnected` and `ProtocolViolation` are returned too, after they
    /// ended the broadcasts' sends.
    pub async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
        let connected = self.connected.lock().await.clone();
        match connected {
            Some(relay) => relay.events.handle(event).await,
            None => Some(event),
        }
    }

    pub fn streams(&self) -> Vec<StreamRecord> {
        self.ledger.snapshot()
    }

    /// Returns once the CONNECTION_CLOSE has been sent; exiting before that
    /// leaves the relay to end the session only after its idle timeout.
    pub async fn close(&self) {
        let connected = self.connected.lock().await.clone();
        if let Some(connected) = connected
            && connected.owned.is_some()
        {
            connected.session.close().await;
        }
    }

    /// Sends `token` to the relay on an open session and uses it for every
    /// later CLIENT_SETUP. Fails, keeping the previous token, when `token` is
    /// not a JWT with an `appId` claim, the relay refuses it, the session has
    /// ended, or the connection was given no token.
    pub async fn refresh_auth_token(&self, token: String) -> Result<()> {
        let Some(current) = &self.auth_token else {
            bail!("the relay connection has no token to refresh");
        };
        let app_id = token_app_id(&token)?;
        let connected = self.connected.lock().await;
        if let Some(relay) = connected.clone() {
            // Sends wait for this lock, so the relay's answer is awaited without it.
            drop(connected);
            relay
                .session
                .subscriber()
                .refresh_authorization_token(app_id, &token)
                .await
                .context("refresh the authorization token")?;
        }
        // Without a session the lock is still held, so a connect starting now sends `token`.
        *current.lock().await = token;
        Ok(())
    }

    /// `None` until the relay session exists; the lock is also held for the
    /// whole connect, so a caller during it sees `None` as well.
    pub fn transport_stats(&self) -> Option<TransportStats> {
        let connected = self.connected.try_lock().ok()?.clone()?;
        Some(connected.session.transport_stats())
    }

    /// Runs `Origin::withdraw_publish` for each of `track_names`; never
    /// connects.
    pub(crate) async fn withdraw_publishes(&self, namespace: &[String], track_names: &[String]) {
        let Some(relay) = self.connected.lock().await.clone() else {
            return;
        };
        let namespace_path = namespace.join("/");
        for track_name in track_names {
            relay
                .origin
                .withdraw_publish(&namespace_path, track_name)
                .await;
        }
    }

    /// The relay session to send on, connected on first use; it follows the
    /// relay's GOAWAY (`ClientConfig::follow_go_away`).
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) async fn connected(&self) -> Result<Option<Arc<ConnectedRelay>>> {
        let mut connected = self.connected.lock().await;
        if let Some(relay) = connected.as_ref() {
            return Ok(Some(relay.clone()));
        }
        let Some(target) = &self.target else {
            return Ok(None);
        };
        let relay = Arc::new(
            ConnectedRelay::connect(target, self.auth_token.clone(), self.ledger.clone()).await?,
        );
        *connected = Some(relay.clone());
        Ok(Some(relay))
    }
}

/// The `appId` claim of a JWT, read without verifying the token: the relay
/// verifies it. Fails when `token` is not a JWT or has no `appId` claim.
fn token_app_id(token: &str) -> Result<String> {
    let claims = token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
        .and_then(|payload| serde_json::from_slice::<serde_json::Value>(&payload).ok())
        .context("the token is not a JWT")?;
    claims["appId"]
        .as_str()
        .map(str::to_owned)
        .context("the token has no appId claim")
}

impl ConnectedRelay {
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    async fn connect(
        target: &MoqtTarget,
        auth_token: Option<Arc<Mutex<String>>>,
        ledger: StreamLedger,
    ) -> Result<Self> {
        let endpoint = Endpoint::<RelayTransport>::create_client(&ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                target.verify_certificate,
            ),
            authorization_token: auth_token.map(AuthorizationTokenSource::shared),
            ..ClientConfig::default()
        })?;
        let connecting = endpoint
            .connect(&target.url)
            .await
            .context("connect moqt transport")?;
        let session = Arc::new(connecting.await.context("establish moqt session")?);
        Ok(Self::new(true, session, Origin::default(), ledger))
    }

    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    fn new(
        owns_session: bool,
        session: Arc<Session>,
        origin: Origin,
        ledger: StreamLedger,
    ) -> Self {
        let state = Arc::new(Mutex::new(RelayState::default()));
        let events = RelayEvents {
            origin: origin.clone(),
            state: state.clone(),
            ledger: ledger.clone(),
        };
        let owned = owns_session.then(|| OwnedSession {
            _event_task: Self::spawn_event_loop(session.clone(), events.clone()).abort_on_drop(),
        });
        let catalog = Arc::new(CatalogTrack::new(
            session.clone(),
            origin.clone(),
            state.clone(),
            ledger.clone(),
        ));
        Self {
            owned,
            session,
            origin,
            state,
            announcing: Mutex::new(()),
            _catalog_refresh: CatalogRefreshTask::run(catalog.clone()),
            catalog,
            ledger,
            events,
        }
    }

    fn spawn_event_loop(session: Arc<Session>, events: RelayEvents) -> JoinHandle {
        executor::spawn("broadcast-relay-events", async move {
            loop {
                let event = match session.receive_event().await {
                    Ok(event) => event,
                    Err(err) => {
                        tracing::warn!(?err, "MoQT event loop ended");
                        events.state.lock().await.disconnect();
                        break;
                    }
                };
                let Some(event) = events.handle(event).await else {
                    continue;
                };
                match event {
                    SessionEvent::PublishNamespace(handler) => {
                        if let Err(err) = handler.ok().await {
                            tracing::warn!(track_namespace = %handler.track_namespace, ?err, "failed to ack PUBLISH_NAMESPACE");
                        }
                    }
                    SessionEvent::PublishNamespaceDone(handler) => {
                        tracing::info!(track_namespace = %handler.track_namespace, "PUBLISH_NAMESPACE_DONE received");
                    }
                    SessionEvent::SubscribeNameSpace(handler) => {
                        if let Err(err) = handler.ok().await {
                            tracing::warn!(track_namespace_prefix = %handler.track_namespace_prefix, ?err, "failed to ack SUBSCRIBE_NAMESPACE");
                        }
                    }
                    SessionEvent::UnsubscribeNamespace(handler) => {
                        tracing::info!(track_namespace_prefix = %handler.track_namespace_prefix, "UNSUBSCRIBE_NAMESPACE received");
                    }
                    SessionEvent::Disconnected() | SessionEvent::ProtocolViolation() => break,
                    SessionEvent::Subscribe(handler) => {
                        let reason = format!(
                            "{}/{} is not published here",
                            handler.track_namespace, handler.track_name
                        );
                        if let Err(err) = handler
                            .error(RequestErrorCode::TrackDoesNotExist, reason)
                            .await
                        {
                            tracing::warn!(?err, "failed to reject SUBSCRIBE");
                        }
                    }
                    SessionEvent::Unsubscribe(handler) => {
                        tracing::warn!(
                            request_id = handler.subscribe_id(),
                            "UNSUBSCRIBE for unknown request"
                        );
                    }
                    SessionEvent::Publish(handler) => {
                        tracing::warn!(track_namespace = %handler.track_namespace, track_name = %handler.track_name, "unexpected PUBLISH received");
                    }
                    event => {
                        tracing::debug!(?event, "unhandled control message");
                    }
                }
            }
        })
    }

    pub(crate) async fn announce(&self, namespace: &[String]) -> Result<()> {
        let namespace_path = namespace.join("/");
        let _announcing = self.announcing.lock().await;
        let announce_needed = {
            let mut guard = self.state.lock().await;
            if guard.disconnected {
                bail!("MoQ publisher disconnected");
            }
            guard.catalogs.entry(namespace_path.clone()).or_default();
            !guard.announced_namespaces.contains(&namespace_path)
        };

        if announce_needed {
            self.session
                .publisher()
                .publish_namespace(namespace_path.clone())
                .await
                .with_context(|| format!("publish_namespace {}", namespace_path))?;
            let mut guard = self.state.lock().await;
            guard.announced_namespaces.insert(namespace_path.clone());
        }
        Ok(())
    }

    pub(crate) async fn send_object(
        &self,
        namespace: &[String],
        track_name: &str,
        object: OutgoingObject,
    ) -> Result<bool> {
        let key = self.origin_track(namespace, track_name).await?;
        let bytes = object.payload.len();
        match self.origin.write(&key.0, &key.1, object).await? {
            WriteOutcome::Sent(placement) => {
                if placement.starts_group {
                    self.ledger.open(&key.1, placement.location.group_id);
                }
                self.ledger.add_object(&key.1, bytes);
                Ok(true)
            }
            WriteOutcome::Stopped(placement) => {
                if placement.starts_group {
                    self.ledger.open(&key.1, placement.location.group_id);
                }
                self.ledger.finish(&key.1);
                Ok(false)
            }
            WriteOutcome::NotSent => Ok(false),
        }
    }

    pub(crate) async fn send_group(
        &self,
        namespace: &[String],
        track_name: &str,
        payload: Bytes,
    ) -> Result<bool> {
        let key = self.origin_track(namespace, track_name).await?;
        let bytes = payload.len();
        let outcome = self.origin.write_group(&key.0, &key.1, payload).await?;
        Ok(self.ledger.record_group(&key.1, &outcome, bytes))
    }

    /// The track's key, registered with the origin. Fails once disconnected.
    async fn origin_track(&self, namespace: &[String], track_name: &str) -> Result<TrackKey> {
        let key = (namespace.join("/"), track_name.to_string());
        if self.state.lock().await.disconnected {
            bail!("MoQ publisher disconnected");
        }
        ensure_origin_track(&self.origin, &key).await;
        Ok(key)
    }

    pub(crate) async fn accept_new_group_requests(
        &self,
        namespace: &[String],
        track_name: &str,
        requested: Arc<Notify>,
    ) -> Result<()> {
        let key = (namespace.join("/"), track_name.to_string());
        ensure_origin_track(&self.origin, &key).await;
        self.origin
            .accept_new_group_requests(&key.0, &key.1, requested)
            .await
    }

    pub(crate) async fn subscribed(
        &self,
        namespace: &[String],
        track_name: &str,
    ) -> watch::Receiver<bool> {
        self.origin
            .subscribed(&namespace.join("/"), track_name)
            .await
    }

    pub(crate) async fn publish_on_demand(
        &self,
        namespace: &[String],
        track_name: &str,
        demand_sender: mpsc::UnboundedSender<TrackDemand>,
    ) -> Result<()> {
        let key = (namespace.join("/"), track_name.to_string());
        ensure_origin_track(&self.origin, &key).await;
        self.origin
            .publish_on_demand(&key.0, &key.1, demand_sender)
            .await
    }

    /// Returns `handler` for a namespace no broadcast here publishes, for a
    /// track no broadcast here has published and for one that ends before
    /// `accept_subscribe` serves it.
    async fn serve_subscribe(
        origin: &Origin,
        state: &Mutex<RelayState>,
        handler: SubscribeHandler,
    ) -> Option<SubscribeHandler> {
        let namespace = handler.track_namespace.clone();
        let track_name = handler.track_name.clone();
        let (subscribable, published) = {
            let state = state.lock().await;
            (
                state.subscribable(&namespace, &track_name),
                state.published(&namespace, &track_name),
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
        ensure_origin_track(origin, &(namespace.clone(), track_name.clone())).await;
        match origin.accept_subscribe(handler).await {
            Ok(None) => {}
            Ok(Some(handler)) => return Some(handler),
            Err(err) => {
                tracing::warn!(track_namespace = %namespace, %track_name, ?err, "failed to accept SUBSCRIBE");
                return None;
            }
        }
        state
            .lock()
            .await
            .subscribed_sender(&namespace)
            .send_replace(true);
        None
    }

    /// Registers the tracks before the announce, after which the relay may
    /// forward a SUBSCRIBE for them at once.
    pub(crate) async fn declare_tracks(
        &self,
        namespace: &[String],
        track_names: &[String],
    ) -> Result<()> {
        self.state
            .lock()
            .await
            .declared_tracks
            .entry(namespace.join("/"))
            .or_default()
            .extend(track_names.iter().cloned());
        self.announce(namespace).await
    }

    pub(crate) async fn wait_for_subscriber(&self, namespace: &[String]) -> Result<()> {
        let mut subscribed = {
            let mut guard = self.state.lock().await;
            if guard.disconnected {
                bail!("MoQ publisher disconnected");
            }
            guard.subscribed_sender(&namespace.join("/")).subscribe()
        };
        subscribed
            .wait_for(|subscribed| *subscribed)
            .await
            .context("MoQ publisher disconnected")?;
        Ok(())
    }

    pub(crate) async fn update_catalog<T: PartialEq>(
        &self,
        namespace: &[String],
        track_name: &str,
        info: T,
        tracks: fn(&mut CatalogMetadata) -> &mut BTreeMap<String, T>,
    ) -> Result<()> {
        self.update_metadata(namespace, |metadata| {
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
        namespace: &[String],
        track: Track,
        publisher_priority: u8,
    ) -> Result<()> {
        let key = (namespace.join("/"), track.name.clone());
        ensure_origin_track(&self.origin, &key).await;
        self.origin
            .set_publisher_priority(&key.0, &key.1, publisher_priority)
            .await?;
        self.update_metadata(namespace, |metadata| metadata.offer_event_timeline(track))
            .await
    }

    /// Sends the catalog when `update` reports that it changed the metadata.
    pub(crate) async fn update_metadata(
        &self,
        namespace: &[String],
        update: impl FnOnce(&mut CatalogMetadata) -> bool,
    ) -> Result<()> {
        self.announce(namespace).await?;
        let namespace_path = namespace.join("/");
        {
            let mut guard = self.state.lock().await;
            if guard.disconnected {
                bail!("MoQ publisher disconnected");
            }
            if !update(guard.catalogs.entry(namespace_path.clone()).or_default()) {
                return Ok(());
            }
        }
        self.catalog.send(&namespace_path).await
    }

    pub(crate) async fn end_catalog(&self, namespace: &[String]) -> Result<()> {
        self.catalog.end(&namespace.join("/")).await
    }

    pub(crate) async fn remove_track(&self, namespace: &[String], track_name: &str) -> Result<()> {
        let namespace_path = namespace.join("/");
        let dropped = {
            let mut guard = self.state.lock().await;
            if guard.disconnected {
                bail!("MoQ publisher disconnected");
            }
            let Some(metadata) = guard.catalogs.get_mut(&namespace_path) else {
                return Ok(());
            };
            let before = catalog_track_names(&namespace_path, metadata)?;
            if !metadata.remove_track(track_name) {
                return Ok(());
            }
            let after = catalog_track_names(&namespace_path, metadata)?;
            before.difference(&after).cloned().collect::<Vec<_>>()
        };
        self.catalog.send(&namespace_path).await?;
        for name in dropped {
            self.origin.end_track(&namespace_path, &name).await?;
            self.ledger.finish(&name);
            tracing::info!(track_namespace = %namespace_path, track_name = %name, "track removed");
        }
        Ok(())
    }
}

impl RelayEvents {
    async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
        // Answered here instead of by `origin.handle`: a SUBSCRIBE is checked
        // against the catalog and raises the subscribed signal, and an
        // UNSUBSCRIBE finishes the track in the stream ledger.
        match event {
            SessionEvent::Subscribe(handler) => {
                ConnectedRelay::serve_subscribe(&self.origin, &self.state, handler)
                    .await
                    .map(SessionEvent::Subscribe)
            }
            SessionEvent::Unsubscribe(handler) => {
                let request_id = handler.subscribe_id();
                let Some((namespace, track_name)) = self.origin.release(&handler).await else {
                    return Some(SessionEvent::Unsubscribe(handler));
                };
                self.ledger.finish(&track_name);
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

/// The catalog is kept for as long as the publisher runs, because a viewer
/// that joins a subscription the relay already holds can only obtain it by
/// FETCH, however long ago it was published.
async fn ensure_origin_track(origin: &Origin, key: &TrackKey) {
    let retention = if key.1 == CATALOG_TRACK_NAME {
        Retention::NewestOnly
    } else {
        Retention::For(FETCH_CACHE_RETENTION)
    };
    origin
        .ensure_track(
            &key.0,
            &key.1,
            executor::system_time().as_micros() as u64,
            retention,
        )
        .await;
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use moqt::{
        AuthorizationToken, ClientConfig, NATIVE, Subscription,
        fetch::{Fetch, FetchOption},
        object::Location,
        publish::GroupBoundary,
    };
    use std::collections::BTreeSet;

    use msf::Catalog;
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use mediapack::{AudioConfig, VideoConfig, vp8::Vp8Config};

    use crate::broadcast::{AudioTrackInfo, Broadcast, VIDEO_TRACK_NAME, VideoTrackInfo};
    use crate::test_support::{FakeRelay, REFUSED_TOKEN, TEST_TIMEOUT, token};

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
        }
    }

    fn keyframe_object(group_id: u64) -> OutgoingObject {
        OutgoingObject::plain(GroupBoundary::At(group_id), Bytes::from_static(b"keyframe"))
    }

    fn delta_object() -> OutgoingObject {
        OutgoingObject::plain(GroupBoundary::Within, Bytes::from_static(b"delta"))
    }

    fn live_cam(connection: RelayConnection) -> Broadcast {
        Broadcast::new(connection, vec!["live".to_string(), "cam".to_string()])
    }

    async fn connected_broadcast(relay: &FakeRelay) -> (RelayConnection, Broadcast) {
        let connection = relay.connection();
        let broadcast = live_cam(connection.clone());
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        (connection, broadcast)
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
        let broadcast = live_cam(relay.connection());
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
            forward.insert(published.track_name, published.forward);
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
        let broadcast = live_cam(relay.connection());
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
        let broadcast = live_cam(relay_a.connection());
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
        let (_connection, _broadcast) = connected_broadcast(&relay_a).await;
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
        let (_connection, broadcast) = connected_broadcast(&relay_a).await;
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
        let broadcast = live_cam(relay.connection());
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
        let broadcast = live_cam(relay.connection());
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
        let (connection, broadcast) = connected_broadcast(&relay).await;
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
        let streams = connection.streams();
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
        let broadcast = Broadcast::new(relay_a.connection(), vec!["live".to_string()]);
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

    #[test]
    fn transport_stats_is_none_before_the_relay_session_exists() {
        // Arrange
        let connection = RelayConnection::new(None);

        // Act / Assert
        assert_eq!(connection.transport_stats(), None);
    }

    #[test]
    fn a_tick_refreshes_only_the_catalogs_not_sent_since_the_previous_tick() {
        // Arrange
        let mut state = RelayState::default();
        state
            .catalog_sent_since_tick
            .insert("live/changed".to_string(), true);
        state
            .catalog_sent_since_tick
            .insert("live/idle".to_string(), false);

        // Act
        let refreshed = state.take_catalogs_to_refresh();

        // Assert
        assert_eq!(refreshed, vec!["live/idle".to_string()]);
    }

    #[test]
    fn a_catalog_sent_since_one_tick_is_refreshed_at_the_next() {
        // Arrange
        let mut state = RelayState::default();
        state
            .catalog_sent_since_tick
            .insert("live/changed".to_string(), true);
        state.take_catalogs_to_refresh();

        // Act
        let refreshed = state.take_catalogs_to_refresh();

        // Assert
        assert_eq!(refreshed, vec!["live/changed".to_string()]);
    }

    #[test]
    fn the_catalog_is_subscribable_from_the_announce_on() {
        // Arrange
        let mut state = RelayState::default();
        state
            .catalogs
            .insert("live/test".to_string(), CatalogMetadata::default());

        // Act / Assert
        assert!(state.subscribable("live/test", CATALOG_TRACK_NAME));
        assert!(!state.subscribable("live/other", CATALOG_TRACK_NAME));
        assert!(!state.subscribable("live/test", "video"));
    }

    #[test]
    fn a_declared_track_is_subscribable_before_the_catalog_lists_it() {
        // Arrange
        let mut state = RelayState::default();
        state
            .declared_tracks
            .entry("onvif/client".to_string())
            .or_default()
            .insert("video/profile_1".to_string());

        // Act / Assert
        assert!(state.subscribable("onvif/client", "video/profile_1"));
        assert!(!state.subscribable("onvif/client", "video/profile_2"));
    }

    #[tokio::test]
    async fn a_wait_for_a_subscriber_ends_on_subscribe_or_disconnect() {
        // Arrange
        let mut state = RelayState::default();
        let mut subscribed = state.subscribed_sender("live/test").subscribe();
        let mut abandoned = state.subscribed_sender("live/other").subscribe();

        // Act
        state.subscribed_sender("live/test").send_replace(true);
        state.disconnect();

        // Assert
        assert!(subscribed.wait_for(|subscribed| *subscribed).await.is_ok());
        assert!(
            tokio::time::timeout(TEST_TIMEOUT, abandoned.wait_for(|subscribed| *subscribed))
                .await
                .is_ok_and(|waited| waited.is_err())
        );
    }

    /// A broadcast on a session whose owner reads the events: every SUBSCRIBE
    /// the connection returns is sent to `returned` as `namespace/track` and
    /// rejected.
    struct OwnedSessionBroadcast {
        session: Arc<Session>,
        connection: RelayConnection,
        broadcast: Broadcast,
        returned: mpsc::UnboundedReceiver<String>,
        owner_loop: tokio::task::JoinHandle<()>,
    }

    async fn owned_session_broadcast(relay: &FakeRelay) -> OwnedSessionBroadcast {
        let endpoint = Endpoint::<NATIVE>::create_client(&ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            ..ClientConfig::default()
        })
        .unwrap();
        let session = Arc::new(endpoint.connect(&relay.url).await.unwrap().await.unwrap());
        let connection = RelayConnection::with_session(session.clone(), Origin::default());
        let (returned_sender, returned) = mpsc::unbounded_channel();
        let owner_loop = tokio::spawn({
            let session = session.clone();
            let connection = connection.clone();
            async move {
                while let Ok(event) = session.receive_event().await {
                    if let Some(SessionEvent::Subscribe(handler)) = connection.handle(event).await {
                        let _ = returned_sender.send(format!(
                            "{}/{}",
                            handler.track_namespace, handler.track_name
                        ));
                        let _ = handler
                            .error(RequestErrorCode::TrackDoesNotExist, String::new())
                            .await;
                    }
                }
            }
        });
        let broadcast = Broadcast::new(
            connection.clone(),
            vec!["live".to_string(), "cam".to_string()],
        );
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        OwnedSessionBroadcast {
            session,
            connection,
            broadcast,
            returned,
            owner_loop,
        }
    }

    async fn relay_subscribe(relay_session: &Session, namespace: &str, track: &str) -> bool {
        let mut subscriber = relay_session.subscriber();
        matches!(
            tokio::time::timeout(
                TEST_TIMEOUT,
                subscriber.subscribe(
                    namespace.to_string(),
                    track.to_string(),
                    moqt::subscribe::SubscribeOption::default(),
                ),
            )
            .await,
            Ok(Ok(_))
        )
    }

    #[tokio::test]
    async fn a_broadcast_publishes_on_a_session_its_owner_reads_and_close_leaves_it_open() {
        // Arrange
        let mut relay = FakeRelay::spawn("shared-session");
        let mut owned = owned_session_broadcast(&relay).await;

        // Act: the relay holds the catalog by PUBLISH, so it subscribes to the
        // CMAF track, which waits for a SUBSCRIBE (draft-18 §5.1)
        let catalogs = relay.received_catalogs().await;
        let relay_session = relay.session().await;
        let subscribed = relay_subscribe(&relay_session, "live/cam", "video_cmaf").await;
        relay_subscribe(&relay_session, "other/ns", "track").await;
        let returned = owned.returned.try_recv();
        owned.connection.close().await;
        let still_open =
            tokio::time::timeout(Duration::from_millis(300), owned.session.closed()).await;

        // Assert
        assert_eq!(
            relay.received_requests()[..2],
            [
                "PUBLISH_NAMESPACE live/cam".to_string(),
                format!("PUBLISH live/cam/{VIDEO_TRACK_NAME}"),
            ]
        );
        assert!(!catalogs.is_empty(), "the catalog must arrive");
        assert!(subscribed, "the SUBSCRIBE must be answered through handle");
        assert_eq!(
            returned.ok().as_deref(),
            Some("other/ns/track"),
            "a SUBSCRIBE in a namespace no broadcast publishes goes back to the owner"
        );
        assert!(
            still_open.is_err(),
            "close must leave the owner's session open"
        );
        owned.owner_loop.abort();
    }

    #[tokio::test]
    async fn a_subscribe_for_a_track_the_broadcast_never_listed_goes_back_to_the_owner() {
        // Arrange
        let mut relay = FakeRelay::spawn("unlisted-track");
        let mut owned = owned_session_broadcast(&relay).await;
        relay.received_catalogs().await;

        let relay_session = relay.session().await;

        // Act
        relay_subscribe(&relay_session, "live/cam", "prompt").await;

        // Assert
        assert_eq!(
            owned.returned.try_recv().ok().as_deref(),
            Some("live/cam/prompt")
        );
        owned.owner_loop.abort();
    }

    #[tokio::test]
    async fn a_connection_added_to_a_client_session_takes_its_broadcast_s_subscribe_before_the_origin()
     {
        // Arrange
        let mut relay = FakeRelay::spawn("client-session");
        let session = client::Session::connect(
            &relay.url,
            &ClientConfig {
                certificate_verification: CertificateVerification::Disabled,
                ..ClientConfig::default()
            },
        )
        .await
        .unwrap();
        let connection = RelayConnection::with_client_session(&session);
        session.add_handler(Arc::new(connection.clone()));
        let broadcast = live_cam(connection);
        broadcast
            .update_video_catalog(VIDEO_TRACK_NAME, video_track_info())
            .await
            .unwrap();
        session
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

        // Assert: only the connection raises the broadcast's subscriber signal;
        // the session's own track is answered by the Origin
        assert!(cmaf_subscribed);
        assert!(
            tokio::time::timeout(TEST_TIMEOUT, broadcast.wait_for_subscriber())
                .await
                .is_ok_and(|waited| waited.is_ok())
        );
        assert!(prompt_subscribed);
    }

    #[tokio::test]
    async fn a_subscribe_for_a_removed_track_is_rejected_without_reaching_the_owner() {
        // Arrange
        let mut relay = FakeRelay::spawn("removed-track");
        let mut owned = owned_session_broadcast(&relay).await;
        relay.received_catalogs().await;
        owned
            .broadcast
            .remove_track(VIDEO_TRACK_NAME)
            .await
            .unwrap();

        let relay_session = relay.session().await;

        // Act
        let subscribed = relay_subscribe(&relay_session, "live/cam", VIDEO_TRACK_NAME).await;

        // Assert
        assert!(!subscribed);
        assert!(owned.returned.try_recv().is_err());
        owned.owner_loop.abort();
    }

    #[tokio::test]
    async fn a_relay_that_unsubscribed_from_a_published_track_gets_it_by_subscribe() {
        // Arrange: the relay no longer takes `video` from its PUBLISH, so it
        // forwards a viewer's SUBSCRIBE for it
        let mut relay = FakeRelay::spawn("resubscribe-published");
        let (_connection, broadcast) = connected_broadcast(&relay).await;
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
        let (_connection, broadcast) = connected_broadcast(&relay).await;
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
    async fn end_catalog_ends_the_catalog_track_and_stops_resending_it() {
        // Arrange
        let mut relay = FakeRelay::spawn("end-catalog");
        let (connection, broadcast) = connected_broadcast(&relay).await;
        relay.received_catalogs().await;
        let connected = connection.connected().await.unwrap().unwrap();

        // Act: end the catalog, then take what a refresh tick and a GOAWAY move would resend,
        // and send the namespace as a refresh that took it before the end
        broadcast.end_catalog().await.unwrap();
        relay
            .wait_for_request(&format!("PUBLISH_DONE live/cam/{CATALOG_TRACK_NAME}"))
            .await;
        let (to_refresh, to_resend_on_move) = {
            let mut state = connected.state.lock().await;
            (state.take_catalogs_to_refresh(), state.sent_catalogs())
        };
        connected.catalog.send("live/cam").await.unwrap();
        let after_end = relay.received_requests();

        // Assert: a send that took the namespace before the end publishes nothing again
        assert!(to_refresh.is_empty(), "{to_refresh:?}");
        assert!(to_resend_on_move.is_empty(), "{to_resend_on_move:?}");
        assert!(
            !after_end
                .iter()
                .any(|request| request.starts_with("PUBLISH ")),
            "{after_end:?}"
        );
    }

    #[tokio::test]
    async fn removing_the_default_audio_ends_it_without_a_placeholder_while_video_stays() {
        // Arrange
        let mut relay = FakeRelay::spawn("remove-default-audio");
        let (_connection, broadcast) = connected_broadcast(&relay).await;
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
        let broadcast = live_cam(relay.connection());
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
        let (_connection, broadcast) = connected_broadcast(&relay_a).await;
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
        let (_connection, broadcast) = connected_broadcast(&relay_a).await;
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
                    "live/cam".to_string(),
                    track.to_string(),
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
        let (_connection, broadcast) = connected_broadcast(&relay).await;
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
    async fn the_relay_session_carries_the_target_s_authorization_token() {
        // Arrange
        let mut relay = FakeRelay::spawn("authorization-token");
        let broadcast = live_cam(RelayConnection::new(Some(MoqtTarget {
            url: relay.url.clone(),
            auth_token: Some("secret".to_string()),
            verify_certificate: false,
        })));

        // Act
        broadcast.announce().await.unwrap();
        let tokens = tokio::time::timeout(TEST_TIMEOUT, &mut relay.authorization_tokens)
            .await
            .expect("the publisher must connect")
            .unwrap();

        // Assert
        assert!(
            tokens.iter().any(|token| matches!(
                token,
                AuthorizationToken::UseValue { token_value, .. }
                    if token_value.as_ref() == b"secret"
            )),
            "{tokens:?}"
        );
    }

    fn connection_with_token(relay: &FakeRelay, token: &str) -> RelayConnection {
        RelayConnection::new(Some(MoqtTarget {
            url: relay.url.clone(),
            auth_token: Some(token.to_string()),
            verify_certificate: false,
        }))
    }

    #[tokio::test]
    async fn a_refreshed_token_is_sent_to_the_relay_on_the_open_session() {
        // Arrange
        let mut relay = FakeRelay::spawn("refresh-open-session");
        let connection = connection_with_token(&relay, "secret");
        live_cam(connection.clone()).announce().await.unwrap();

        // Act
        connection
            .refresh_auth_token(token("renewed"))
            .await
            .unwrap();

        // Assert
        relay
            .wait_for_request("TRACK_STATUS app/update_auth_token renewed")
            .await;
    }

    #[tokio::test]
    async fn a_token_refreshed_before_the_session_opens_is_the_one_client_setup_carries() {
        // Arrange
        let mut relay = FakeRelay::spawn("refresh-before-connect");
        let connection = connection_with_token(&relay, "secret");

        // Act
        connection
            .refresh_auth_token(token("renewed"))
            .await
            .unwrap();
        live_cam(connection).announce().await.unwrap();
        let tokens = tokio::time::timeout(TEST_TIMEOUT, &mut relay.authorization_tokens)
            .await
            .expect("the publisher must connect")
            .unwrap();

        // Assert
        let renewed = token("renewed");
        assert!(
            tokens.iter().any(|sent| matches!(
                sent,
                AuthorizationToken::UseValue { token_value, .. }
                    if token_value.as_ref() == renewed.as_bytes()
            )),
            "{tokens:?}"
        );
    }

    #[tokio::test]
    async fn a_token_the_relay_refuses_fails_and_leaves_the_previous_one_in_force() {
        // Arrange
        let relay = FakeRelay::spawn("refresh-refused");
        let connection = connection_with_token(&relay, "secret");
        live_cam(connection.clone()).announce().await.unwrap();

        // Act
        let refreshed = connection.refresh_auth_token(token(REFUSED_TOKEN)).await;

        // Assert
        assert!(refreshed.is_err());
        assert_eq!(
            *connection.auth_token.as_ref().unwrap().lock().await,
            "secret"
        );
    }

    #[tokio::test]
    async fn refreshing_fails_for_a_token_without_an_app_id() {
        // Arrange
        let relay = FakeRelay::spawn("refresh-without-app-id");
        let connection = connection_with_token(&relay, "secret");
        let without_app_id = format!("e30.{}.signature", URL_SAFE_NO_PAD.encode("{}"));

        // Act / Assert
        assert!(
            connection
                .refresh_auth_token("opaque".to_string())
                .await
                .is_err()
        );
        assert!(connection.refresh_auth_token(without_app_id).await.is_err());
        assert_eq!(
            *connection.auth_token.as_ref().unwrap().lock().await,
            "secret"
        );
    }

    #[tokio::test]
    async fn refreshing_fails_on_a_connection_that_was_given_no_token() {
        // Arrange
        let relay = FakeRelay::spawn("refresh-without-token");
        let connection = relay.connection();

        // Act
        let refreshed = connection.refresh_auth_token(token("renewed")).await;

        // Assert
        assert!(refreshed.is_err());
    }

    #[tokio::test]
    async fn streams_lists_the_groups_sent_to_the_relay() {
        // Arrange
        let relay = FakeRelay::spawn("streams");
        let (connection, broadcast) = connected_broadcast(&relay).await;

        // Act
        broadcast
            .send_object(VIDEO_TRACK_NAME, keyframe_object(1))
            .await
            .unwrap();

        // Assert
        assert!(
            connection
                .streams()
                .iter()
                .any(|record| record.track_name == VIDEO_TRACK_NAME && record.group_id == 1)
        );
    }

    #[tokio::test]
    async fn close_ends_the_session_the_connection_opened() {
        // Arrange
        let mut relay = FakeRelay::spawn("close-owned");
        let (connection, _broadcast) = connected_broadcast(&relay).await;
        let relay_session = relay.session().await;

        // Act
        connection.close().await;

        // Assert
        assert!(
            tokio::time::timeout(TEST_TIMEOUT, relay_session.closed())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_declared_track_takes_a_subscribe_before_any_catalog() {
        // Arrange
        let mut relay = FakeRelay::spawn("declared-track");
        let broadcast = live_cam(relay.connection());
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
        let (_connection, broadcast) = connected_broadcast(&relay).await;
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
    async fn transport_stats_is_some_once_the_relay_session_exists() {
        // Arrange
        let relay = FakeRelay::spawn("transport-stats");

        // Act
        let (connection, _broadcast) = connected_broadcast(&relay).await;

        // Assert
        assert!(connection.transport_stats().is_some());
    }

    #[tokio::test]
    async fn a_new_group_request_for_an_encoded_video_reaches_its_source() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("new-group-request");
        let broadcast = live_cam(relay.connection());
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
}
