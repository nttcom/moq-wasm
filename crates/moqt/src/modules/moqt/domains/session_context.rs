use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::watch;

use crate::modules::extensions::mutex::lock_ignoring_poison;
#[cfg(test)]
use crate::modules::test_support::namespace_steps::{NamespaceStep, NamespaceSteps};
#[cfg(test)]
use crate::modules::test_support::namespace_withdraw_steps::NamespaceWithdrawSteps;
#[cfg(test)]
use crate::modules::test_support::pending_fetch_steps::PendingFetchSteps;
#[cfg(test)]
use crate::modules::test_support::retire_steps::RetireSteps;
#[cfg(test)]
use crate::modules::test_support::subscription_steps::SubscriptionSteps;
#[cfg(test)]
use crate::modules::test_support::track_reader_steps::TrackReaderSteps;
#[cfg(test)]
use crate::modules::test_support::update_steps::UpdateSteps;
use crate::{
    TrackName, TrackNamespace,
    modules::{
        executor,
        moqt::{
            control_plane::{
                constants::TerminationErrorCode,
                control_messages::messages::{
                    publish_namespace_done::PublishNamespaceDone, publish_ok::PublishOk,
                    unsubscribe::Unsubscribe,
                },
                namespace_interest::NamespaceInterest,
            },
            data_plane::{
                object_ledger::{self, LedgerBudget, ObjectLedger},
                stream::fetch_data_receiver::FetchDataReceiver,
            },
            domains::{
                connection::{
                    Connection, LogicalRequestId, LogicalTrackAlias, PeerNamespaces, ServedRequest,
                    SinkReceiver, WireRequestId, WireTrackAlias,
                },
                request_failure::RequestFailure,
                session_events::SessionEventSender,
                subscription::{PublisherInitiatedSubscription, Subscription},
            },
            runtime::dispatch::incoming_object::{IncomingObjectReceiver, incoming_object_channel},
            version::{Notification, Version},
        },
        transport::transport_stats::TransferredBytes,
    },
    object::ContentExists,
    publish::{PublishDoneCode, PublishOption},
    subscribe::SubscribeOption,
};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) struct SessionContext {
    /// Never reused within the process.
    pub(crate) id: u64,
    connections: std::sync::Mutex<Connections>,
    pub(crate) event_sender: SessionEventSender,
    pub(crate) receiver_map: tokio::sync::Mutex<HashMap<LogicalTrackAlias, DataChannel>>,
    pub(crate) fetch_receiver_map: std::sync::Mutex<HashMap<LogicalRequestId, FetchChannel>>,
    ledgers: std::sync::Mutex<HashMap<(TrackNamespace, TrackName), Weak<ObjectLedger>>>,
    ledger_budget: Arc<LedgerBudget>,
    pub(crate) carried: Option<tokio::sync::RwLock<std::sync::Mutex<CarriedRequests>>>,
    /// Held, after `carried`'s read lock, from changing namespace records
    /// through writing the SUBSCRIBE_NAMESPACE or UNSUBSCRIBE_NAMESPACE that
    /// follows. Never held while awaiting a response or a migration; a
    /// subscribe holds it while opening and writing its request, so a
    /// withdrawal decided from the records never ends a subscription sent
    /// after its decision.
    pub(crate) namespace_writes: tokio::sync::Mutex<()>,
    /// Held by `announce` until the record of a send that failed is discarded:
    /// the Request ID it left unused could otherwise be another announce's
    /// record by then.
    pub(crate) announcing: tokio::sync::Mutex<()>,
    /// The record of every connection, so `publish_namespace_cancel` reaches a
    /// held one too.
    peer_namespaces: std::sync::Mutex<Vec<Weak<PeerNamespaces>>>,
    published_namespaces: std::sync::Mutex<BTreeMap<LogicalRequestId, TrackNamespace>>,
    publish_subscriptions: std::sync::Mutex<PublishSubscriptions>,
    served_changed: watch::Sender<()>,
    moves: watch::Sender<bool>,
    #[cfg(test)]
    pub(crate) subscription_steps: SubscriptionSteps,
    #[cfg(test)]
    pub(crate) namespace_steps: NamespaceSteps,
    #[cfg(test)]
    pub(crate) retire_steps: RetireSteps,
    #[cfg(test)]
    pub(crate) namespace_withdraw_steps: NamespaceWithdrawSteps,
    #[cfg(test)]
    pub(crate) track_reader_steps: TrackReaderSteps,
    #[cfg(test)]
    pub(crate) pending_fetch_steps: PendingFetchSteps,
    #[cfg(test)]
    pub(crate) update_steps: UpdateSteps,
}

pub(crate) struct DataChannel {
    pub(crate) receiver: IncomingObjectReceiver,
    pub(crate) version: Version,
}

pub(crate) struct FetchChannel {
    pub(crate) receiver: tokio::sync::mpsc::UnboundedReceiver<FetchDataReceiver>,
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) track_name: TrackName,
}

pub(crate) struct PublishSubscription {
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) track_name: TrackName,
    pub(crate) option: PublishOption,
    /// The track's Largest Object, when its publisher keeps it current.
    pub(crate) largest: Option<watch::Receiver<ContentExists>>,
    /// The connections that take the PUBLISH.
    pub(crate) targets: watch::Sender<Vec<PublishSubscriptionTarget>>,
}

impl PublishSubscription {
    /// Returns whether another connection still takes the PUBLISH. Otherwise
    /// the caller removes it, and its followers never see an empty list, which
    /// would tell them to drop what the application's release still needs.
    fn leave(&self, connection: &Connection) -> bool {
        let mut targets = self.targets.borrow().clone();
        let taking = targets.len();
        targets.retain(|target| {
            target
                .connection
                .upgrade()
                .is_some_and(|target| !std::ptr::eq(&*target, connection))
        });
        if targets.is_empty() {
            return false;
        }
        if targets.len() != taking {
            self.targets.send_replace(targets);
        }
        true
    }
}

#[derive(Clone)]
pub(crate) struct PublishSubscriptionTarget {
    pub(crate) connection: Weak<Connection>,
    pub(crate) track_alias: WireTrackAlias,
    /// The PUBLISH_OK this connection accepted the PUBLISH with, carrying its
    /// wire Request ID.
    pub(crate) publish_ok: PublishOk,
    /// What the PUBLISH to this connection reported.
    pub(crate) content_exists: ContentExists,
}

impl PublishSubscriptionTarget {
    /// `published`, as this connection accepted it.
    pub(crate) fn subscription(&self, published: &Subscription) -> Subscription {
        Subscription::PublisherInitiated(
            PublisherInitiatedSubscription::new(
                published.track_namespace().clone(),
                published.track_name().clone(),
                self.track_alias.get(),
                PublishOk {
                    request_id: published.request_id(),
                    ..self.publish_ok.clone()
                },
                published.track_properties().clone(),
            )
            .with_content_exists(self.content_exists),
        )
    }

    pub(crate) fn request_id(&self) -> WireRequestId {
        WireRequestId::new(self.publish_ok.request_id)
    }
}

#[derive(Clone)]
pub(crate) struct PublishDoneInfo {
    pub(crate) code: PublishDoneCode,
    pub(crate) error_reason: String,
}

impl PublishDoneInfo {
    pub(crate) fn track_ended() -> Self {
        Self {
            code: PublishDoneCode::TrackEnded,
            error_reason: "track ended".to_string(),
        }
    }
}

#[derive(Default)]
struct PublishSubscriptions {
    active: HashMap<LogicalRequestId, PublishSubscription>,
    /// PUBLISHes sent and not yet recorded, which the peer's UNSUBSCRIBE
    /// takes out so that `publish` does not record them. Each has a token:
    /// a send that failed leaves its Request ID to the next PUBLISH before
    /// it is dropped here.
    unanswered: HashMap<LogicalRequestId, u64>,
    last_token: u64,
    /// Publications that ended while a migration attempt was pending; its
    /// PUBLISH replay consults this when the track is already gone.
    ended: HashMap<LogicalRequestId, PublishDoneInfo>,
}

impl PublishSubscriptions {
    /// Takes out the note of the PUBLISH `token`, and says whether it was there.
    fn take_unanswered(&mut self, request_id: LogicalRequestId, token: u64) -> bool {
        let noted = self.unanswered.get(&request_id) == Some(&token);
        if noted {
            self.unanswered.remove(&request_id);
        }
        noted
    }
}

struct Connections {
    current: Arc<Connection>,
    previous: Option<Arc<Connection>>,
    /// The connection a migration attempt is preparing; `connection_of`
    /// resolves requests received on it, outbound routing ignores it.
    migrating: Option<Arc<Connection>>,
    retired: TransferredBytes,
}

impl Connections {
    fn all(&self) -> impl Iterator<Item = &Arc<Connection>> {
        std::iter::once(&self.current)
            .chain(self.previous.iter())
            .chain(self.migrating.iter())
    }

    fn is_migrating(&self, connection: &Connection) -> bool {
        self.migrating
            .as_ref()
            .is_some_and(|migrating| std::ptr::eq(&**migrating, connection))
    }

    fn retire(&mut self, connection: &Connection) {
        self.retired = self.retired.add(connection.transport.stats());
    }
}

#[derive(Default)]
pub(crate) struct CarriedRequests {
    pub(crate) namespaces: BTreeMap<LogicalRequestId, (TrackNamespace, NamespaceInterest)>,
    published_namespaces: BTreeMap<LogicalRequestId, TrackNamespace>,
    pub(crate) subscriptions: HashMap<LogicalRequestId, CarriedSubscription>,
}

pub(crate) struct CarriedGuard<'a>(
    tokio::sync::RwLockReadGuard<'a, std::sync::Mutex<CarriedRequests>>,
);

impl CarriedRequests {
    pub(crate) fn published_namespaces(&self) -> &BTreeMap<LogicalRequestId, TrackNamespace> {
        &self.published_namespaces
    }
}

impl CarriedGuard<'_> {
    pub(crate) fn update<T>(&self, update: impl FnOnce(&mut CarriedRequests) -> T) -> T {
        update(&mut self.0.lock().expect("carried requests poisoned"))
    }
}

pub(crate) struct PublishedNamespaceRecord {
    session: Arc<SessionContext>,
    request_id: LogicalRequestId,
    settled: bool,
}

impl PublishedNamespaceRecord {
    pub(crate) fn insert(
        session: &Arc<SessionContext>,
        carried: Option<&CarriedGuard>,
        request_id: LogicalRequestId,
        namespace: TrackNamespace,
    ) -> Self {
        lock_ignoring_poison(&session.published_namespaces).insert(request_id, namespace.clone());
        if let Some(carried) = carried {
            carried.update(|carried| carried.published_namespaces.insert(request_id, namespace));
        }
        Self {
            session: session.clone(),
            request_id,
            settled: false,
        }
    }

    pub(crate) fn keep(mut self) {
        self.settled = true;
    }

    /// Removes the record of a PUBLISH_NAMESPACE that was not sent, under
    /// the `carried` lock it was recorded with, so that no move sends it.
    pub(crate) fn discard(mut self, carried: Option<&CarriedGuard>) {
        self.settled = true;
        lock_ignoring_poison(&self.session.published_namespaces).remove(&self.request_id);
        if let Some(carried) = carried {
            carried.update(|carried| carried.published_namespaces.remove(&self.request_id));
        }
    }

    pub(crate) async fn forget(mut self) {
        self.settled = true;
        lock_ignoring_poison(&self.session.published_namespaces).remove(&self.request_id);
        let request_id = self.request_id;
        self.session
            .forget_carried_namespaces(None, |id, _| *id == request_id)
            .await;
    }
}

impl Drop for PublishedNamespaceRecord {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        lock_ignoring_poison(&self.session.published_namespaces).remove(&self.request_id);
        let session = self.session.clone();
        let request_id = self.request_id;
        executor::try_spawn("forget a dropped PUBLISH_NAMESPACE", async move {
            session
                .forget_carried_namespaces(None, |id, _| *id == request_id)
                .await;
        });
    }
}

/// A PUBLISH between its send and its record. Dropping it forgets it.
pub(crate) struct UnansweredPublish {
    session: Arc<SessionContext>,
    request_id: LogicalRequestId,
    token: u64,
}

impl UnansweredPublish {
    /// Records the answered PUBLISH, unless the peer has unsubscribed it
    /// meanwhile.
    pub(crate) fn record(self, publish_subscription: PublishSubscription) {
        let mut publish_subscriptions = self.session.publish_subscriptions();
        if publish_subscriptions.take_unanswered(self.request_id, self.token) {
            publish_subscriptions
                .active
                .insert(self.request_id, publish_subscription);
        }
    }
}

impl Drop for UnansweredPublish {
    fn drop(&mut self) {
        self.session
            .publish_subscriptions()
            .take_unanswered(self.request_id, self.token);
    }
}

pub(crate) struct CarriedSubscription {
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) track_name: TrackName,
    pub(crate) option: SubscribeOption,
}

#[must_use = "dropping this removes the pending fetch; bind it for the lifetime of the request"]
pub(crate) struct PendingFetch {
    session: Arc<SessionContext>,
    connection: Arc<Connection>,
    request_id: WireRequestId,
    kept: bool,
}

impl PendingFetch {
    pub(crate) fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for PendingFetch {
    fn drop(&mut self) {
        if !self.kept {
            self.session
                .remove_pending_fetch(&self.connection, self.request_id);
        }
    }
}

impl SessionContext {
    // On wasm32 the browser transport is !Send, but the context is shared with
    // the native build, where the tasks run on a multi-threaded executor.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn new(
        connection: Connection,
        event_sender: SessionEventSender,
        follows_go_away: bool,
    ) -> Self {
        let first_peer_namespaces = Arc::downgrade(&connection.peer_namespaces);
        Self {
            id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            connections: std::sync::Mutex::new(Connections {
                current: connection.shared(),
                previous: None,
                migrating: None,
                retired: TransferredBytes::default(),
            }),
            event_sender,
            receiver_map: tokio::sync::Mutex::new(HashMap::new()),
            fetch_receiver_map: std::sync::Mutex::new(HashMap::new()),
            ledgers: std::sync::Mutex::default(),
            ledger_budget: Arc::new(LedgerBudget::new(object_ledger::MAX_ENTRIES)),
            carried: follows_go_away.then(tokio::sync::RwLock::default),
            namespace_writes: tokio::sync::Mutex::new(()),
            announcing: tokio::sync::Mutex::new(()),
            peer_namespaces: std::sync::Mutex::new(vec![first_peer_namespaces]),
            published_namespaces: std::sync::Mutex::default(),
            publish_subscriptions: std::sync::Mutex::default(),
            served_changed: watch::channel(()).0,
            moves: watch::channel(false).0,
            #[cfg(test)]
            subscription_steps: SubscriptionSteps::default(),
            #[cfg(test)]
            namespace_steps: NamespaceSteps::default(),
            #[cfg(test)]
            retire_steps: RetireSteps::default(),
            #[cfg(test)]
            namespace_withdraw_steps: NamespaceWithdrawSteps::default(),
            #[cfg(test)]
            track_reader_steps: TrackReaderSteps::default(),
            #[cfg(test)]
            pending_fetch_steps: PendingFetchSteps::default(),
            #[cfg(test)]
            update_steps: UpdateSteps::default(),
        }
    }

    /// The objects the ledgers of this session's tracks record between them
    /// (`transport::max_ledger_objects`).
    pub(crate) fn with_max_ledger_objects(mut self, max_objects: usize) -> Self {
        self.ledger_budget = Arc::new(LedgerBudget::new(max_objects));
        self
    }

    pub(crate) fn object_ledger(
        &self,
        track_namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> Arc<ObjectLedger> {
        let mut ledgers = lock_ignoring_poison(&self.ledgers);
        let key = (track_namespace.clone(), track_name.clone());
        if let Some(ledger) = ledgers.get(&key).and_then(Weak::upgrade) {
            return ledger;
        }
        ledgers.retain(|_, ledger| ledger.strong_count() > 0);
        let ledger = Arc::new(ObjectLedger::sharing(self.ledger_budget.clone()));
        ledgers.insert(key, Arc::downgrade(&ledger));
        ledger
    }

    #[cfg(test)]
    pub(crate) fn published_namespaces(&self) -> BTreeMap<LogicalRequestId, TrackNamespace> {
        lock_ignoring_poison(&self.published_namespaces).clone()
    }

    #[cfg(test)]
    pub(crate) fn carried_published_namespaces(&self) -> Vec<TrackNamespace> {
        let Some(carried) = &self.carried else {
            return Vec::new();
        };
        carried
            .try_read()
            .expect("carried requests are not being written")
            .lock()
            .unwrap()
            .published_namespaces()
            .values()
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn holds_ledger(
        &self,
        track_namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> bool {
        self.ledgers
            .lock()
            .unwrap()
            .get(&(track_namespace.clone(), track_name.clone()))
            .is_some_and(|ledger| ledger.strong_count() > 0)
    }

    pub(crate) fn follows_go_away(&self) -> bool {
        self.carried.is_some()
    }

    pub(crate) fn publishes_namespace(&self, namespace: &TrackNamespace) -> bool {
        lock_ignoring_poison(&self.published_namespaces)
            .values()
            .any(|published| published == namespace)
    }

    pub(crate) async fn withdraw_published_namespace(&self, namespace: &TrackNamespace) {
        lock_ignoring_poison(&self.published_namespaces)
            .retain(|_, published| published != namespace);
        #[cfg(test)]
        self.namespace_steps.before(NamespaceStep::DoneFinish).await;
        if let Some(carried) = self.read_carried().await {
            carried.update(|carried| {
                carried
                    .published_namespaces
                    .retain(|_, carried| carried != namespace)
            });
        }
    }

    /// Forgets the one PUBLISH_NAMESPACE whose request stream ended; others
    /// of the same namespace stay.
    pub(crate) fn forget_ended_namespace_request(
        self: &Arc<Self>,
        from: u64,
        request_id: LogicalRequestId,
    ) {
        lock_ignoring_poison(&self.published_namespaces).remove(&request_id);
        let session = self.clone();
        executor::try_spawn("forget an ended PUBLISH_NAMESPACE", async move {
            session
                .forget_carried_namespaces(Some(from), |id, _| *id == request_id)
                .await;
        });
    }

    /// PUBLISH_NAMESPACE_CANCEL names a namespace, so every request of it ends.
    pub(crate) fn forget_cancelled_namespace(
        self: &Arc<Self>,
        from: u64,
        namespace: TrackNamespace,
    ) {
        lock_ignoring_poison(&self.published_namespaces)
            .retain(|_, published| *published != namespace);
        let session = self.clone();
        executor::try_spawn("forget a cancelled PUBLISH_NAMESPACE", async move {
            session
                .forget_carried_namespaces(Some(from), |_, carried| *carried == namespace)
                .await;
        });
    }

    async fn forget_carried_namespaces(
        &self,
        from: Option<u64>,
        mut forgotten: impl FnMut(&LogicalRequestId, &TrackNamespace) -> bool,
    ) {
        #[cfg(test)]
        self.namespace_steps
            .before(NamespaceStep::ForgetCarried(from))
            .await;
        let Some(carried) = self.read_carried().await else {
            return;
        };
        let removed: Vec<(LogicalRequestId, TrackNamespace)> = carried.update(|carried| {
            carried
                .published_namespaces
                .extract_if(.., |request_id, namespace| forgotten(request_id, namespace))
                .collect()
        });
        for (request_id, namespace) in removed {
            let still_published = self.publishes_namespace(&namespace);
            // `None` once the connection it was sent on is gone: every live
            // connection is newer.
            let sent_on = self
                .connection_of(request_id)
                .map(|(connection, _)| connection.generation);
            let from = from.or(sent_on);
            for connection in self.live_connections() {
                if sent_on.is_some_and(|sent_on| connection.generation < sent_on)
                    || Some(connection.generation) == from
                {
                    continue;
                }
                // PUBLISH_NAMESPACE_DONE would withdraw the other requests of
                // the namespace too, so only this one is cancelled (draft-18
                // §6.2). Draft-14 cannot withdraw a single request.
                let withdrawal = if !still_published {
                    Notification::PublishNamespaceDone(PublishNamespaceDone::new(namespace.clone()))
                } else if connection.control.version() == Version::Draft18
                    && let Some(request_id) = connection.wire_request_id(request_id)
                {
                    Notification::Unsubscribe(Unsubscribe {
                        request_id: request_id.get(),
                    })
                } else {
                    continue;
                };
                if let Err(error) = connection.control.notify_end(withdrawal).await {
                    tracing::warn!(
                        %error,
                        track_namespace = %namespace,
                        "a forgotten PUBLISH_NAMESPACE not withdrawn"
                    );
                }
            }
        }
        drop(carried);
    }

    pub(crate) async fn read_carried(&self) -> Option<CarriedGuard<'_>> {
        Some(CarriedGuard(self.carried.as_ref()?.read().await))
    }

    /// The live connection the request `logical_id` was first sent or
    /// received on, with its wire id there: the current or previous one, or
    /// the connection an unfinished migration is preparing.
    pub(crate) fn connection_of(
        &self,
        logical_id: LogicalRequestId,
    ) -> Option<(Arc<Connection>, WireRequestId)> {
        let connections = lock_ignoring_poison(&self.connections);
        connections.all().find_map(|connection| {
            let wire_id = connection.issued_request_id(logical_id)?;
            Some((connection.clone(), wire_id))
        })
    }

    /// Makes `connection` the target of requests received while a migration
    /// attempt prepares it.
    pub(crate) fn set_migrating(&self, connection: Arc<Connection>) {
        let mut records = lock_ignoring_poison(&self.peer_namespaces);
        records.retain(|record| record.strong_count() > 0);
        records.push(Arc::downgrade(&connection.peer_namespaces));
        drop(records);
        lock_ignoring_poison(&self.connections).migrating = Some(connection);
    }

    /// Clears the migrating slot when `connection` is still in it.
    pub(crate) fn clear_migrating(&self, connection: &Connection) {
        let cleared = {
            let mut connections = lock_ignoring_poison(&self.connections);
            if connections.is_migrating(connection) {
                connections.migrating = None;
                true
            } else {
                false
            }
        };
        if cleared {
            self.publish_subscriptions().ended.clear();
        }
    }

    /// The records of every connection still open or held after it retired.
    pub(crate) fn peer_namespaces(&self) -> Vec<Arc<PeerNamespaces>> {
        lock_ignoring_poison(&self.peer_namespaces)
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    pub(crate) fn migrating_connection(&self) -> Option<Arc<Connection>> {
        lock_ignoring_poison(&self.connections).migrating.clone()
    }

    fn publish_subscriptions(&self) -> std::sync::MutexGuard<'_, PublishSubscriptions> {
        self.publish_subscriptions
            .lock()
            .expect("publish_subscriptions poisoned")
    }

    fn is_migrating(&self, connection: &Connection) -> bool {
        lock_ignoring_poison(&self.connections).is_migrating(connection)
    }

    pub(crate) fn forget_connection(&self, connection: &Connection) -> Vec<LogicalRequestId> {
        let mut ended = Vec::new();
        self.publish_subscriptions()
            .active
            .retain(|request_id, publish_subscription| {
                let still_published = publish_subscription.leave(connection);
                if !still_published {
                    ended.push(*request_id);
                }
                still_published
            });
        self.served_changed.send_replace(());
        ended
    }

    /// Notes the PUBLISH `request_id` before it is sent, for its answer to
    /// record.
    pub(crate) fn unanswered_publish(
        self: &Arc<Self>,
        request_id: LogicalRequestId,
    ) -> UnansweredPublish {
        let mut publish_subscriptions = self.publish_subscriptions();
        publish_subscriptions.last_token += 1;
        let token = publish_subscriptions.last_token;
        publish_subscriptions.unanswered.insert(request_id, token);
        UnansweredPublish {
            session: self.clone(),
            request_id,
            token,
        }
    }

    pub(crate) fn remove_publish_subscription(
        &self,
        request_id: LogicalRequestId,
        done: PublishDoneInfo,
    ) -> Option<PublishSubscription> {
        let mut publish_subscriptions = self.publish_subscriptions();
        let publish_subscription = publish_subscriptions.active.remove(&request_id)?;
        if self.migrating_connection().is_some() {
            publish_subscriptions.ended.insert(request_id, done);
        }
        for target in &*publish_subscription.targets.borrow() {
            if let Some(connection) = target.connection.upgrade() {
                connection.serve(request_id, ServedRequest::OutgoingPublish);
            }
        }
        Some(publish_subscription)
    }

    pub(crate) fn take_ended_publish(
        &self,
        request_id: LogicalRequestId,
    ) -> Option<PublishDoneInfo> {
        self.publish_subscriptions().ended.remove(&request_id)
    }

    pub(crate) fn publish_subscription_targets(
        &self,
        request_id: LogicalRequestId,
    ) -> Vec<(Arc<Connection>, WireTrackAlias)> {
        self.publish_subscriptions()
            .active
            .get(&request_id)
            .map(|publish_subscription| {
                publish_subscription
                    .targets
                    .borrow()
                    .iter()
                    .filter_map(|target| Some((target.connection.upgrade()?, target.track_alias)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `None` when no connection takes the PUBLISH `request_id`, or it was
    /// not sent by a session that follows GOAWAY.
    pub(crate) fn publish_targets(
        &self,
        request_id: LogicalRequestId,
    ) -> Option<watch::Receiver<Vec<PublishSubscriptionTarget>>> {
        self.publish_subscriptions()
            .active
            .get(&request_id)
            .map(|publish_subscription| publish_subscription.targets.subscribe())
    }

    pub(crate) fn has_publish_subscription(&self, request_id: LogicalRequestId) -> bool {
        self.publish_subscriptions()
            .active
            .contains_key(&request_id)
    }

    pub(crate) fn publish_subscription_requests(
        &self,
    ) -> Vec<(LogicalRequestId, TrackNamespace, TrackName)> {
        self.publish_subscriptions()
            .active
            .iter()
            .map(|(request_id, publish_subscription)| {
                (
                    *request_id,
                    publish_subscription.track_namespace.clone(),
                    publish_subscription.track_name.clone(),
                )
            })
            .collect()
    }

    /// The options to send the PUBLISH `request_id` with again: those it was
    /// first sent with, reporting the Largest Object of now. `None` once no
    /// connection takes it.
    pub(crate) fn publish_subscription_option(
        &self,
        request_id: LogicalRequestId,
    ) -> Option<PublishOption> {
        let publish_subscriptions = self.publish_subscriptions();
        let publish_subscription = publish_subscriptions.active.get(&request_id)?;
        let mut option = publish_subscription.option.clone();
        if let Some(largest) = &publish_subscription.largest {
            option.content_exists = *largest.borrow();
        }
        Some(option)
    }

    /// Returns whether the publication is still active and took the target;
    /// `false` when it ended while its replay was outstanding.
    pub(crate) fn add_publish_subscription_target(
        &self,
        request_id: LogicalRequestId,
        target: PublishSubscriptionTarget,
    ) -> bool {
        let mut publish_subscriptions = self.publish_subscriptions();
        let Some(publish_subscription) = publish_subscriptions.active.get_mut(&request_id) else {
            return false;
        };
        publish_subscription
            .targets
            .send_modify(|targets| targets.push(target));
        true
    }

    pub(crate) fn leave_publish_subscription(
        &self,
        request_id: LogicalRequestId,
        connection: &Connection,
    ) -> bool {
        let mut publish_subscriptions = self.publish_subscriptions();
        publish_subscriptions.unanswered.remove(&request_id);
        let still_published = publish_subscriptions
            .active
            .get(&request_id)
            .is_some_and(|publish_subscription| publish_subscription.leave(connection));
        if !still_published
            && publish_subscriptions.active.remove(&request_id).is_some()
            && self.migrating_connection().is_some()
        {
            publish_subscriptions
                .ended
                .insert(request_id, PublishDoneInfo::track_ended());
        }
        drop(publish_subscriptions);
        self.served_changed.send_replace(());
        still_published
    }

    pub(crate) fn serves_on(&self, connection: &Arc<Connection>) -> bool {
        let publish_subscriptions = self.publish_subscriptions();
        connection.serves_requests()
            || publish_subscriptions
                .active
                .values()
                .any(|publish_subscription| {
                    publish_subscription.targets.borrow().iter().any(|target| {
                        target
                            .connection
                            .upgrade()
                            .is_some_and(|target| Arc::ptr_eq(&target, connection))
                    })
                })
    }

    pub(crate) async fn unserved(&self, connection: &Arc<Connection>) {
        let mut changed = self.served_changed.subscribe();
        while self.serves_on(connection) {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn note_served_changed(&self) {
        self.served_changed.send_replace(());
    }

    /// Stops treating `request_id` as served on every connection that knows
    /// it, including one a migration attempt is preparing.
    pub(crate) fn stop_serving(&self, request_id: LogicalRequestId) {
        let connections = lock_ignoring_poison(&self.connections);
        for connection in connections.all() {
            connection.stop_serving(request_id);
        }
    }

    pub(crate) fn connection(&self) -> Arc<Connection> {
        lock_ignoring_poison(&self.connections).current.clone()
    }

    /// Whether a connection the session loses now may still be replaced: the
    /// session follows GOAWAY, which also reconnects it, has not ended, and
    /// this side is not closing it.
    pub(crate) fn replaces_lost_connections(&self) -> bool {
        self.follows_go_away() && !*self.moves.borrow() && !self.connection().closed_locally()
    }

    pub(crate) fn live_connections(&self) -> Vec<Arc<Connection>> {
        let connections = lock_ignoring_poison(&self.connections);
        std::iter::once(connections.current.clone())
            .chain(connections.previous.clone())
            .collect()
    }

    pub(crate) fn move_to(&self, next: Arc<Connection>) -> Arc<Connection> {
        let (moved_from, cleared) = {
            let mut connections = lock_ignoring_poison(&self.connections);
            let cleared = connections.migrating.take().is_some();
            let moved_from = std::mem::replace(&mut connections.current, next);
            if let Some(older) = connections.previous.replace(moved_from.clone()) {
                connections.retire(&older);
            }
            (moved_from, cleared)
        };
        if cleared {
            self.publish_subscriptions().ended.clear();
        }
        self.moves.send_modify(|_| {});
        moved_from
    }

    pub(crate) fn end_moves(&self) {
        self.moves.send_replace(true);
    }

    pub(crate) async fn resend_after<G>(
        &self,
        carried: G,
        connection: &Arc<Connection>,
        error: RequestFailure,
    ) -> Result<(), RequestFailure> {
        drop(carried);
        if self.moved_after_loss(connection, &error).await {
            Ok(())
        } else {
            Err(error)
        }
    }

    pub(crate) async fn moved_after_loss(
        &self,
        connection: &Arc<Connection>,
        error: &RequestFailure,
    ) -> bool {
        if !self.follows_go_away()
            || !matches!(
                error,
                RequestFailure::SessionClosed(_) | RequestFailure::Send(_)
            )
        {
            return false;
        }
        self.moved_past(connection.generation).await
    }

    pub(crate) async fn moved_past(&self, generation: u64) -> bool {
        wait_until_past(self.moves.subscribe(), || {
            self.connection().generation > generation
        })
        .await
    }

    /// `moved_past` for a caller that must not keep the session open meanwhile.
    /// Returns at once on a session that does not follow GOAWAY.
    pub(crate) async fn moved_past_unheld(session: &Weak<Self>, generation: u64) {
        let Some(moves) = session
            .upgrade()
            .filter(|session| session.follows_go_away())
            .map(|session| session.moves.subscribe())
        else {
            return;
        };
        wait_until_past(moves, || {
            session
                .upgrade()
                .is_none_or(|session| session.connection().generation > generation)
        })
        .await;
    }

    pub(crate) fn forget_previous(&self, connection: &Arc<Connection>) {
        let mut connections = lock_ignoring_poison(&self.connections);
        if connections
            .previous
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, connection))
        {
            connections.previous = None;
            connections.retire(connection);
        }
    }

    pub(crate) fn transferred_bytes(&self) -> TransferredBytes {
        let connections = lock_ignoring_poison(&self.connections);
        std::iter::once(&connections.current)
            .chain(&connections.previous)
            .fold(connections.retired, |total, connection| {
                total.add(connection.transport.stats())
            })
    }

    pub(crate) async fn register_data_receiver(
        &self,
        connection: &Connection,
        request_id: WireRequestId,
        track_alias: WireTrackAlias,
    ) -> Result<LogicalTrackAlias, TerminationErrorCode> {
        let logical_alias = connection.assign_peer_track_alias(track_alias);
        self.install_data_receiver(connection, request_id, track_alias, logical_alias)
            .await?;
        Ok(logical_alias)
    }

    /// Update `receiver_map` while the object-sinks lock is
    /// held, so the drain, the sink switch and the receiver registration are
    /// atomic.
    pub(crate) async fn install_data_receiver(
        &self,
        connection: &Connection,
        request_id: WireRequestId,
        track_alias: WireTrackAlias,
        logical_alias: LogicalTrackAlias,
    ) -> Result<(), TerminationErrorCode> {
        let (sender, receiver) = incoming_object_channel();
        let _sinks = connection
            .install_receiver(
                track_alias,
                SinkReceiver::new(connection, request_id, sender, logical_alias, None),
            )
            .await?;
        self.receiver_map.lock().await.insert(
            logical_alias,
            DataChannel {
                receiver,
                version: connection.control.version(),
            },
        );
        Ok(())
    }

    pub(crate) async fn forget_ended_subscription(
        &self,
        connection: &Arc<Connection>,
        request_id: WireRequestId,
    ) {
        let Some(carried) = self.read_carried().await else {
            return;
        };
        let logical_id = connection.logical_request_id(request_id);
        let current = self.connection();
        if Arc::ptr_eq(&current, connection) || current.wire_request_id(logical_id).is_none() {
            carried.update(|carried| carried.subscriptions.remove(&logical_id));
        }
    }

    pub(crate) async fn end_subscription(
        &self,
        connection: &Connection,
        request_id: WireRequestId,
    ) {
        connection
            .object_sinks
            .lock()
            .await
            .cancel_subscription(request_id, executor::now());
    }

    pub(crate) async fn cancel_subscription(
        &self,
        connection: &Connection,
        request_id: WireRequestId,
    ) {
        let mut sinks = connection.object_sinks.lock().await;
        if let Some(logical_alias) = sinks.cancel_subscription(request_id, executor::now()) {
            self.receiver_map.lock().await.remove(&logical_alias);
        }
    }

    pub(crate) async fn cancel_unclaimed_track_alias(
        &self,
        connection: &Connection,
        track_alias: WireTrackAlias,
    ) {
        connection
            .object_sinks
            .lock()
            .await
            .cancel_unclaimed(track_alias, executor::now());
    }

    pub(crate) fn register_pending_fetch(
        self: &Arc<Self>,
        connection: &Arc<Connection>,
        request_id: WireRequestId,
        track_namespace: TrackNamespace,
        track_name: TrackName,
    ) -> PendingFetch {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<FetchDataReceiver>();
        connection
            .fetch_notification_map
            .lock()
            .expect("fetch_notification_map poisoned")
            .insert(request_id, sender);
        self.fetch_receiver_map
            .lock()
            .expect("fetch_receiver_map poisoned")
            .insert(
                connection.logical_request_id(request_id),
                FetchChannel {
                    receiver,
                    track_namespace,
                    track_name,
                },
            );
        PendingFetch {
            session: self.clone(),
            connection: connection.clone(),
            request_id,
            kept: false,
        }
    }

    pub(crate) fn remove_pending_fetch(&self, connection: &Connection, request_id: WireRequestId) {
        connection
            .fetch_notification_map
            .lock()
            .expect("fetch_notification_map poisoned")
            .remove(&request_id);
        self.take_fetch_receiver(connection.logical_request_id(request_id));
    }

    pub(crate) fn take_fetch_receiver(&self, logical_id: LogicalRequestId) -> Option<FetchChannel> {
        self.fetch_receiver_map
            .lock()
            .expect("fetch_receiver_map poisoned")
            .remove(&logical_id)
    }

    pub(crate) async fn unacknowledged_streams_acknowledged(&self) {
        let connections = self.live_connections();
        futures::future::join_all(
            connections
                .iter()
                .map(|connection| connection.unacknowledged_streams.acknowledged()),
        )
        .await;
    }

    pub(crate) fn close_with_error(&self, code: TerminationErrorCode, reason: &str) {
        self.connection().close_with_error(code, reason);
    }

    pub(crate) async fn room_for_event(&self, connection: &Connection) {
        // The migration drains this connection's events into its deferred
        // queue, which re-counts them as unread; waiting for room there would
        // block the carried answers the migration waits for.
        if !self.is_migrating(connection) {
            connection.event_sender.has_room().await;
        }
        self.event_sender.has_room().await;
    }
}

/// Waits until `past` holds; false once the session ends its moves without it.
async fn wait_until_past(mut moves: watch::Receiver<bool>, past: impl Fn() -> bool) -> bool {
    loop {
        let ended = *moves.borrow_and_update();
        if past() {
            return true;
        }
        if ended || moves.changed().await.is_err() {
            return false;
        }
    }
}

impl Drop for SessionContext {
    fn drop(&mut self) {
        tracing::debug!("SessionContext dropped.");
        // Streams the application still holds keep a connection open after
        // its control stream finishes, which both drafts treat as a
        // PROTOCOL_VIOLATION (draft-14 §3.3, draft-18 §3.3); the session ends
        // here instead.
        for connection in self.live_connections() {
            connection.close(TerminationErrorCode::NoError, "");
        }
    }
}

impl fmt::Debug for SessionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionContext").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::moqt::domains::session_events::MAX_UNREAD_EVENTS;
    use crate::modules::{
        moqt::{
            control_plane::control_messages::messages::publish_ok::PublishOk,
            domains::{
                connection::{
                    IncomingObjectNotification, LogicalRequestId, LogicalTrackAlias, WireRequestId,
                    WireTrackAlias,
                },
                session_context::{PublishDoneInfo, PublishSubscription},
            },
            runtime::dispatch::incoming_object::IncomingObject,
        },
        test_support::{
            DRAFTS, accept_publish, connected_sessions, connected_sessions_following_go_away,
            datagram_object, next_event, notify_datagram, register_and_take_data_receiver,
            spawn_connected_native_sessions, subscription, within,
        },
    };
    use crate::publish::PublishOption;
    use crate::subscribe::FilterType;
    use crate::{Session, SessionEvent, Subscription, TrackNamespace};
    use futures::FutureExt;
    use std::sync::Arc;
    use tokio::sync::watch;

    const REQUEST_ID: u64 = 1;
    const OTHER_REQUEST_ID: u64 = 3;
    const TRACK_ALIAS: u64 = 5;

    async fn publish_track(client: &Session, server: &Session) -> Subscription {
        let publisher = client.publisher();
        let (published, _accepted) = within(async {
            tokio::join!(
                publisher.publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default()
                ),
                accept_publish(server)
            )
        })
        .await;
        published.unwrap()
    }

    #[tokio::test]
    async fn pending_fetch_receivers_have_one_owner_per_logical_id() {
        use proptest::{collection::vec, prelude::*};
        use std::collections::HashSet;

        // Arrange
        let (client, _server) =
            connected_sessions("fetch-ownership", super::Version::Draft14).await;
        let context = client.subscriber().session;
        let connection = context.connection();
        proptest!(|(operations in vec((0u64..8, any::<bool>()), 1..64))| {
            let mut unclaimed: HashSet<_> = (0..8).collect();
            let mut guards = Vec::new();
            for &id in &unclaimed {
                guards.push(context.register_pending_fetch(
                    &connection, WireRequestId::new(id), TrackNamespace::from(["ns"]), "track".into(),
                ));
            }

            // Act / Assert
            for (id, cancel) in operations {
                let available = unclaimed.remove(&id);
                if cancel {
                    context.remove_pending_fetch(&connection, WireRequestId::new(id));
                } else {
                    let channel = context.take_fetch_receiver(LogicalRequestId::new(id));
                    prop_assert_eq!(channel.is_some(), available);
                }
            }
            for id in 0..8 {
                let channel = context.take_fetch_receiver(LogicalRequestId::new(id));
                prop_assert_eq!(channel.is_some(), unclaimed.contains(&id));
            }
        });
    }

    #[tokio::test]
    async fn an_event_waits_for_the_unread_events_of_a_connection_no_migration_drains() {
        // Arrange: a session that follows GOAWAY keeps its connections' events apart
        let (client, _server) =
            connected_sessions_following_go_away("room-for-event", super::Version::Draft18).await;
        let context = client.subscriber().session;
        let connection = context.connection();
        for _ in 0..MAX_UNREAD_EVENTS {
            connection
                .event_sender
                .send(SessionEvent::Disconnected())
                .unwrap();
        }

        // Act
        let current = context.room_for_event(&connection).now_or_never();
        context.set_migrating(connection.clone());
        let migrating = context.room_for_event(&connection).now_or_never();

        // Assert
        assert_eq!((current, migrating), (None, Some(())));
    }

    #[tokio::test]
    async fn a_target_takes_the_publish_by_its_own_publish_ok() {
        // Arrange: the first connection accepted it otherwise
        let (client, server) =
            connected_sessions_following_go_away("target-settings", super::Version::Draft18).await;
        let published = publish_track(&client, &server).await;
        let targets = client.context().publish_targets(published.logical_id());
        let mut target = targets.unwrap().borrow()[0].clone();
        target.publish_ok = PublishOk {
            request_id: 1_000,
            forward: !published.forward(),
            subscriber_priority: 7,
            filter_type: FilterType::NextGroupStart,
            ..target.publish_ok
        };

        // Act
        let taken = target.subscription(&published);

        // Assert
        assert_eq!(taken.logical_id(), published.logical_id());
        assert_eq!(taken.forward(), !published.forward());
        assert_eq!(taken.subscriber_priority(), 7);
        assert_eq!(taken.filter_type(), FilterType::NextGroupStart);
    }

    #[tokio::test]
    async fn the_last_connection_to_leave_a_publish_is_not_told_as_an_empty_list() {
        // Arrange
        let (client, server) =
            connected_sessions_following_go_away("last-target", super::Version::Draft18).await;
        let request_id = publish_track(&client, &server).await.logical_id();
        let context = client.context();
        let targets = context.publish_targets(request_id).unwrap();

        // Act
        let still_taken = context.leave_publish_subscription(request_id, &context.connection());

        // Assert
        assert!(!still_taken);
        assert_eq!(targets.borrow().len(), 1);
    }

    #[tokio::test]
    async fn clearing_a_cancelled_migration_frees_the_slot_and_forgets_ended_publishes() {
        // Arrange: a PUBLISH ends while an attempt prepares another connection
        let (client, _server) =
            connected_sessions("clear-migrating", super::Version::Draft18).await;
        let (other, _other_server) =
            connected_sessions("clear-migrating-other", super::Version::Draft18).await;
        let context = client.subscriber().session;
        let attempt = other.subscriber().session.connection();
        let request_id = LogicalRequestId::new(REQUEST_ID);
        context.set_migrating(attempt.clone());
        context
            .unanswered_publish(request_id)
            .record(PublishSubscription {
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: "track".into(),
                option: PublishOption::default(),
                largest: None,
                targets: watch::Sender::default(),
            });
        context.remove_publish_subscription(request_id, PublishDoneInfo::track_ended());

        // Act: a connection that is not in the slot, then the one that is
        context.clear_migrating(&context.connection());
        let kept = context.migrating_connection();
        context.clear_migrating(&attempt);

        // Assert
        assert!(kept.is_some_and(|kept| Arc::ptr_eq(&kept, &attempt)));
        assert!(context.migrating_connection().is_none());
        assert!(context.take_ended_publish(request_id).is_none());
    }

    #[tokio::test]
    async fn a_new_track_removes_only_the_ledgers_no_track_holds() {
        // Arrange
        let (client, _server) = connected_sessions("ledger-cleanup", super::Version::Draft18).await;
        let context = client.subscriber().session;
        let namespace = TrackNamespace::from(["ns"]);
        let held = context.object_ledger(&namespace, &"held".into());
        drop(context.object_ledger(&namespace, &"ended".into()));

        // Act
        let _added = context.object_ledger(&namespace, &"added".into());

        // Assert
        let found = context.object_ledger(&namespace, &"held".into());
        assert!(Arc::ptr_eq(&held, &found));
        assert_eq!(context.ledgers.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn concurrent_callers_get_distinct_request_ids() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) = connected_sessions("request-id-concurrent", version).await;
            let context = server.subscriber().session;

            // Act
            let request_ids: Vec<u64> = futures::future::join_all((0..8).map(|_| async {
                let mut ids = Vec::new();
                for _ in 0..50 {
                    ids.push(context.connection().control.take_request_id().await.get());
                }
                ids
            }))
            .await
            .into_iter()
            .flatten()
            .collect();

            // Assert
            let distinct: std::collections::HashSet<u64> = request_ids.iter().copied().collect();
            assert_eq!(distinct.len(), request_ids.len());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_requests_reach_the_peer_in_increasing_request_id_order() {
        // Arrange
        const REQUESTS: u64 = 32;
        let (client, server) = spawn_connected_native_sessions("request-id-concurrent").await;

        // Act
        let requests: Vec<_> = (0..REQUESTS)
            .map(|_| {
                let subscriber = client.subscriber();
                tokio::spawn(async move {
                    subscriber
                        .track_status(TrackNamespace::from(["ns"]), "track".into(), vec![])
                        .await
                })
            })
            .collect();
        let mut request_ids = Vec::new();
        for _ in 0..REQUESTS {
            let SessionEvent::TrackStatus(handler) = next_event(&server).await else {
                panic!("expected TRACK_STATUS from the client");
            };
            request_ids.push(handler.request_id());
        }

        // Assert
        let expected: Vec<u64> = (0..REQUESTS).map(|i| i * 2).collect();
        assert_eq!(request_ids, expected);
        requests.iter().for_each(|request| request.abort());
    }

    #[tokio::test]
    async fn objects_buffered_before_registration_are_delivered_to_the_receiver() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) = connected_sessions("sinks-early-object", version).await;
            let context = server.subscriber().session;
            notify_datagram(&context, TRACK_ALIAS).await;

            // Act
            let mut receiver =
                register_and_take_data_receiver(&context, REQUEST_ID, TRACK_ALIAS).await;

            // Assert
            let received = receiver.try_recv();
            assert!(
                matches!(&received, Ok(IncomingObject::Datagram(datagram)) if datagram.object == datagram_object()),
                "{received:?}"
            );
        }
    }

    #[tokio::test]
    async fn unsubscribe_drops_the_unaccepted_receiver_and_discards_later_objects() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) =
                connected_sessions("sinks-unsubscribe-unaccepted", version).await;
            let context = server.subscriber().session;
            context
                .register_data_receiver(
                    &context.connection(),
                    WireRequestId::new(REQUEST_ID),
                    WireTrackAlias::new(TRACK_ALIAS),
                )
                .await
                .unwrap();

            // Act
            server
                .subscriber()
                .unsubscribe(&subscription(REQUEST_ID, TRACK_ALIAS))
                .await
                .unwrap();
            let notification = notify_datagram(&context, TRACK_ALIAS).await;

            // Assert
            assert!(
                !context
                    .receiver_map
                    .lock()
                    .await
                    .contains_key(&LogicalTrackAlias::new(TRACK_ALIAS))
            );
            assert!(
                matches!(notification, IncomingObjectNotification::Discarded),
                "{notification:?}"
            );
        }
    }

    #[tokio::test]
    async fn unsubscribe_ends_the_accepted_receiver() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) = connected_sessions("sinks-unsubscribe-accepted", version).await;
            let context = server.subscriber().session;
            let mut receiver =
                register_and_take_data_receiver(&context, REQUEST_ID, TRACK_ALIAS).await;

            // Act
            server
                .subscriber()
                .unsubscribe(&subscription(REQUEST_ID, TRACK_ALIAS))
                .await
                .unwrap();

            // Assert
            assert!(receiver.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn track_alias_of_a_cancelled_subscription_can_be_reused() {
        for version in DRAFTS {
            // Arrange
            let (_client, server) = connected_sessions("sinks-reuse-alias", version).await;
            let context = server.subscriber().session;
            context
                .register_data_receiver(
                    &context.connection(),
                    WireRequestId::new(REQUEST_ID),
                    WireTrackAlias::new(TRACK_ALIAS),
                )
                .await
                .unwrap();
            context
                .cancel_subscription(&context.connection(), WireRequestId::new(REQUEST_ID))
                .await;

            // Act
            let registration = context
                .register_data_receiver(
                    &context.connection(),
                    WireRequestId::new(OTHER_REQUEST_ID),
                    WireTrackAlias::new(TRACK_ALIAS),
                )
                .await;

            // Assert
            assert!(registration.is_ok());
        }
    }
}
