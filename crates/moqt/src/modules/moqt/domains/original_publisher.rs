use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    convert::Infallible,
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use futures::future::join_all;
use tokio::sync::{Mutex, MutexGuard, Notify, mpsc, watch};

use crate::modules::moqt::control_plane::error_codes::RequestErrorCode;
use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::moqt::version::Version;

use crate::{
    RequestFailure, Session, SessionEvent, Subscription, TrackProperties, TrackWriter,
    TransportSendError,
    fetch::{
        FetchCancelHandler, FetchHandler, FetchParams, JoinedSubscription, JoiningFetchError,
        resolve_joining_fetch,
    },
    modules::{
        executor,
        moqt::domains::{
            connection::{Connection, LogicalRequestId, WireTrackAlias},
            send_targets::SendTargets,
            session_context::{PublishDoneInfo, PublishSubscriptionTarget, SessionContext},
            track_writer::{DEFAULT_PRIORITY, SUBGROUP_ID},
        },
    },
    object::{
        ContentExists, DatagramDelivery, DatagramSender, ExtensionHeaders, ForwardingPreference,
        Location, Object, ObjectStatus, StreamDataSenderFactory, VariantType,
    },
    publish::PublishOption,
    subscribe::{
        FilterType, SubscribeHandler, SubscribeUpdateHandler, TrackStatusHandler,
        UnsubscribeHandler, UpdateAnswer,
    },
};

mod cache_expiry_task;
mod fetch_serve_task;
#[cfg(test)]
mod model_based_tests;
mod new_group_delay_task;
mod new_group_requests;
mod object_cache;
mod object_numbering;
mod outlet_send_task;
mod target_watch_task;

pub use new_group_requests::MIN_GROUP_OBJECTS;
pub use object_cache::Retention;
pub use object_numbering::{GroupBoundary, Placement};

use cache_expiry_task::CacheExpiryTask;
use fetch_serve_task::FetchServeTask;
use new_group_requests::NewGroupRequests;
use object_cache::{FetchRange, ObjectCache};
use object_numbering::ObjectNumbering;
use outlet_send_task::OutletSendTask;

/// An OriginalPublisher never ends a subscription on a timer (draft-ietf-moq-transport-14
/// §9.8). Relays forward this value, and some subscribers (moq-ffi before
/// 0.4.5) reject a non-zero one.
const SUBSCRIBE_NEVER_EXPIRES: Duration = Duration::ZERO;

type TrackKey = (TrackNamespace, TrackName);
type SessionKey = u64;
type RequestKey = (SessionKey, LogicalRequestId);

#[derive(Clone)]
pub struct OutgoingObject {
    pub group: GroupBoundary,
    pub extension_headers: ExtensionHeaders,
    pub payload: Bytes,
}

impl OutgoingObject {
    pub fn plain(group: GroupBoundary, payload: Bytes) -> Self {
        Self {
            group,
            extension_headers: ExtensionHeaders::default(),
            payload,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Sent(Placement),
    /// Peer stopped the subgroup stream and no other session sent the object; cached, resumes next group.
    Stopped(Placement),
    /// Dropped (no open group for `Within`), cached only (no writer, every writer starts after the object, all wait for the next group after a stopped stream, or their sessions, which replace lost connections, lost theirs or could open no stream, as a browser cannot once the peer's stream limit is used up), or for datagram tracks, larger than every session's max datagram size (draft-14 §10.3).
    NotSent,
}

/// The Original Publisher (draft-ietf-moq-transport-14 §2) of the tracks it registers; relays do not use it.
/// Manages published tracks, numbering and caching objects from the first write (even with no subscribers) so cache and live streams share IDs.
/// Each subscription (`SUBSCRIBE` or `PUBLISH`) gets an outlet and writes fan out to every outlet (during migration, old and new servers subscribe independently).
/// A `PUBLISH` sent again by a session that follows `GOAWAY` gets one outlet per connection, each with the Forward State, filter and subscriber priority of that connection's `PUBLISH_OK`, and the Forward State and filter of its updates.
/// Each subscription is sent what its filter passes, from the Start Location to the End Group (`SUBSCRIBE`, `PUBLISH_OK` or an update of either, draft-14 §9.7, §9.14; Largest Object takes the remainder of the open group). Passing the End Group does not end it. `Content Exists` reports the largest cached object (`FETCH`able).
#[derive(Clone, Default)]
pub struct OriginalPublisher {
    state: Arc<Mutex<OriginState>>,
    publishing: Arc<Mutex<()>>,
    /// The PUBLISH `publish` awaits the answer to.
    unanswered: Arc<watch::Sender<Option<RequestKey>>>,
}

struct ClearOnDrop<'a>(&'a watch::Sender<Option<RequestKey>>);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

#[derive(Default)]
struct OriginState {
    tracks: HashMap<TrackKey, OriginTrack>,
    subscriptions: HashMap<RequestKey, TrackKey>,
    fetches: HashMap<RequestKey, FetchServeTask>,
    subscribed: HashMap<TrackKey, watch::Sender<bool>>,
}

impl OriginState {
    fn live_track_mut(&mut self, key: &TrackKey) -> Option<&mut OriginTrack> {
        self.tracks
            .get_mut(key)
            .filter(|track| track.lifecycle == Lifecycle::Live)
    }

    fn subscribed_sender(&mut self, key: &TrackKey) -> &watch::Sender<bool> {
        self.subscribed
            .entry(key.clone())
            .or_insert_with(|| watch::Sender::new(false))
    }

    fn track_mut(&mut self, key: &TrackKey) -> Result<&mut OriginTrack> {
        self.tracks.get_mut(key).with_context(|| {
            format!(
                "track {}--{} is not registered with the origin",
                key.0, key.1
            )
        })
    }

    fn serve_subscription(
        &mut self,
        key: TrackKey,
        session: Arc<SessionContext>,
        subscription: Subscription,
        targets: Option<watch::Receiver<Vec<PublishSubscriptionTarget>>>,
    ) -> Result<()> {
        let request = (session.id, subscription.logical_id());
        let track = self.track_mut(&key)?;
        let connection = session
            .connection_of(request.1)
            .map(|(connection, _)| Arc::downgrade(&connection))
            .unwrap_or_default();
        track.add_outlet(session, connection, subscription);
        if let Some(mut targets) = targets {
            targets.mark_changed();
            track.publish_targets.insert(request, targets);
        }
        track.follow_targets();
        self.subscriptions.insert(request, key);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Live,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    Undecided { datagrams: bool },
    Subgroup,
    Datagram,
}

impl Delivery {
    fn datagrams(self) -> bool {
        matches!(
            self,
            Delivery::Undecided { datagrams: true } | Delivery::Datagram
        )
    }

    fn set(&mut self, datagrams: bool) -> Result<(), Delivery> {
        match *self {
            Delivery::Undecided { .. } => *self = Delivery::Undecided { datagrams },
            decided if decided.datagrams() != datagrams => return Err(decided),
            _ => {}
        }
        Ok(())
    }

    fn decide(&mut self) {
        if let Delivery::Undecided { datagrams } = *self {
            *self = if datagrams {
                Delivery::Datagram
            } else {
                Delivery::Subgroup
            };
        }
    }
}

struct OriginTrack {
    numbering: ObjectNumbering,
    cache: ObjectCache,
    cache_expiry: Option<CacheExpiryTask>,
    outlets: Vec<Outlet>,
    /// For each PUBLISH of a session that follows GOAWAY, the connections that
    /// take it and whether its outlets follow them yet.
    publish_targets: BTreeMap<RequestKey, watch::Receiver<Vec<PublishSubscriptionTarget>>>,
    /// `numbering.largest()`, for the session to report in a PUBLISH it sends
    /// again.
    largest: watch::Sender<ContentExists>,
    new_group_requests: Option<NewGroupRequests>,
    demand: Option<Demand>,
    subscribed: watch::Sender<bool>,
    delivery: Delivery,
    publisher_priority: u8,
    group_priority: u8,
    lifecycle: Lifecycle,
    publish_withdrawals: watch::Sender<()>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PublishTrackError {
    /// The track sent objects with the other Object Forwarding Preference (draft-14 §10).
    #[error("track {namespace}--{track} sends its objects {}", if *datagram { "in datagrams" } else { "on subgroup streams" })]
    OtherDelivery {
        namespace: TrackNamespace,
        track: TrackName,
        datagram: bool,
    },
    /// The track was registered with another retention, which its cache keeps.
    #[error("track {namespace}--{track} keeps {retention}")]
    OtherRetention {
        namespace: TrackNamespace,
        track: TrackName,
        retention: Retention,
    },
    /// The PUBLISH failed.
    #[error("publish {namespace}--{track}")]
    Request {
        namespace: TrackNamespace,
        track: TrackName,
        #[source]
        failure: RequestFailure,
    },
    /// The PUBLISH was withdrawn before its answer, or the track is not
    /// registered.
    #[error(transparent)]
    Other(anyhow::Error),
}

/// Whether a subscription to a track published on demand is in Forward State
/// 1, as `OriginalPublisher::publish_on_demand` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackDemand {
    pub track_name: TrackName,
    pub wanted: bool,
}

struct Demand {
    reported: TrackDemand,
    demand_sender: mpsc::UnboundedSender<TrackDemand>,
}

struct Outlet {
    request: RequestKey,
    state: OutletState,
}

#[expect(
    clippy::large_enum_variant,
    reason = "nearly every outlet is serving; boxing would only add an allocation per outlet"
)]
enum OutletState {
    Serving(Serving),
    Released { generation: u64 },
}

struct Serving {
    /// draft-18 §5.1: the Largest Location the SUBSCRIBE_OK, PUBLISH or
    /// REQUEST_UPDATE_OK carried; draft-14 keeps the SUBSCRIBE_OK's.
    joining_location: Option<Location>,
    start: Option<Location>,
    /// Nothing before this is sent, whatever Start Location an update asks for.
    earliest: Location,
    /// The last group of the subscription's filter; `None` is open-ended.
    end_group: Option<u64>,
    forward: bool,
    send_task: OutletSendTask,
    session: Arc<SessionContext>,
    /// The one connection it sends on.
    connection: Weak<Connection>,
    subscription: Subscription,
}

impl Serving {
    fn is_past_end(&self, group_id: u64) -> bool {
        self.end_group.is_some_and(|end| group_id > end)
    }

    fn passes_filter(&self, location: Location) -> bool {
        self.earliest <= location
            && self.start.is_some_and(|start| start <= location)
            && !self.is_past_end(location.group_id)
    }
}

impl OriginTrack {
    fn new(first_group_id: u64, retention: Retention, subscribed: watch::Sender<bool>) -> Self {
        Self {
            numbering: ObjectNumbering::new(first_group_id),
            cache: ObjectCache::new(retention),
            cache_expiry: None,
            outlets: Vec::new(),
            publish_targets: BTreeMap::new(),
            largest: watch::Sender::new(ContentExists::False),
            new_group_requests: None,
            demand: None,
            subscribed,
            delivery: Delivery::Undecided { datagrams: false },
            publisher_priority: DEFAULT_PRIORITY,
            group_priority: DEFAULT_PRIORITY,
            lifecycle: Lifecycle::Live,
            publish_withdrawals: watch::Sender::new(()),
        }
    }

    /// Sets the Track Properties the origin tells a subscriber of the track,
    /// keeping the others already in `track_properties`.
    fn set_track_properties(&self, track_properties: &mut TrackProperties) {
        track_properties.set_dynamic_groups(self.new_group_requests.is_some());
    }

    fn add_outlet(
        &mut self,
        session: Arc<SessionContext>,
        connection: Weak<Connection>,
        subscription: Subscription,
    ) {
        let largest = self.numbering.largest();
        let filter_type = subscription.filter_type();
        let new_group_request = match &subscription {
            Subscription::PublisherInitiated(accepted) => accepted.new_group_request,
            Subscription::SubscriberInitiated(_) => None,
        };
        let joining_location = match &subscription {
            Subscription::PublisherInitiated(published) => published.content_exists.largest(),
            Subscription::SubscriberInitiated(_) => largest,
        };
        let writer = TrackWriter::new(
            StreamDataSenderFactory::new(send_target(&connection, &subscription)),
            0,
        )
        .with_priorities(subscription.subscriber_priority(), self.publisher_priority);
        let send_task = OutletSendTask::run(
            writer,
            session.clone(),
            connection.clone(),
            subscription.logical_id(),
        );
        self.outlets.push(Outlet {
            request: (session.id, subscription.logical_id()),
            state: OutletState::Serving(Serving {
                joining_location,
                start: filter_type.start_location(largest),
                earliest: Location {
                    group_id: 0,
                    object_id: 0,
                },
                end_group: end_group(filter_type),
                forward: subscription.forward(),
                send_task,
                session,
                connection,
                subscription,
            }),
        });
        self.outlets_changed();
        if let Some(new_group_request) = new_group_request {
            self.request_new_group(new_group_request);
        }
    }

    /// Brings the outlets of each PUBLISH whose connections changed in line
    /// with them. A PUBLISH no connection takes keeps its outlets for `release`
    /// or `end_track`.
    fn follow_targets(&mut self) {
        let changed: Vec<_> = self
            .publish_targets
            .iter_mut()
            .filter(|(_, targets)| targets.has_changed().unwrap_or(false))
            .map(|(request, targets)| (*request, targets.borrow_and_update().clone()))
            .collect();
        for (request, targets) in changed {
            self.set_targets(request, &targets);
        }
    }

    /// Gives each of `targets` an outlet and cancels the outlet of every other
    /// connection.
    fn set_targets(&mut self, request: RequestKey, targets: &[PublishSubscriptionTarget]) {
        for target in targets {
            if self.serving_mut(request, &target.connection).is_none()
                && let Some(serving) = self.serving_of(request)
            {
                let session = serving.session.clone();
                let subscription = target.subscription(&serving.subscription);
                self.add_outlet(session, target.connection.clone(), subscription);
                self.skip_unreported_objects(request, target);
            }
        }
        self.outlets.retain(|outlet| {
            let Some(serving) = outlet.serving().filter(|_| outlet.request == request) else {
                return true;
            };
            let stays = targets
                .iter()
                .any(|target| target.connection.ptr_eq(&serving.connection));
            if !stays {
                serving.send_task.cancel();
            }
            stays
        });
        self.outlets_changed();
    }

    /// Objects written since the PUBLISH are neither reported nor sent to its
    /// peer, so the rest of their group would reach viewers with a hole: the
    /// outlet starts at the next group. Datagrams may be lost anyway, so a
    /// datagram track goes on in its group.
    fn skip_unreported_objects(&mut self, request: RequestKey, target: &PublishSubscriptionTarget) {
        let largest = self.numbering.largest();
        if !self.delivery.datagrams()
            && target.content_exists.largest() != largest
            && let Some(next_group) = FilterType::NextGroupStart.start_location(largest)
            && let Some(serving) = self.serving_mut(request, &target.connection)
        {
            serving.earliest = next_group;
        }
    }

    fn wanted(&self) -> bool {
        self.outlets
            .iter()
            .filter_map(Outlet::serving)
            .any(|serving| serving.forward)
    }

    fn outlets_changed(&mut self) {
        let subscribed = self.outlets.iter().any(|outlet| outlet.serving().is_some());
        self.subscribed
            .send_if_modified(|reported| std::mem::replace(reported, subscribed) != subscribed);
        let wanted = self.wanted();
        let Some(demand) = &mut self.demand else {
            return;
        };
        if demand.reported.wanted != wanted {
            demand.reported.wanted = wanted;
            let _ = demand.demand_sender.send(demand.reported.clone());
        }
    }

    fn request_new_group(&mut self, new_group_request: u64) {
        let current_group = self.numbering.largest().map(|largest| largest.group_id);
        let Some(requests) = &mut self.new_group_requests else {
            return;
        };
        if new_group_request == 0 || current_group.is_none_or(|group| new_group_request > group) {
            requests.request(executor::now());
        }
    }

    fn preview(&self, group: GroupBoundary) -> Result<Option<Placement>> {
        self.numbering.preview(group)
    }

    fn commit(&mut self, placement: Placement) {
        self.numbering.commit(placement);
        self.largest
            .send_replace(content_exists(self.numbering.largest()));
        self.delivery.decide();
    }

    fn store(
        &mut self,
        state: Weak<Mutex<OriginState>>,
        key: &TrackKey,
        placement: Placement,
        object: Object,
    ) {
        let now = executor::now();
        if let Some(requests) = &mut self.new_group_requests {
            requests.object_placed(placement, now);
        }
        self.cache.insert(object, now);
        if self.cache_expiry.is_none()
            && let Some(expires_at) = self.cache.next_expiry()
        {
            self.cache_expiry = Some(CacheExpiryTask::run(state, key.clone(), expires_at));
        }
    }

    fn serving_of(&self, request: RequestKey) -> Option<&Serving> {
        self.outlets
            .iter()
            .filter(|outlet| outlet.request == request)
            .find_map(Outlet::serving)
    }

    fn serving_mut(
        &mut self,
        request: RequestKey,
        connection: &Weak<Connection>,
    ) -> Option<&mut Serving> {
        self.outlets
            .iter_mut()
            .filter(|outlet| outlet.request == request)
            .find_map(|outlet| match &mut outlet.state {
                OutletState::Serving(serving) if serving.connection.ptr_eq(connection) => {
                    Some(serving)
                }
                _ => None,
            })
    }
}

impl Outlet {
    fn serving(&self) -> Option<&Serving> {
        match &self.state {
            OutletState::Serving(serving) => Some(serving),
            OutletState::Released { .. } => None,
        }
    }

    fn release(&mut self, generation: u64) -> bool {
        let OutletState::Serving(serving) = &self.state else {
            return true;
        };
        serving.send_task.cancel();
        match serving.subscription {
            Subscription::SubscriberInitiated(_) => false,
            Subscription::PublisherInitiated(_) => {
                self.state = OutletState::Released { generation };
                true
            }
        }
    }
}

impl OriginalPublisher {
    /// Registers the track, or makes a track that `end_track` ended
    /// subscribable again, keeping its numbering and cache. A registered
    /// track keeps its retention, so asking for another one fails with
    /// `PublishTrackError::OtherRetention` and changes nothing.
    pub async fn ensure_track(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        first_group_id: u64,
        retention: Retention,
    ) -> Result<(), PublishTrackError> {
        let key = track_key(namespace, track_name);
        let mut state = self.state.lock().await;
        let subscribed = state.subscribed_sender(&key).clone();
        let track = state
            .tracks
            .entry(key)
            .or_insert_with(|| OriginTrack::new(first_group_id, retention, subscribed));
        if track.cache.retention() != retention {
            return Err(PublishTrackError::OtherRetention {
                namespace: namespace.clone(),
                track: track_name.clone(),
                retention: track.cache.retention(),
            });
        }
        track.lifecycle = Lifecycle::Live;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn has_live_track(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> bool {
        let key = track_key(namespace, track_name);
        self.state
            .lock()
            .await
            .tracks
            .get(&key)
            .is_some_and(|track| track.lifecycle == Lifecycle::Live)
    }

    /// Follows whether a peer takes the track: a SUBSCRIBE served, or a
    /// PUBLISH it accepted and has not unsubscribed from, in either Forward
    /// State. A subscription the session carries to a new connection still
    /// counts; one the new connection refuses stops counting once the session
    /// ends it. `false` for a track not registered yet and once `end_track`
    /// ends it.
    pub async fn subscribed(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> watch::Receiver<bool> {
        self.state
            .lock()
            .await
            .subscribed_sender(&track_key(namespace, track_name))
            .subscribe()
    }

    /// Gives the track dynamic groups (draft-18 §12.6): its PUBLISH and
    /// SUBSCRIBE_OK say so, and `requested` is notified when a subscriber
    /// asks for a new group (NEW_GROUP_REQUEST, §10.2.13) that has not begun
    /// yet. The caller then starts one with the next object it writes. While
    /// the open group is younger than 2 s and holds fewer
    /// than `MIN_GROUP_OBJECTS` objects, the notification waits until the
    /// group reaches either, and is not sent when the caller starts a group
    /// before that; a group written before this call counts as beginning at
    /// it. Calling it again keeps the requests outstanding and has later
    /// notifications go to `requested`; a request already held back still
    /// notifies the `requested` it was accepted with. Call this before
    /// `publish` and before the track is subscribed to for them to say it
    /// has dynamic groups; fails for a track that is not registered.
    pub async fn accept_new_group_requests(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        requested: Arc<Notify>,
    ) -> Result<()> {
        let key = track_key(namespace, track_name);
        let mut state = self.state.lock().await;
        let track = state.track_mut(&key)?;
        NewGroupRequests::accept(
            &mut track.new_group_requests,
            requested,
            track.numbering.largest(),
            executor::now(),
        );
        Ok(())
    }

    /// Sends every object of the track in its own datagram (Object Forwarding
    /// Preference Datagram, draft-14 §10.3) when `datagrams`, and on subgroup
    /// streams otherwise. A track has one forwarding preference (§10), so once
    /// the track has an object, asking for the other one fails with
    /// `PublishTrackError::OtherDelivery`. Also fails for a track that is not
    /// registered. A FETCH is answered on a stream either way (§9.16).
    pub async fn set_delivery(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        datagrams: bool,
    ) -> Result<(), PublishTrackError> {
        let key = track_key(namespace, track_name);
        let mut state = self.state.lock().await;
        let track = state.track_mut(&key).map_err(PublishTrackError::Other)?;
        track
            .delivery
            .set(datagrams)
            .map_err(|decided| PublishTrackError::OtherDelivery {
                namespace: namespace.clone(),
                track: track_name.clone(),
                datagram: decided.datagrams(),
            })
    }

    /// Sets the Publisher Priority the track's subgroups, datagrams and FETCH
    /// responses carry (draft-14 §7.1). A new priority applies from the next
    /// group; the open group and cached objects keep the priority they were
    /// written with. Fails for a track that is not registered.
    pub async fn set_publisher_priority(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        priority: u8,
    ) -> Result<()> {
        let key = track_key(namespace, track_name);
        self.state.lock().await.track_mut(&key)?.publisher_priority = priority;
        Ok(())
    }

    /// Marks the track as published on demand: `publish` then asks for
    /// Forward State 0, so the peer has the track sent only while it wants
    /// the objects (draft-18 §10.10). `demand_sender` is sent whether a
    /// subscription to the track is in Forward State 1, now and at every
    /// change until `end_track`; while none is, no object written is sent, so
    /// the caller need not produce any. Call this before `publish`, again
    /// after `end_track`; fails for a track that is not registered.
    pub async fn publish_on_demand(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        demand_sender: mpsc::UnboundedSender<TrackDemand>,
    ) -> Result<()> {
        let key = track_key(namespace, track_name);
        let mut state = self.state.lock().await;
        let track = state.track_mut(&key)?;
        track.follow_targets();
        let reported = TrackDemand {
            track_name: track_name.clone(),
            wanted: track.wanted(),
        };
        let _ = demand_sender.send(reported.clone());
        track.demand = Some(Demand {
            reported,
            demand_sender,
        });
        Ok(())
    }

    /// Sends PUBLISH on `session`. A no-op while the peer of `session` takes
    /// the track, including by a SUBSCRIBE not yet handled here, which the
    /// connection admits instead of the PUBLISH (draft-18 §5.1). Also a no-op
    /// after that peer unsubscribed from a PUBLISH of
    /// it, until `session` moves to another connection. A track released after
    /// a SUBSCRIBE is published again. A session that follows GOAWAY sends the
    /// track to every connection it is published on.
    /// Fails with `PublishTrackError::Request` when the PUBLISH fails, and
    /// with `Other` when `withdraw_publish` or `end_track` withdraws it
    /// before its answer.
    pub async fn publish(
        &self,
        session: &Session,
        namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> Result<(), PublishTrackError> {
        let key = track_key(namespace, track_name);
        let context = session.context();
        let key_of_session = context.id;
        // Subscribed before waiting for `publishing`, so a withdrawal reaches
        // a PUBLISH still waiting to be sent.
        let mut withdrawals = self
            .state
            .lock()
            .await
            .track_mut(&key)
            .map_err(PublishTrackError::Other)?
            .publish_withdrawals
            .subscribe();
        let _publishing = self.publishing.lock().await;
        // Clears `unanswered` once the subscription is in `state` or failed.
        let _answered = ClearOnDrop(&self.unanswered);
        let (option, largest) = {
            let mut state = self.state.lock().await;
            let track = state.track_mut(&key).map_err(PublishTrackError::Other)?;
            let current_generation = session.connection_generation();
            track.outlets.retain(|outlet| {
                !matches!(outlet.state, OutletState::Released { generation }
                    if outlet.request.0 == key_of_session && generation < current_generation)
            });
            if track
                .outlets
                .iter()
                .any(|outlet| outlet.request.0 == key_of_session)
            {
                return Ok(());
            }
            let mut track_properties = TrackProperties::default();
            track.set_track_properties(&mut track_properties);
            let option = PublishOption {
                content_exists: content_exists(track.numbering.largest()),
                forward: track.demand.is_none(),
                track_properties,
            };
            (option, track.largest.subscribe())
        };
        let publisher = session.publisher();
        let published = tokio::select! {
            biased;
            Ok(()) = withdrawals.changed() => return Err(PublishTrackError::Other(anyhow!(
                "PUBLISH of {namespace}--{track_name} withdrawn before its answer"
            ))),
            published = publisher.publish_reporting(
                namespace.clone(),
                track_name.clone(),
                option,
                Some(largest),
                |request_id| {
                    self.unanswered
                        .send_replace(Some((key_of_session, request_id)));
                },
            ) => published,
        };
        let subscription = match published {
            Err(RequestFailure::DuplicateSubscription) => return Ok(()),
            published => published.map_err(|failure| PublishTrackError::Request {
                namespace: namespace.clone(),
                track: track_name.clone(),
                failure,
            })?,
        };
        let track_alias = subscription.track_alias();
        let mut state = self.state.lock().await;
        let track = state.track_mut(&key).map_err(PublishTrackError::Other)?;
        track.lifecycle = Lifecycle::Live;
        let targets = context.publish_targets(subscription.logical_id());
        state
            .serve_subscription(key.clone(), context.clone(), subscription, targets.clone())
            .map_err(PublishTrackError::Other)?;
        if let Some(targets) = targets {
            target_watch_task::run(Arc::downgrade(&self.state), key, targets);
        }
        tracing::debug!(
            track_namespace = %namespace,
            %track_name,
            track_alias,
            "track published"
        );
        Ok(())
    }

    /// Sends an object built from its assigned `Location` and its group's
    /// Publisher Priority (draft-14 §7.1), with the same delivery semantics as
    /// `write`. `build` runs before committing the placement: an `Err` leaves
    /// numbering and cache untouched and returns `Ok(Err(error))`.
    pub async fn write_transform<E>(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        group: GroupBoundary,
        build: impl FnOnce(Location, u8) -> Result<(ExtensionHeaders, Bytes), E>,
    ) -> Result<Result<WriteOutcome, E>> {
        self.write_built(namespace, track_name, group, false, build)
            .await
    }

    /// Sends the object on every session that takes the track. A send error
    /// is returned only when no session sent the object and none stopped it; on
    /// a session that replaces lost connections, a send that a lost connection
    /// cut off, or that could open no stream, is none.
    /// Writes reach every session in the order they were numbered, and one
    /// dropped once numbered is still sent.
    pub async fn write(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        object: OutgoingObject,
    ) -> Result<WriteOutcome> {
        let OutgoingObject {
            group,
            extension_headers,
            payload,
        } = object;
        let result = self
            .write_transform(namespace, track_name, group, |_, _| {
                Ok::<_, Infallible>((extension_headers, payload))
            })
            .await?;
        let Ok(outcome) = result;
        Ok(outcome)
    }

    /// Sends a single-object group built from its assigned `Location` and its
    /// group's Publisher Priority (draft-14 §7.1), closing the group as
    /// `write_group` does. A failed `build` leaves numbering and cache
    /// untouched and returns `Ok(Err(error))`.
    pub async fn write_group_transform<E>(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        build: impl FnOnce(Location, u8) -> Result<(ExtensionHeaders, Bytes), E>,
    ) -> Result<Result<WriteOutcome, E>> {
        self.write_built(namespace, track_name, GroupBoundary::Next, true, build)
            .await
    }

    /// Sends `payload` as a group of its own, as `write` sends an object.
    pub async fn write_group(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        payload: Bytes,
    ) -> Result<WriteOutcome> {
        let result = self
            .write_group_transform(namespace, track_name, |_, _| {
                Ok::<_, Infallible>((ExtensionHeaders::default(), payload))
            })
            .await?;
        let Ok(outcome) = result;
        Ok(outcome)
    }

    async fn write_built<E>(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
        group: GroupBoundary,
        end_group: bool,
        build: impl FnOnce(Location, u8) -> Result<(ExtensionHeaders, Bytes), E>,
    ) -> Result<Result<WriteOutcome, E>> {
        let key = track_key(namespace, track_name);
        let (placement, sends) = {
            let mut state = self.state.lock().await;
            let track = state.track_mut(&key)?;
            track.follow_targets();
            let Some(placement) = track.preview(group)? else {
                return Ok(Ok(WriteOutcome::NotSent));
            };
            let priority = if placement.starts_group {
                track.publisher_priority
            } else {
                track.group_priority
            };
            let (extension_headers, payload) = match build(placement.location, priority) {
                Ok(built) => built,
                Err(error) => return Ok(Err(error)),
            };
            check_extension_headers(&extension_headers)?;
            track.commit(placement);
            track.group_priority = priority;
            if end_group && !track.delivery.datagrams() {
                track.numbering.end_group();
            }
            let object = Object {
                location: placement.location,
                forwarding: if track.delivery.datagrams() {
                    ForwardingPreference::Datagram
                } else {
                    ForwardingPreference::Subgroup {
                        subgroup_id: SUBGROUP_ID,
                    }
                },
                publisher_priority: priority,
                status: ObjectStatus::Normal,
                extension_headers,
                payload,
                ends_group: false,
            };
            track.store(Arc::downgrade(&self.state), &key, placement, object.clone());
            if track.delivery.datagrams() {
                let senders = datagram_senders(track, placement);
                drop(state);
                return send_datagrams(senders, placement, &object).await.map(Ok);
            }
            let sends = queue_sends(track, placement, &object, end_group);
            (placement, sends)
        };
        write_outcome(&key, placement, join_all(sends).await).map(Ok)
    }

    /// Ends the track's open group with an End of Group status object on
    /// every forwarding subscription. The next object written for the track
    /// must start a new group (`GroupBoundary::Next` or `At`). Datagram tracks
    /// have no group stream and are left unchanged; an outlet that fails is
    /// logged and does not fail the others.
    pub async fn end_group(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> Result<()> {
        let key = track_key(namespace, track_name);
        let sends = {
            let mut state = self.state.lock().await;
            let track = state.track_mut(&key)?;
            if track.delivery.datagrams() {
                return Ok(());
            }
            track.numbering.end_group();
            track.follow_targets();
            track
                .outlets
                .iter()
                .filter_map(Outlet::serving)
                .filter(|serving| serving.forward)
                .map(|serving| serving.send_task.end_group())
                .collect::<Vec<_>>()
        };
        for result in join_all(sends).await {
            if let Err(error) = result {
                tracing::debug!(%error, track = %track_name, "ending a group on a subscription failed");
            }
        }
        Ok(())
    }

    /// Answers a SUBSCRIBE to a track registered with `ensure_track`, the
    /// UNSUBSCRIBE of a subscription it serves, FETCH, FETCH_CANCEL and
    /// TRACK_STATUS, logging a failed answer. Returns every other event for the
    /// caller to answer, including a SUBSCRIBE to an unregistered or ended
    /// track, and an UNSUBSCRIBE of a request it does not serve. A SUBSCRIBE_UPDATE is
    /// returned too, after its Forward State, filter and NEW_GROUP_REQUEST
    /// were applied to the subscription it updates.
    pub async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
        match event {
            SessionEvent::Subscribe(handler) => {
                let key = (handler.track_namespace.clone(), handler.track_name.clone());
                match self.accept_subscribe(handler).await {
                    Ok(None) => {}
                    Ok(Some(handler)) => return Some(SessionEvent::Subscribe(handler)),
                    Err(err) => {
                        tracing::warn!(track_namespace = %key.0, track_name = %key.1, error = ?err, "failed to accept SUBSCRIBE");
                    }
                }
            }
            SessionEvent::Unsubscribe(handler) => {
                if self.release(&handler).await.is_none() {
                    return Some(SessionEvent::Unsubscribe(handler));
                }
            }
            SessionEvent::Fetch(handler) => {
                let request_id = handler.request_id;
                if let Err(err) = self.serve_fetch(handler).await {
                    tracing::warn!(request_id, error = ?err, "failed to answer FETCH");
                }
            }
            SessionEvent::FetchCancel(handler) => self.cancel_fetch(&handler).await,
            SessionEvent::SubscribeUpdate(handler) => {
                self.apply_update(&handler).await;
                return Some(SessionEvent::SubscribeUpdate(handler));
            }
            SessionEvent::TrackStatus(handler) => {
                let request_id = handler.request_id();
                if let Err(err) = self.answer_track_status(handler).await {
                    tracing::warn!(request_id, error = ?err, "failed to answer TRACK_STATUS");
                }
            }
            event => return Some(event),
        }
        None
    }

    async fn apply_update(&self, handler: &SubscribeUpdateHandler) {
        let request = (
            handler.session_context.id,
            handler.subscription().logical_without_router(),
        );
        let mut state = self.lock_state_knowing(request).await;
        let Some(key) = state.subscriptions.get(&request).cloned() else {
            return;
        };
        let Some(track) = state.tracks.get_mut(&key) else {
            return;
        };
        track.follow_targets();
        let largest = track.numbering.largest();
        let mut turns_forward_on = false;
        if let Some(serving) = track.serving_mut(request, &handler.connection) {
            turns_forward_on = handler.forward() && !serving.forward;
            serving.forward = handler.forward();
            if let Some(filter) = handler.filter() {
                let start = filter.start_location(largest);
                // draft-14 §9.10: the Start Location does not decrease. A
                // subscriber of a PUBLISH repeats one that may be older than
                // the start resolved here.
                serving.start = if handler.version() == Version::Draft14 {
                    serving.start.zip(start).map(|(held, told)| held.max(told))
                } else {
                    start
                };
                serving.end_group = end_group(filter);
                // The open group is cut short. The next write resets its stream, or
                // goes on in the group if an update has moved the end out again.
                if let Some(largest) = largest
                    && serving.is_past_end(largest.group_id)
                {
                    serving.send_task.leave_group(largest.group_id);
                }
            }
        }
        track.outlets_changed();
        if let Some(new_group_request) = handler.new_group_request() {
            track.request_new_group(new_group_request);
        }
        // draft-18 §10.2.11: REQUEST_OK carries the Largest Object.
        let answer = handler.ok(largest);
        // draft-18 §5.1: the one told as Forward State turns on is the
        // Joining Location.
        if turns_forward_on
            && answer == (UpdateAnswer::Accepted { largest_told: true })
            && largest.is_some()
            && let Some(serving) = track.serving_mut(request, &handler.connection)
        {
            serving.joining_location = largest;
        }
    }

    /// Serves the SUBSCRIBE on the session it arrived on. Returns the handler
    /// unanswered when the track is unregistered or ended, for the caller to
    /// answer.
    pub async fn accept_subscribe(
        &self,
        mut handler: SubscribeHandler,
    ) -> Result<Option<SubscribeHandler>> {
        let key = (handler.track_namespace.clone(), handler.track_name.clone());
        let mut state = self.state.lock().await;
        let Some(track) = state.live_track_mut(&key) else {
            return Ok(Some(handler));
        };
        let largest = track.numbering.largest();
        track.set_track_properties(&mut handler.track_properties);
        if let Some(new_group_request) = handler.new_group_request {
            track.request_new_group(new_group_request);
        }
        let track_alias = handler
            .ok(SUBSCRIBE_NEVER_EXPIRES, content_exists(largest))
            .await
            .context("accept SUBSCRIBE")?;
        let subscription = handler.into_subscription(track_alias);
        state.serve_subscription(key, handler.session_context.clone(), subscription, None)?;
        tracing::info!(
            track_namespace = %handler.track_namespace,
            track_name = %handler.track_name,
            track_alias,
            "SUBSCRIBE accepted"
        );
        Ok(None)
    }

    pub(crate) async fn is_subscribed(&self, request: RequestKey) -> bool {
        self.state.lock().await.subscriptions.contains_key(&request)
    }

    #[cfg(test)]
    async fn is_serving(&self, session: &Session) -> bool {
        let key = session.context().id;
        self.state
            .lock()
            .await
            .subscriptions
            .keys()
            .any(|(session, _)| *session == key)
    }

    /// The state once `publish` no longer awaits the answer to `request`.
    async fn lock_state_knowing(&self, request: RequestKey) -> MutexGuard<'_, OriginState> {
        // Never an error: `self` holds the sender.
        let _ = self
            .unanswered
            .subscribe()
            .wait_for(|unanswered| *unanswered != Some(request))
            .await;
        self.state.lock().await
    }

    /// The track `release` of `handler` would release, read without releasing
    /// it.
    pub async fn subscribed_track(&self, handler: &UnsubscribeHandler) -> Option<TrackKey> {
        let request = (
            handler.session_context.id,
            handler.request().logical_without_router(),
        );
        let state = self.lock_state_knowing(request).await;
        state.subscriptions.get(&request).cloned()
    }

    /// Returns the released track's `(namespace, name)`; its numbering and
    /// cache are kept. The subscription's open group is reset in the
    /// background without waiting for queued sends, which are dropped: the
    /// subscriber may never read them.
    pub async fn release(&self, handler: &UnsubscribeHandler) -> Option<TrackKey> {
        let request = (
            handler.session_context.id,
            handler.request().logical_without_router(),
        );
        let mut state = self.lock_state_knowing(request).await;
        let key = state.subscriptions.remove(&request)?;
        if let Some(track) = state.tracks.get_mut(&key) {
            track.publish_targets.remove(&request);
            // No connection takes the track: every outlet goes, and one stays
            // Released.
            let mut released = false;
            track.outlets.retain_mut(|outlet| {
                outlet.request != request
                    || (outlet.release(handler.connection_generation)
                        && !std::mem::replace(&mut released, true))
            });
            track.outlets_changed();
        }
        Some(key)
    }

    /// Makes every `publish` of the track called before this and not yet
    /// answered fail: one awaiting PUBLISH_OK drops its PUBLISH request, one
    /// still waiting its turn sends none. Does nothing when there is none.
    pub async fn withdraw_publish(&self, namespace: &TrackNamespace, track_name: &TrackName) {
        let key = track_key(namespace, track_name);
        if let Some(track) = self.state.lock().await.tracks.get(&key) {
            track.publish_withdrawals.send_replace(());
        }
    }

    /// Ends every subscription to the track with PUBLISH_DONE (TRACK_ENDED,
    /// draft-ietf-moq-transport-14 §9.12). Does nothing for a track that is
    /// not registered. Withdraws the track's PUBLISH still unanswered, as
    /// `withdraw_publish` does; one answered meanwhile is ended too. A new
    /// SUBSCRIBE or TRACK_STATUS then finds no track until `ensure_track` or
    /// `publish` takes it up again, with its numbering and cache, at the next
    /// group; FETCH still serves the cache. A track published on demand
    /// reports no demand until `publish_on_demand` is called again.
    pub async fn end_track(
        &self,
        namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> Result<()> {
        self.withdraw_publish(namespace, track_name).await;
        let key = track_key(namespace, track_name);
        let ended = {
            let _publishing = self.publishing.lock().await;
            let mut state = self.state.lock().await;
            let Some(track) = state.tracks.get_mut(&key) else {
                return Ok(());
            };
            let requests: BTreeSet<RequestKey> =
                track.outlets.iter().map(|outlet| outlet.request).collect();
            track.demand = None;
            for request in std::mem::take(&mut track.publish_targets).into_keys() {
                let Some(serving) = track.serving_of(request) else {
                    continue;
                };
                let session = serving.session.clone();
                // Marked ended before the connections are read: one that a move
                // adds from now on is ended by the move.
                let targets = session
                    .remove_publish_subscription(request.1, PublishDoneInfo::track_ended())
                    .map(|ended| ended.targets.borrow().clone())
                    .unwrap_or_default();
                track.set_targets(request, &targets);
            }
            let ended: Vec<_> = std::mem::take(&mut track.outlets)
                .iter()
                .filter_map(Outlet::serving)
                .map(|serving| serving.send_task.end())
                .collect();
            track.outlets_changed();
            track.lifecycle = Lifecycle::Ended;
            for request in requests {
                state.subscriptions.remove(&request);
            }
            ended
        };
        join_all(ended).await.into_iter().collect()
    }

    pub(crate) async fn serve_fetch(&self, handler: FetchHandler) -> Result<()> {
        let mut state = match handler.joining() {
            // Only draft-18 joins a subscription PUBLISH started, whose
            // PUBLISH_OK may still be on its way.
            Some((joining_request_id, _))
                if handler.connection().control.version() == Version::Draft18 =>
            {
                let request = joined_request(&handler, joining_request_id);
                self.lock_state_knowing(request).await
            }
            _ => self.state.lock().await,
        };
        let (key, start_location, end_location) = match fetch_target(&mut state, &handler) {
            Ok(target) => target,
            Err(error) => {
                drop(state);
                tracing::warn!(request_id = handler.request_id, %error, "Joining FETCH rejected");
                match error.request_error_code() {
                    Some(code) => handler.error(code, error.to_string()).await?,
                    None => handler.close_for_protocol_violation(&error.to_string()),
                }
                return Ok(());
            }
        };
        let range = state.tracks.get_mut(&key).map(|track| {
            track
                .cache
                .resolve(start_location, end_location, executor::now())
        });
        let (code, reason) = match range {
            None => (RequestErrorCode::TrackDoesNotExist, "track not published"),
            Some(FetchRange::InvalidRange) => (RequestErrorCode::InvalidRange, "invalid range"),
            Some(FetchRange::NoObjects) => {
                (RequestErrorCode::NoObjects, "no cached objects in range")
            }
            Some(FetchRange::Serve {
                objects,
                end_location,
            }) => {
                tracing::info!(
                    request_id = handler.request_id,
                    track_namespace = %key.0,
                    track_name = %key.1,
                    object_count = objects.len(),
                    "FETCH served from the origin cache"
                );
                let request_key = (
                    handler.session_context.id,
                    LogicalRequestId::new(handler.request_id),
                );
                let task = FetchServeTask::run(
                    Arc::downgrade(&self.state),
                    request_key,
                    handler,
                    objects,
                    end_location,
                );
                state.fetches.insert(request_key, task);
                return Ok(());
            }
        };
        drop(state);
        handler.error(code, reason.to_string()).await?;
        Ok(())
    }

    pub(crate) async fn cancel_fetch(&self, handler: &FetchCancelHandler) {
        let request_key = (handler.session_context.id, handler.request_id);
        if self
            .state
            .lock()
            .await
            .fetches
            .remove(&request_key)
            .is_some()
        {
            tracing::info!(
                request_id = handler.request_id(),
                "FETCH_CANCEL received; response aborted"
            );
        }
    }

    pub(crate) async fn answer_track_status(&self, handler: TrackStatusHandler) -> Result<()> {
        let key = track_key(handler.track_namespace(), handler.track_name());
        let status = self.state.lock().await.live_track_mut(&key).map(|track| {
            let mut track_properties = TrackProperties::default();
            track.set_track_properties(&mut track_properties);
            (track.numbering.largest(), track_properties)
        });
        match status {
            Some((largest, track_properties)) => {
                handler
                    .ok(Duration::ZERO, content_exists(largest), track_properties)
                    .await?
            }
            None => {
                handler
                    .error(
                        RequestErrorCode::TrackDoesNotExist,
                        format!("{} is not a track of this origin", key.1),
                    )
                    .await?
            }
        }
        Ok(())
    }
}

fn write_outcome(
    key: &TrackKey,
    placement: Placement,
    results: Vec<Result<bool>>,
) -> Result<WriteOutcome> {
    let (mut sent, mut stopped, mut failure) = (false, false, None);
    for result in results {
        match result {
            Ok(true) => sent = true,
            Ok(false) => {}
            Err(error) if TransportSendError::is_stopped_by_peer(&error) => {
                tracing::info!(
                    track_namespace = %key.0,
                    track_name = %key.1,
                    "subscriber stopped a subgroup; the track resumes at the next group"
                );
                stopped = true;
            }
            Err(error) => {
                tracing::debug!(track_namespace = %key.0, track_name = %key.1, %error, "send failed on one session");
                failure.get_or_insert(error);
            }
        }
    }
    if sent {
        return Ok(WriteOutcome::Sent(placement));
    }
    if stopped {
        return Ok(WriteOutcome::Stopped(placement));
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(WriteOutcome::NotSent),
    }
}

fn joined_request(handler: &FetchHandler, joining_request_id: u64) -> RequestKey {
    (
        handler.session_context.id,
        LogicalRequestId::new(joining_request_id),
    )
}

fn fetch_target(
    state: &mut OriginState,
    handler: &FetchHandler,
) -> Result<(TrackKey, Location, Location), JoiningFetchError> {
    let Some((joining_request_id, joining_start)) = handler.joining() else {
        let FetchParams::Standalone {
            track_namespace,
            track_name,
            start_location,
            end_location,
        } = &handler.fetch.fetch_params
        else {
            unreachable!("only a Standalone Fetch joins no subscription");
        };
        return Ok((
            (track_namespace.clone(), track_name.clone()),
            *start_location,
            *end_location,
        ));
    };
    let request = joined_request(handler, joining_request_id);
    let key = state
        .subscriptions
        .get(&request)
        .ok_or(JoiningFetchError::UnknownSubscription)?
        .clone();
    let track = state
        .tracks
        .get_mut(&key)
        .ok_or(JoiningFetchError::UnknownSubscription)?;
    track.follow_targets();
    let connection = handler.connection();
    // A PUBLISH takes an outlet on each connection, each with the Largest
    // Location its own PUBLISH carried. draft-14 joins only a SUBSCRIBE
    // (§9.16.2).
    let serving = track
        .outlets
        .iter()
        .filter(|outlet| outlet.request == request)
        .filter_map(Outlet::serving)
        .find(|serving| match &serving.subscription {
            Subscription::SubscriberInitiated(_) => true,
            Subscription::PublisherInitiated(_) => {
                connection.control.version() == Version::Draft18
                    && std::ptr::eq(serving.connection.as_ptr(), Arc::as_ptr(connection))
            }
        })
        .ok_or(JoiningFetchError::UnknownSubscription)?;
    handler.check_joining(JoinedSubscription {
        filter_type: serving.subscription.filter_type(),
        forward: serving.forward,
    })?;
    let (start, end) = resolve_joining_fetch(joining_start, serving.joining_location)?;
    Ok((key, start, end))
}

fn queue_sends(
    track: &OriginTrack,
    placement: Placement,
    object: &Object,
    end_group: bool,
) -> Vec<impl Future<Output = Result<bool>> + use<>> {
    let mut sends = Vec::new();
    for serving in track.outlets.iter().filter_map(Outlet::serving) {
        if serving.forward && serving.passes_filter(placement.location) {
            let send = serving.send_task.send(placement, object.clone(), end_group);
            let session = serving.session.clone();
            sends.push(async move {
                match send.await {
                    Err(error) if lost_until_replaced(&session, &error) => Ok(false),
                    sent => sent,
                }
            });
        } else if serving.forward && serving.is_past_end(placement.location.group_id) {
            // The track moved on, so a group still open is complete.
            drop(serving.send_task.end_group());
        } else {
            serving.send_task.leave_group(placement.location.group_id);
        }
    }
    sends
}

/// Whether the object counts as not sent rather than failed: its connection
/// was lost, or no stream could be opened, on a session that replaces lost
/// connections.
fn lost_until_replaced(session: &SessionContext, error: &anyhow::Error) -> bool {
    let lost = TransportSendError::in_chain(error)
        .is_some_and(TransportSendError::is_connection_lost)
        && session.replaces_lost_connections();
    if lost {
        tracing::debug!(%error, "object not sent: no stream could be opened or the connection was lost");
    }
    lost
}

fn datagram_senders(
    track: &OriginTrack,
    placement: Placement,
) -> Vec<(DatagramSender, Arc<SessionContext>)> {
    track
        .outlets
        .iter()
        .filter_map(Outlet::serving)
        .filter(|serving| serving.forward && serving.passes_filter(placement.location))
        .map(|serving| {
            let target = send_target(&serving.connection, &serving.subscription);
            (DatagramSender::new(target), serving.session.clone())
        })
        .collect()
}

async fn send_datagrams(
    senders: Vec<(DatagramSender, Arc<SessionContext>)>,
    placement: Placement,
    object: &Object,
) -> Result<WriteOutcome> {
    let (mut sent, mut too_large, mut failure) = (false, false, None);
    for (mut sender, session) in senders {
        match sender.send_object(object).await {
            Ok(DatagramDelivery::Sent) => sent = true,
            Ok(DatagramDelivery::TooLarge) => too_large = true,
            Err(error) if lost_until_replaced(&session, &error) => {}
            Err(error) => {
                tracing::debug!(%error, "datagram send failed on one session");
                failure.get_or_insert(error);
            }
        }
    }
    match failure {
        _ if sent => Ok(WriteOutcome::Sent(placement)),
        Some(error) if !too_large => Err(error),
        _ => Ok(WriteOutcome::NotSent),
    }
}

fn send_target(connection: &Weak<Connection>, subscription: &Subscription) -> SendTargets {
    SendTargets::Connection {
        connection: connection.clone(),
        // This side assigned the alias, so its wire and logical values are equal.
        track_alias: WireTrackAlias::new(subscription.track_alias()),
    }
}

fn track_key(namespace: &TrackNamespace, track_name: &TrackName) -> TrackKey {
    (namespace.clone(), track_name.clone())
}

/// An even type carries an integer, an odd one at most 2^16-1 bytes
/// (draft-14 §1.4.2, draft-18 §1.4.3).
fn check_extension_headers(headers: &ExtensionHeaders) -> Result<()> {
    for pair in &headers.key_value_pairs {
        match (&pair.value, pair.key % 2) {
            (VariantType::Even(_), 0) => {}
            (VariantType::Odd(value), 1) => anyhow::ensure!(
                value.len() <= usize::from(u16::MAX),
                "extension header {} is longer than 65535 bytes",
                pair.key
            ),
            _ => bail!(
                "extension header {} has a value of the wrong kind",
                pair.key
            ),
        }
    }
    Ok(())
}

fn content_exists(largest: Option<Location>) -> ContentExists {
    match largest {
        Some(location) => ContentExists::True { location },
        None => ContentExists::False,
    }
}

fn end_group(filter: FilterType) -> Option<u64> {
    match filter {
        FilterType::AbsoluteRange { end_group, .. } => Some(end_group),
        FilterType::LargestObject
        | FilterType::NextGroupStart
        | FilterType::AbsoluteStart { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::{
            LazyLock,
            atomic::{AtomicU64, Ordering},
        },
    };

    use bytes::Bytes;

    use super::new_group_requests::MIN_GROUP_DURATION;
    use super::*;
    use crate::modules::moqt::control_plane::control_messages::messages::subscribe_update::SubscribeUpdate;
    use crate::modules::moqt::control_plane::error_codes::PublishDoneCode;
    use crate::modules::moqt::domains::connection::WireRequestId;
    use crate::modules::moqt::domains::session_events::MAX_UNREAD_EVENTS;
    use crate::modules::moqt::version::draft18::messages::{Message, RequestErrorMessage};
    use crate::modules::test_support::location;
    use crate::{
        AuthorizationTokenSource, CertificateVerification, ClientConfig, RequestFailure,
        SessionEvent, Subscription, TerminationErrorCode, TrackObject, TrackReader,
        TransportSendError, Version,
        fetch::{FetchHandle, FetchOption},
        modules::test_support::{
            DRAFTS, accept_publish, client_with_config, connect_sessions_from, connected_sessions,
            data_receiver, is_notified, next_datagram, next_event, next_subgroup,
            raw_draft18_subscribe, read_fetch_objects, receive_disconnected, rejection,
            spawn_server, subscribed_track_reader, unread_events_at_the_limit, within,
        },
        object::{
            DataReceiver, GroupOrder, KeyValuePair, Object, ObjectStatus, StreamDataReceiver,
            Subgroup, VariantType,
        },
        subscribe::SubscribeOption,
    };

    static NAMESPACE: LazyLock<TrackNamespace> = LazyLock::new(|| TrackNamespace::from(["ns"]));
    static TRACK: LazyLock<TrackName> = LazyLock::new(|| TrackName::from("track"));
    const FIRST_GROUP_ID: u64 = 7;
    const RETENTION: Retention = Retention::For(Duration::from_secs(60));

    struct Peers {
        origin: OriginalPublisher,
        client: Arc<Session>,
        server: Session,
    }

    async fn origin_with_track(name: &str, retention: Retention, version: Version) -> Peers {
        let (client, server) = connected_sessions(name, version).await;
        let client = Arc::new(client);
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(&NAMESPACE, &TRACK, FIRST_GROUP_ID, retention)
            .await
            .unwrap();
        Peers {
            origin,
            client,
            server,
        }
    }

    fn plain(group: GroupBoundary, payload: &'static [u8]) -> OutgoingObject {
        OutgoingObject::plain(group, Bytes::from_static(payload))
    }

    fn sent(group_id: u64, object_id: u64, starts_group: bool) -> WriteOutcome {
        WriteOutcome::Sent(Placement {
            location: location(group_id, object_id),
            starts_group,
            prior_group_id_gap: 0,
        })
    }

    fn ids(objects: &[Object]) -> Vec<(u64, u64)> {
        objects
            .iter()
            .map(|object| (object.location.group_id, object.location.object_id))
            .collect()
    }

    async fn publish(peers: &Peers) -> Subscription {
        let (published, accepted) = within(async {
            tokio::join!(
                peers.origin.publish(&peers.client, &NAMESPACE, &TRACK),
                accept_publish(&peers.server)
            )
        })
        .await;
        published.unwrap();
        accepted
    }

    async fn unsubscribe(peers: &Peers, subscription: &Subscription) -> Option<TrackKey> {
        let handler = unsubscribe_unreleased(peers, subscription).await;
        peers.origin.release(&handler).await
    }

    async fn unsubscribe_unreleased(
        peers: &Peers,
        subscription: &Subscription,
    ) -> UnsubscribeHandler {
        let subscriber = peers.server.subscriber();
        let (unsubscribed, event) = within(async {
            tokio::join!(
                subscriber.unsubscribe(subscription),
                next_event(&peers.client)
            )
        })
        .await;
        unsubscribed.unwrap();
        let SessionEvent::Unsubscribe(handler) = event else {
            panic!("expected UNSUBSCRIBE from the relay");
        };
        handler
    }

    #[tokio::test]
    async fn an_unsubscribe_of_an_ended_publish_does_not_wait_for_another_publish() {
        for version in DRAFTS {
            // Arrange: another track's PUBLISH stays unanswered
            let peers = origin_with_track("origin-unsubscribe-ended", RETENTION, version).await;
            let other = TrackName::from("other");
            peers
                .origin
                .ensure_track(&NAMESPACE, &other, 0, RETENTION)
                .await
                .unwrap();
            let accepted = publish(&peers).await;
            let handler = unsubscribe_unreleased(&peers, &accepted).await;
            peers.origin.end_track(&NAMESPACE, &TRACK).await.unwrap();
            let mut publishing =
                std::pin::pin!(peers.origin.publish(&peers.client, &NAMESPACE, &other));
            let _unanswered = within(async {
                tokio::select! {
                    event = next_event(&peers.server) => event,
                    _ = &mut publishing => panic!("{version:?}: answered"),
                }
            })
            .await;

            // Act
            let released = within(peers.origin.release(&handler)).await;

            // Assert
            assert_eq!(released, None, "{version:?}");
        }
    }

    #[tokio::test]
    async fn an_unsubscribe_waits_for_the_publish_it_names() {
        for version in DRAFTS {
            // Arrange: `publish` is not polled again once the PUBLISH is sent
            let peers =
                origin_with_track("origin-unsubscribe-unanswered", RETENTION, version).await;
            let mut publishing =
                std::pin::pin!(peers.origin.publish(&peers.client, &NAMESPACE, &TRACK));
            let event = within(async {
                tokio::select! {
                    event = next_event(&peers.server) => event,
                    _ = &mut publishing => panic!("{version:?}: answered"),
                }
            })
            .await;
            let SessionEvent::Publish(publish) = event else {
                panic!("{version:?}: expected PUBLISH, got {event:?}");
            };
            let accepted = publish
                .ok(128, FilterType::LargestObject, true)
                .await
                .unwrap();
            let handler = unsubscribe_unreleased(&peers, &accepted).await;

            // Act
            let (released, published) =
                within(async { tokio::join!(peers.origin.release(&handler), publishing) }).await;

            // Assert
            published.unwrap();
            assert!(released.is_some(), "{version:?}");
        }
    }

    /// A client that follows GOAWAY, its track subscribed by a server that
    /// accepts no second connection.
    async fn subscribed_origin(
        name: &str,
        version: Version,
        scheme: &str,
        datagrams: bool,
    ) -> Peers {
        let (port, accept) = spawn_server(name, version);
        let tokens = Arc::new(AtomicU64::new(0));
        let endpoint = client_with_config(
            ClientConfig {
                certificate_verification: CertificateVerification::Disabled,
                authorization_token: Some(AuthorizationTokenSource::provider(move || {
                    let token = tokens.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(format!("token-{token}")) }
                })),
                ..ClientConfig::default()
            },
            version,
        );
        let (client, server) = connect_sessions_from(
            &endpoint,
            &format!("{scheme}://127.0.0.1:{port}/moq"),
            accept,
        )
        .await
        .unwrap();
        let peers = Peers {
            origin: OriginalPublisher::default(),
            client: Arc::new(client),
            server,
        };
        peers
            .origin
            .ensure_track(&NAMESPACE, &TRACK, FIRST_GROUP_ID, RETENTION)
            .await
            .unwrap();
        peers
            .origin
            .set_delivery(&NAMESPACE, &TRACK, datagrams)
            .await
            .unwrap();
        let mut subscriber = peers.server.subscriber();
        let (subscribed, ()) = within(async {
            tokio::join!(
                subscriber.subscribe(NAMESPACE.clone(), TRACK.clone(), SubscribeOption::default()),
                async {
                    let event = next_event(&peers.client).await;
                    assert!(peers.origin.handle(event).await.is_none());
                }
            )
        })
        .await;
        subscribed.unwrap();
        peers
    }

    /// Writes one-object groups until one is not `Sent`.
    async fn write_until_unsent(origin: &OriginalPublisher) -> Result<WriteOutcome> {
        within(async {
            loop {
                let outcome = origin
                    .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"object"))
                    .await?;
                if !matches!(outcome, WriteOutcome::Sent(_)) {
                    return Ok(outcome);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
    }

    #[tokio::test]
    async fn a_write_cut_off_by_a_lost_connection_is_not_sent_while_the_session_reconnects() {
        for version in DRAFTS {
            for (scheme, datagrams) in [
                ("moqt", false),
                ("moqt", true),
                ("https", false),
                ("https", true),
            ] {
                // Arrange
                let name = format!("origin-reconnecting-{version:?}-{scheme}-{datagrams}");
                let peers = subscribed_origin(&name, version, scheme, datagrams).await;

                // Act: a token expiry is answered with a new connection
                peers
                    .server
                    .close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
                let outcome = write_until_unsent(&peers.origin).await;

                // Assert
                assert_eq!(
                    outcome.unwrap(),
                    WriteOutcome::NotSent,
                    "{version:?} {scheme} datagrams: {datagrams}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_write_fails_once_the_session_ended() {
        for version in DRAFTS {
            // Arrange
            let name = format!("origin-ended-{version:?}");
            let peers = subscribed_origin(&name, version, "moqt", false).await;

            // Act: a close without a GOAWAY ends the session
            peers.server.close().await;
            within(peers.client.closed()).await;
            let outcome = write_until_unsent(&peers.origin).await;

            // Assert
            assert!(outcome.is_err(), "{version:?} {outcome:?}");
        }
    }

    #[tokio::test]
    async fn the_track_of_an_unsubscribe_is_read_without_releasing_it() {
        // Arrange
        let peers = origin_with_track("subscribed-track", RETENTION, Version::Draft14).await;
        let subscription = publish(&peers).await;
        let handler = unsubscribe_unreleased(&peers, &subscription).await;

        // Act
        let read = peers.origin.subscribed_track(&handler).await;
        let released = peers.origin.release(&handler).await;
        let read_after_release = peers.origin.subscribed_track(&handler).await;

        // Assert
        assert_eq!(read, Some((NAMESPACE.clone(), TRACK.clone())));
        assert_eq!(released, read);
        assert_eq!(read_after_release, None);
    }

    fn subscribe_option(filter_type: FilterType) -> SubscribeOption {
        SubscribeOption {
            filter_type,
            ..SubscribeOption::default()
        }
    }

    async fn subscribe(peers: &Peers, filter_type: FilterType) -> Subscription {
        subscribe_with(peers, subscribe_option(filter_type)).await
    }

    async fn subscribe_with(peers: &Peers, option: SubscribeOption) -> Subscription {
        let mut subscriber = peers.server.subscriber();
        let (subscription, ()) = within(async {
            tokio::join!(
                subscriber.subscribe(NAMESPACE.clone(), TRACK.clone(), option),
                async {
                    let SessionEvent::Subscribe(handler) = next_event(&peers.client).await else {
                        panic!("expected SUBSCRIBE from the relay");
                    };
                    assert!(
                        peers
                            .origin
                            .accept_subscribe(handler)
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
            )
        })
        .await;
        subscription.unwrap()
    }

    async fn served<T>(peers: &Peers, request: impl Future<Output = T>) -> T {
        let (result, ()) = within(async {
            tokio::join!(request, async {
                let SessionEvent::Fetch(handler) = next_event(&peers.client).await else {
                    panic!("expected FETCH from the relay");
                };
                peers.origin.serve_fetch(handler).await.unwrap();
            })
        })
        .await;
        result
    }

    async fn read_fetch(
        subscriber: &mut crate::Subscriber,
        handle: FetchHandle,
    ) -> Result<(FetchHandle, Vec<Object>)> {
        let mut receiver = subscriber.accept_fetch_receiver(&handle).await?;
        let objects = within(read_fetch_objects(&mut receiver)).await;
        Ok((handle, objects))
    }

    async fn fetch(
        peers: &Peers,
        track_name: &TrackName,
        start: Location,
        end: Location,
        group_order: GroupOrder,
    ) -> Result<(FetchHandle, Vec<Object>)> {
        let mut subscriber = peers.server.subscriber();
        let option = FetchOption {
            group_order,
            ..FetchOption::default()
        };
        let request = subscriber.fetch(NAMESPACE.clone(), track_name.clone(), start, end, option);
        let handle = served(peers, request).await?;
        read_fetch(&mut subscriber, handle).await
    }

    async fn joining_fetch(
        peers: &Peers,
        subscription: &Subscription,
        joining_start: u64,
    ) -> Result<(FetchHandle, Vec<Object>)> {
        let mut subscriber = peers.server.subscriber();
        let request =
            subscriber.fetch_relative_joining(subscription, joining_start, FetchOption::default());
        let handle = served(peers, request).await?;
        read_fetch(&mut subscriber, handle).await
    }

    async fn track_status(
        peers: &Peers,
        track_name: &TrackName,
    ) -> std::result::Result<
        crate::modules::moqt::control_plane::control_messages::messages::subscribe_ok::SubscribeOk,
        RequestFailure,
    > {
        let subscriber = peers.server.subscriber();
        let (status, ()) = within(async {
            tokio::join!(
                subscriber.track_status(NAMESPACE.clone(), track_name.clone(), vec![]),
                async {
                    let SessionEvent::TrackStatus(handler) = next_event(&peers.client).await else {
                        panic!("expected TRACK_STATUS from the relay");
                    };
                    peers.origin.answer_track_status(handler).await.unwrap();
                }
            )
        })
        .await;
        status
    }

    async fn end_track(peers: &Peers) -> crate::publish::PublishDoneHandler {
        let (ended, done) = within(async {
            tokio::join!(peers.origin.end_track(&NAMESPACE, &TRACK), async {
                let SessionEvent::PublishDone(done) = next_event(&peers.server).await else {
                    panic!("expected PUBLISH_DONE");
                };
                done
            })
        })
        .await;
        ended.unwrap();
        done
    }

    async fn late_publish_ok(
        peers: &Peers,
        handler: &crate::publish::PublishHandler,
    ) -> crate::publish::PublishDoneHandler {
        // draft-18 fails this write once the server has read the withdrawn
        // PUBLISH's reset and closed its half; PUBLISH_DONE arrives either way.
        if let Err(error) = handler.ok(128, FilterType::LargestObject, true).await {
            assert_eq!(peers.server.version(), Version::Draft18, "{error:?}");
            assert!(
                matches!(error, TransportSendError::ClosedStream),
                "{error:?}"
            );
        }
        let SessionEvent::PublishDone(done) = next_event(&peers.server).await else {
            panic!("expected PUBLISH_DONE");
        };
        done
    }

    async fn next_object(peers: &Peers, subscription: &Subscription) -> TrackObject {
        let mut reader = subscribed_track_reader(&peers.server, subscription).await;
        within(reader.next_object()).await.unwrap().unwrap()
    }

    async fn publish_accepted_as_asked(peers: &Peers) -> Subscription {
        let (published, accepted) = within(async {
            tokio::join!(
                peers.origin.publish(&peers.client, &NAMESPACE, &TRACK),
                async {
                    let SessionEvent::Publish(handler) = next_event(&peers.server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    let accepted = handler
                        .ok(128, FilterType::LargestObject, handler.forward)
                        .await
                        .unwrap();
                    handler.accept_data_receiver().await;
                    accepted
                }
            )
        })
        .await;
        published.unwrap();
        accepted
    }

    async fn update_forward(peers: &Peers, subscription: &Subscription, forward: bool) {
        let subscriber = peers.server.subscriber();
        let (updated, ()) = within(async {
            tokio::join!(subscriber.update_forward(subscription, forward), async {
                let event = next_event(&peers.client).await;
                assert!(matches!(event, SessionEvent::SubscribeUpdate(_)));
                peers.origin.handle(event).await;
            })
        })
        .await;
        updated.unwrap();
    }

    #[tokio::test]
    async fn a_priority_update_keeps_the_start_of_a_publish_accepted_after_a_new_group() {
        for version in DRAFTS {
            // Arrange: a group starts between the PUBLISH and its PUBLISH_OK
            let peers = origin_with_track("origin-update-keeps-start", RETENTION, version).await;
            write_one(&peers, GroupBoundary::Next).await;
            let (published, subscription) = within(async {
                tokio::join!(
                    peers.origin.publish(&peers.client, &NAMESPACE, &TRACK),
                    async {
                        let SessionEvent::Publish(handler) = next_event(&peers.server).await else {
                            panic!("expected PUBLISH from the client");
                        };
                        write_one(&peers, GroupBoundary::Next).await;
                        handler
                            .ok(128, FilterType::NextGroupStart, true)
                            .await
                            .unwrap()
                    }
                )
            })
            .await;
            published.unwrap();
            let subscriber = peers.server.subscriber();

            // Act
            let (updated, ()) = within(async {
                tokio::join!(subscriber.update_priority(&subscription, 1), async {
                    let event = next_event(&peers.client).await;
                    assert!(matches!(event, SessionEvent::SubscribeUpdate(_)));
                    peers.origin.handle(event).await;
                })
            })
            .await;
            let in_the_open_group = write_one(&peers, GroupBoundary::Within).await;
            let in_the_next_group = write_one(&peers, GroupBoundary::Next).await;

            // Assert
            updated.unwrap();
            assert_eq!(in_the_open_group, WriteOutcome::NotSent, "{version:?}");
            assert_eq!(
                in_the_next_group,
                sent(FIRST_GROUP_ID + 2, 0, true),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_forward_update_is_answered_with_the_largest_object_to_join_from() {
        for (name, filter_type) in [
            ("origin-update-largest", FilterType::LargestObject),
            ("origin-update-largest-next", FilterType::NextGroupStart),
        ] {
            // Arrange: two more objects are published while the subscription is
            // paused
            let peers = origin_with_track(name, RETENTION, Version::Draft18).await;
            write_objects(&peers, GroupBoundary::Next, 2).await;
            let subscription = subscribe(&peers, filter_type).await;
            update_forward(&peers, &subscription, false).await;
            write_objects(&peers, GroupBoundary::Within, 2).await;
            let subscriber = peers.server.subscriber();

            // Act
            let answered = within(subscriber.send_forward_update(&subscription, true))
                .await
                .unwrap();
            let (told, _) = within(async {
                tokio::join!(answered, async {
                    let event = next_event(&peers.client).await;
                    peers.origin.handle(event).await
                })
            })
            .await;
            let (_, fetched) = joining_fetch(&peers, &subscription, 0).await.unwrap();

            // Assert: draft-18 §10.2.11, §5.1
            assert_eq!(told.unwrap(), Some(location(FIRST_GROUP_ID, 3)), "{name}");
            assert_eq!(
                ids(&fetched),
                [0, 1, 2, 3].map(|id| (FIRST_GROUP_ID, id)),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn the_joining_location_stays_unless_an_update_resumes_and_tells_the_largest_object() {
        for (name, version, paused) in [
            ("origin-update-kept-forwarding", Version::Draft18, false),
            ("origin-update-kept-untold", Version::Draft14, true),
        ] {
            // Arrange: two more objects are published after the SUBSCRIBE
            let peers = origin_with_track(name, RETENTION, version).await;
            write_objects(&peers, GroupBoundary::Next, 2).await;
            let subscription = subscribe(&peers, FilterType::LargestObject).await;
            if paused {
                update_forward(&peers, &subscription, false).await;
            }
            write_objects(&peers, GroupBoundary::Within, 2).await;

            // Act
            update_forward(&peers, &subscription, true).await;
            let (_, fetched) = joining_fetch(&peers, &subscription, 0).await.unwrap();

            // Assert: draft-18 §5.1, the SUBSCRIBE_OK's Largest Object stays
            assert_eq!(ids(&fetched), [0, 1].map(|id| (FIRST_GROUP_ID, id)));
        }
    }

    #[tokio::test]
    async fn a_track_published_on_demand_is_sent_only_while_a_subscription_forwards() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-on-demand", RETENTION, version).await;
            let origin = &peers.origin;
            let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
            origin
                .publish_on_demand(&NAMESPACE, &TRACK, demand_sender)
                .await
                .unwrap();
            let accepted = publish_accepted_as_asked(&peers).await;

            // Act
            let before_update = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            update_forward(&peers, &accepted, true).await;
            let after_update = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
                .await
                .unwrap();
            let received = next_object(&peers, &accepted).await;

            // Assert
            let demand = |wanted| TrackDemand {
                track_name: TRACK.clone(),
                wanted,
            };
            assert_eq!(demand_receiver.try_recv(), Ok(demand(false)));
            assert_eq!(demand_receiver.try_recv(), Ok(demand(true)));
            assert_eq!(before_update, WriteOutcome::NotSent);
            assert_eq!(after_update, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(
                (received.group_id, received.object_id),
                (FIRST_GROUP_ID + 1, 0)
            );
        }
    }

    #[tokio::test]
    async fn an_ended_track_reports_no_demand_until_it_is_published_on_demand_again() {
        for version in DRAFTS {
            // Arrange: a subscription forwards the track published on demand
            let peers = origin_with_track("origin-ended-demand", RETENTION, version).await;
            let origin = &peers.origin;
            let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
            origin
                .publish_on_demand(&NAMESPACE, &TRACK, demand_sender.clone())
                .await
                .unwrap();
            let accepted = publish_accepted_as_asked(&peers).await;
            update_forward(&peers, &accepted, true).await;
            while demand_receiver.try_recv().is_ok() {}

            // Act: a SUBSCRIBE comes and goes on the ended track registered again, then another stays while it is published again
            end_track(&peers).await;
            origin
                .ensure_track(&NAMESPACE, &TRACK, FIRST_GROUP_ID, RETENTION)
                .await
                .unwrap();
            let early = subscribe(&peers, FilterType::LargestObject).await;
            unsubscribe(&peers, &early).await;
            let ended_reports = std::iter::from_fn(|| demand_receiver.try_recv().ok()).count();
            let subscribed = subscribe(&peers, FilterType::LargestObject).await;
            origin
                .publish_on_demand(&NAMESPACE, &TRACK, demand_sender)
                .await
                .unwrap();
            unsubscribe(&peers, &subscribed).await;

            // Assert: published again, the track reports its demand from the subscriptions it has
            let demand = |wanted| TrackDemand {
                track_name: TRACK.clone(),
                wanted,
            };
            assert_eq!(ended_reports, 0);
            assert_eq!(demand_receiver.try_recv(), Ok(demand(true)));
            assert_eq!(demand_receiver.try_recv(), Ok(demand(false)));
        }
    }

    #[tokio::test]
    async fn a_track_is_subscribed_while_a_peer_takes_its_publish_or_its_subscribe() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-subscribed", RETENTION, version).await;
            let subscribed = peers.origin.subscribed(&NAMESPACE, &TRACK).await;

            // Act
            let before_publish = *subscribed.borrow();
            let published = publish(&peers).await;
            let while_published = *subscribed.borrow();
            unsubscribe(&peers, &published).await;
            let after_unsubscribe = *subscribed.borrow();
            subscribe(&peers, FilterType::LargestObject).await;
            let while_subscribed = *subscribed.borrow();
            end_track(&peers).await;
            let after_end = *subscribed.borrow();

            // Assert
            assert_eq!(
                [
                    before_publish,
                    while_published,
                    after_unsubscribe,
                    while_subscribed,
                    after_end
                ],
                [false, true, false, true, false]
            );
        }
    }

    #[tokio::test]
    async fn a_track_asked_about_before_it_is_registered_counts_a_publish_in_forward_state_0() {
        for version in DRAFTS {
            // Arrange
            let (client, server) = connected_sessions("origin-subscribed-early", version).await;
            let peers = Peers {
                origin: OriginalPublisher::default(),
                client: Arc::new(client),
                server,
            };
            let subscribed = peers.origin.subscribed(&NAMESPACE, &TRACK).await;
            peers
                .origin
                .ensure_track(&NAMESPACE, &TRACK, FIRST_GROUP_ID, RETENTION)
                .await
                .unwrap();
            let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
            peers
                .origin
                .publish_on_demand(&NAMESPACE, &TRACK, demand_sender)
                .await
                .unwrap();

            // Act
            publish_accepted_as_asked(&peers).await;

            // Assert: the peer takes the track but wants none of its objects
            assert!(*subscribed.borrow());
            assert_eq!(
                demand_receiver.try_recv().map(|demand| demand.wanted),
                Ok(false)
            );
        }
    }

    #[tokio::test]
    async fn an_update_handled_before_publish_registers_its_request_is_applied() {
        for version in DRAFTS {
            // Arrange: the peer accepts the PUBLISH while `publish` is not polled
            let peers = origin_with_track("origin-early-update", RETENTION, version).await;
            let origin = &peers.origin;
            let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
            origin
                .publish_on_demand(&NAMESPACE, &TRACK, demand_sender)
                .await
                .unwrap();
            let mut published = pin!(origin.publish(&peers.client, &NAMESPACE, &TRACK));
            let handler = tokio::select! {
                _ = &mut published => panic!("publish returned before PUBLISH_OK"),
                event = peers.server.receive_event() => {
                    let Ok(SessionEvent::Publish(handler)) = event else {
                        panic!("expected PUBLISH from the client");
                    };
                    handler
                }
            };
            let accepted = handler
                .ok(128, FilterType::LargestObject, false)
                .await
                .unwrap();
            handler.accept_data_receiver().await;

            // Act
            let subscriber = peers.server.subscriber();
            let (updated, published) = within(async {
                tokio::join!(subscriber.update_forward(&accepted, true), async {
                    let event = next_event(&peers.client).await;
                    assert!(matches!(event, SessionEvent::SubscribeUpdate(_)));
                    let (_, published) = tokio::join!(origin.handle(event), &mut published);
                    published
                })
            })
            .await;

            // Assert
            updated.unwrap();
            published.unwrap();
            let demand = |wanted| TrackDemand {
                track_name: TRACK.clone(),
                wanted,
            };
            assert_eq!(demand_receiver.try_recv(), Ok(demand(false)));
            assert_eq!(demand_receiver.try_recv(), Ok(demand(true)));
        }
    }

    async fn receive_subgroup_with_object(
        streams: &mut DataReceiver,
    ) -> (StreamDataReceiver, Object) {
        let mut subgroup = within(next_subgroup(streams)).await;
        assert!(matches!(
            within(subgroup.receive()).await,
            Ok(Some(Subgroup::Header(_)))
        ));
        let Ok(Some(Subgroup::Object(object))) = within(subgroup.receive()).await else {
            panic!("expected an object on the subgroup stream");
        };
        (subgroup, object)
    }

    #[tokio::test]
    async fn a_subscription_back_in_forward_state_1_takes_its_group_up_past_what_it_missed() {
        for version in DRAFTS {
            // Arrange: the subscription is in the middle of a group
            let peers = origin_with_track("origin-forward-off", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut streams = data_receiver(&peers.server, &accepted).await;
            let write = |group, payload| origin.write(&NAMESPACE, &TRACK, plain(group, payload));
            let first = write(GroupBoundary::Next, b"a").await.unwrap();
            let (mut first_stream, received_a) = receive_subgroup_with_object(&mut streams).await;

            // Act
            update_forward(&peers, &accepted, false).await;
            let in_forward_state_0 = write(GroupBoundary::Within, b"b").await.unwrap();
            update_forward(&peers, &accepted, true).await;
            let same_group = write(GroupBoundary::Within, b"c").await.unwrap();
            let old_stream_after = within(first_stream.receive()).await;
            let (_rejoined_stream, received_c) = receive_subgroup_with_object(&mut streams).await;
            let next_group = write(GroupBoundary::Next, b"d").await.unwrap();
            let (_next_stream, received_d) = receive_subgroup_with_object(&mut streams).await;

            // Assert
            assert_eq!(first, sent(FIRST_GROUP_ID, 0, true));
            assert_eq!(in_forward_state_0, WriteOutcome::NotSent);
            assert_eq!(same_group, sent(FIRST_GROUP_ID, 2, false));
            assert_eq!(next_group, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(received_a.location, location(FIRST_GROUP_ID, 0));
            assert_eq!(received_a.payload, Bytes::from_static(b"a"));
            assert!(old_stream_after.is_err());
            assert_eq!(received_c.location, location(FIRST_GROUP_ID, 2));
            assert_eq!(received_c.payload, Bytes::from_static(b"c"));
            assert_eq!(received_d.location, location(FIRST_GROUP_ID + 1, 0));
            assert_eq!(received_d.payload, Bytes::from_static(b"d"));
        }
    }

    #[tokio::test]
    async fn a_group_started_in_forward_state_0_is_joined_when_forwarding_resumes_in_it() {
        for version in DRAFTS {
            // Arrange: the subscriber read the first object of a group that stays open
            let peers = origin_with_track("origin-forward-off-boundary", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut streams = data_receiver(&peers.server, &accepted).await;
            let write = |group, payload| origin.write(&NAMESPACE, &TRACK, plain(group, payload));
            write(GroupBoundary::Next, b"a").await.unwrap();
            let (mut left, _) = receive_subgroup_with_object(&mut streams).await;
            update_forward(&peers, &accepted, false).await;
            write(GroupBoundary::Next, b"b").await.unwrap();
            update_forward(&peers, &accepted, true).await;

            // Act
            let resumed = write(GroupBoundary::Within, b"c").await.unwrap();
            let after_leaving = within(left.receive()).await;
            assert_eq!(resumed, sent(FIRST_GROUP_ID + 1, 1, false));
            let (mut joined, received_c) = receive_subgroup_with_object(&mut streams).await;
            write(GroupBoundary::Within, b"d").await.unwrap();
            let received_d = within(joined.receive()).await;

            // Assert: the group left behind, sent in full, is finished
            assert!(
                matches!(
                    &after_leaving,
                    Ok(Some(Subgroup::Object(object))) if object.status == ObjectStatus::EndOfGroup
                ),
                "{version:?}: {after_leaving:?}"
            );
            assert_eq!(received_c.location, location(FIRST_GROUP_ID + 1, 1));
            assert_eq!(received_c.payload, Bytes::from_static(b"c"));
            let Ok(Some(Subgroup::Object(received_d))) = received_d else {
                panic!("expected an object on the joined stream, got {received_d:?}");
            };
            assert_eq!(received_d.location, location(FIRST_GROUP_ID + 1, 2));
        }
    }

    #[tokio::test]
    async fn only_groups_the_numbering_skipped_are_announced_as_a_prior_group_id_gap() {
        for version in DRAFTS {
            // Arrange: the subscription misses a group in Forward State 0
            let peers = origin_with_track("origin-prior-group-gap", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut streams = data_receiver(&peers.server, &accepted).await;
            let write = |group, payload| origin.write(&NAMESPACE, &TRACK, plain(group, payload));
            write(GroupBoundary::Next, b"a").await.unwrap();
            receive_subgroup_with_object(&mut streams).await;
            update_forward(&peers, &accepted, false).await;
            write(GroupBoundary::Next, b"b").await.unwrap();
            update_forward(&peers, &accepted, true).await;

            // Act
            write(GroupBoundary::Next, b"c").await.unwrap();
            let (_, after_missed) = receive_subgroup_with_object(&mut streams).await;
            write(GroupBoundary::At(FIRST_GROUP_ID + 5), b"d")
                .await
                .unwrap();
            let (_, after_skipped) = receive_subgroup_with_object(&mut streams).await;

            // Assert: the missed group exists; the two skipped ids never will
            assert_eq!(after_missed.location, location(FIRST_GROUP_ID + 2, 0));
            assert!(
                after_missed
                    .extension_headers
                    .prior_group_id_gap()
                    .is_empty()
            );
            assert_eq!(after_skipped.location, location(FIRST_GROUP_ID + 5, 0));
            assert_eq!(after_skipped.extension_headers.prior_group_id_gap(), [2]);
        }
    }

    #[tokio::test]
    async fn a_group_left_in_forward_state_0_is_reset_and_taken_up_on_a_new_stream() {
        for version in DRAFTS {
            // Arrange: the subscriber read the first object of a group that stays open
            let peers = origin_with_track("origin-forward-off-reset", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let write = |group, payload| origin.write(&NAMESPACE, &TRACK, plain(group, payload));
            write(GroupBoundary::Next, b"a").await.unwrap();
            let mut streams = data_receiver(&peers.server, &accepted).await;
            let mut left = within(next_subgroup(&mut streams)).await;
            assert!(matches!(
                within(left.receive()).await,
                Ok(Some(Subgroup::Header(_)))
            ));
            assert!(matches!(
                within(left.receive()).await,
                Ok(Some(Subgroup::Object(_)))
            ));

            // Act
            update_forward(&peers, &accepted, false).await;
            write(GroupBoundary::Within, b"b").await.unwrap();
            update_forward(&peers, &accepted, true).await;
            write(GroupBoundary::Within, b"c").await.unwrap();
            let after_leaving = within(left.receive()).await;
            let mut taken_up = within(next_subgroup(&mut streams)).await;
            let header = within(taken_up.receive()).await;
            let object = within(taken_up.receive()).await;

            // Assert: the left stream is reset rather than continued past the gap
            assert!(after_leaving.is_err(), "{after_leaving:?}");
            assert!(matches!(header, Ok(Some(Subgroup::Header(_)))));
            let Ok(Some(Subgroup::Object(object))) = object else {
                panic!("expected the object taken up, got {object:?}");
            };
            assert_eq!(object.location, location(FIRST_GROUP_ID, 2));
            assert_eq!(object.payload, Bytes::from_static(b"c"));
        }
    }

    #[tokio::test]
    async fn a_later_group_in_forward_state_0_finishes_the_group_sent_in_full() {
        for version in DRAFTS {
            // Arrange: the subscription pauses with the stream of a group open
            let peers =
                origin_with_track("origin-forward-off-next-group", RETENTION, version).await;
            let accepted = publish(&peers).await;
            write_one(&peers, GroupBoundary::Next).await;
            let mut streams = data_receiver(&peers.server, &accepted).await;
            let mut left = within(next_subgroup(&mut streams)).await;
            assert_eq!(next_object_id(&mut left).await, Some(0));
            for _ in 0..2 {
                write_one(&peers, GroupBoundary::Within).await;
            }
            update_forward(&peers, &accepted, false).await;

            // Act: nothing reads the stream until the later group was written
            write_one(&peers, GroupBoundary::Next).await;
            let received = [
                next_object_id(&mut left).await,
                next_object_id(&mut left).await,
            ];
            let end_of_group = within(left.receive()).await;
            let fin = within(left.receive()).await;

            // Assert
            assert_eq!(received, [Some(1), Some(2)], "{version:?}");
            assert!(
                matches!(
                    &end_of_group,
                    Ok(Some(Subgroup::Object(object))) if object.status == ObjectStatus::EndOfGroup
                ),
                "{version:?}: {end_of_group:?}"
            );
            assert!(matches!(fin, Ok(None)), "{version:?}: {fin:?}");
        }
    }

    #[tokio::test]
    async fn a_group_with_an_object_withheld_keeps_what_was_sent_past_the_next_group() {
        for version in DRAFTS {
            // Arrange: the subscription misses an object of the open group
            let peers = origin_with_track("origin-forward-off-withheld", RETENTION, version).await;
            let accepted = publish(&peers).await;
            write_one(&peers, GroupBoundary::Next).await;
            let mut streams = data_receiver(&peers.server, &accepted).await;
            let mut left = within(next_subgroup(&mut streams)).await;
            assert_eq!(next_object_id(&mut left).await, Some(0));
            for _ in 0..2 {
                write_one(&peers, GroupBoundary::Within).await;
            }
            update_forward(&peers, &accepted, false).await;
            write_one(&peers, GroupBoundary::Within).await;

            // Act
            write_one(&peers, GroupBoundary::Next).await;
            // A reset sent by then arrives before this round trip ends.
            fetch(
                &peers,
                &TRACK,
                location(FIRST_GROUP_ID, 0),
                location(FIRST_GROUP_ID + 1, 0),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();
            let received = [
                next_object_id(&mut left).await,
                next_object_id(&mut left).await,
            ];

            // Assert
            assert_eq!(received, [Some(1), Some(2)], "{version:?}");
        }
    }

    #[tokio::test]
    async fn write_caches_before_publish_and_sends_the_rest_of_the_group_after_it() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-publish", RETENTION, version).await;
            let origin = &peers.origin;

            // Act
            let before_publish = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            let accepted = publish(&peers).await;
            let mid_group = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            let received = next_object(&peers, &accepted).await;

            // Assert: the PUBLISH_OK's Largest Object filter starts after "a"
            assert_eq!(before_publish, WriteOutcome::NotSent);
            assert_eq!(mid_group, sent(FIRST_GROUP_ID, 1, false));
            assert_eq!(
                (received.group_id, received.object_id, received.payload),
                (FIRST_GROUP_ID, 1, Bytes::from_static(b"b"))
            );
            let (handle, cached) = fetch(
                &peers,
                &TRACK,
                location(FIRST_GROUP_ID, 0),
                location(FIRST_GROUP_ID + 1, 0),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();
            assert_eq!(ids(&cached), [(FIRST_GROUP_ID, 0), (FIRST_GROUP_ID, 1)]);
            assert_eq!(handle.end_location, location(FIRST_GROUP_ID, 2));
        }
    }

    #[tokio::test]
    async fn a_publish_accepted_from_the_next_group_skips_the_rest_of_the_current_one() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-publish-next-group", RETENTION, version).await;
            let origin = &peers.origin;
            origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            let (published, accepted) = within(async {
                tokio::join!(origin.publish(&peers.client, &NAMESPACE, &TRACK), async {
                    let SessionEvent::Publish(handler) = next_event(&peers.server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    let accepted = handler
                        .ok(128, FilterType::NextGroupStart, true)
                        .await
                        .unwrap();
                    handler.accept_data_receiver().await;
                    accepted
                })
            })
            .await;
            published.unwrap();

            // Act
            let mid_group = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            let next_group = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"c"))
                .await
                .unwrap();
            let received = next_object(&peers, &accepted).await;

            // Assert
            assert_eq!(mid_group, WriteOutcome::NotSent);
            assert_eq!(next_group, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(
                (received.group_id, received.object_id, received.payload),
                (FIRST_GROUP_ID + 1, 0, Bytes::from_static(b"c"))
            );
        }
    }

    #[tokio::test]
    async fn a_publish_reports_the_largest_location_written_before_it() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-publish-largest", RETENTION, version).await;
            let origin = &peers.origin;
            for (boundary, payload) in [(GroupBoundary::Next, b"a"), (GroupBoundary::Within, b"b")]
            {
                origin
                    .write(&NAMESPACE, &TRACK, plain(boundary, payload))
                    .await
                    .unwrap();
            }

            // Act
            let accepted = publish(&peers).await;

            // Assert
            assert_eq!(
                accepted.content_exists(),
                ContentExists::True {
                    location: location(FIRST_GROUP_ID, 1)
                }
            );
        }
    }

    #[tokio::test]
    async fn the_current_group_of_a_published_track_is_fetched() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-publish-fetch", RETENTION, version).await;
            let origin = &peers.origin;
            for (boundary, payload) in [(GroupBoundary::Next, b"a"), (GroupBoundary::Within, b"b")]
            {
                origin
                    .write(&NAMESPACE, &TRACK, plain(boundary, payload))
                    .await
                    .unwrap();
            }
            let accepted = publish(&peers).await;

            // Act
            let (_, fetched) = joining_fetch(&peers, &accepted, 0).await.unwrap();

            // Assert: a Joining FETCH cannot join a PUBLISH, so the group came
            // through a Standalone FETCH
            assert_eq!(ids(&fetched), [(FIRST_GROUP_ID, 0), (FIRST_GROUP_ID, 1)]);
        }
    }

    #[tokio::test]
    async fn a_publish_of_an_unwritten_track_reports_no_content() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-publish-empty", RETENTION, version).await;

            // Act
            let accepted = publish(&peers).await;

            // Assert
            assert_eq!(accepted.content_exists(), ContentExists::False);
        }
    }

    #[tokio::test]
    async fn a_write_does_not_wait_for_an_unanswered_publish() {
        // Arrange
        let peers =
            origin_with_track("origin-publish-unanswered", RETENTION, Version::Draft14).await;
        let origin = &peers.origin;

        // Act
        let (published, (written, accepted)) = within(async {
            tokio::join!(origin.publish(&peers.client, &NAMESPACE, &TRACK), async {
                let SessionEvent::Publish(handler) = next_event(&peers.server).await else {
                    panic!("expected PUBLISH from the client");
                };
                let written = origin
                    .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                    .await
                    .unwrap();
                let accepted = handler
                    .ok(128, FilterType::LargestObject, true)
                    .await
                    .unwrap();
                handler.accept_data_receiver().await;
                (written, accepted)
            })
        })
        .await;
        let next_group = origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
            .await
            .unwrap();
        let received = next_object(&peers, &accepted).await;

        // Assert: the write while PUBLISH_OK was pending is cached only
        published.unwrap();
        assert_eq!(written, WriteOutcome::NotSent);
        assert_eq!(next_group, sent(FIRST_GROUP_ID + 1, 0, true));
        assert_eq!(
            (received.group_id, received.payload),
            (FIRST_GROUP_ID + 1, Bytes::from_static(b"b"))
        );
    }

    #[tokio::test]
    async fn accepted_subscribe_never_expires() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-subscribe-expires", RETENTION, version).await;

            // Act
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;

            // Assert
            assert_eq!(subscription.expires(), Some(Duration::ZERO));
        }
    }

    #[tokio::test]
    async fn accepted_subscribe_starts_at_the_next_group_and_reports_the_largest_cached_object() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-subscribe", RETENTION, version).await;
            let origin = &peers.origin;
            origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();

            // Act
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            let mid_group = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            let next_group = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"c"))
                .await
                .unwrap();
            let received = next_object(&peers, &subscription).await;
            let status = track_status(&peers, &TRACK).await.unwrap();
            let unknown = track_status(&peers, &TrackName::from("other")).await;

            // Assert
            assert_eq!(
                subscription.content_exists(),
                ContentExists::True {
                    location: location(FIRST_GROUP_ID, 0)
                }
            );
            assert_eq!(mid_group, WriteOutcome::NotSent);
            assert_eq!(next_group, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(
                (received.group_id, received.object_id),
                (FIRST_GROUP_ID + 1, 0)
            );
            assert_eq!(
                status.content_exists,
                ContentExists::True {
                    location: location(FIRST_GROUP_ID + 1, 0)
                }
            );
            assert_eq!(rejection(unknown).code, RequestErrorCode::TrackDoesNotExist);
        }
    }

    #[tokio::test]
    async fn a_largest_object_subscribe_takes_the_rest_of_the_open_group() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-subscribe-largest", RETENTION, version).await;
            let origin = &peers.origin;
            origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();

            // Act
            let subscription = subscribe(&peers, FilterType::LargestObject).await;
            let mid_group = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            let received = next_object(&peers, &subscription).await;

            // Assert
            assert_eq!(mid_group, sent(FIRST_GROUP_ID, 1, false));
            assert_eq!(
                (received.group_id, received.object_id, received.payload),
                (FIRST_GROUP_ID, 1, Bytes::from_static(b"b"))
            );
        }
    }

    #[tokio::test]
    async fn an_absolute_start_subscribe_skips_what_precedes_its_start() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-subscribe-absolute", RETENTION, version).await;
            let origin = &peers.origin;
            let start = location(FIRST_GROUP_ID + 1, 1);

            // Act
            let subscription =
                subscribe(&peers, FilterType::AbsoluteStart { location: start }).await;
            let mut outcomes = Vec::new();
            for (group, payload) in [
                (GroupBoundary::Next, b"a" as &'static [u8]),
                (GroupBoundary::Next, b"b"),
                (GroupBoundary::Within, b"c"),
            ] {
                outcomes.push(
                    origin
                        .write(&NAMESPACE, &TRACK, plain(group, payload))
                        .await
                        .unwrap(),
                );
            }
            let received = next_object(&peers, &subscription).await;

            // Assert
            assert_eq!(
                outcomes,
                [
                    WriteOutcome::NotSent,
                    WriteOutcome::NotSent,
                    sent(FIRST_GROUP_ID + 1, 1, false)
                ]
            );
            assert_eq!(
                (received.group_id, received.object_id, received.payload),
                (FIRST_GROUP_ID + 1, 1, Bytes::from_static(b"c"))
            );
        }
    }

    async fn publish_filtered(peers: &Peers, filter_type: FilterType) -> Subscription {
        let (published, accepted) = within(async {
            tokio::join!(
                peers.origin.publish(&peers.client, &NAMESPACE, &TRACK),
                async {
                    let SessionEvent::Publish(handler) = next_event(&peers.server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    let accepted = handler.ok(128, filter_type, true).await.unwrap();
                    handler.accept_data_receiver().await;
                    accepted
                }
            )
        })
        .await;
        published.unwrap();
        accepted
    }

    async fn end_before_group(peers: &Peers, subscription: &Subscription, group_id: u64) {
        let subscriber = peers.server.subscriber();
        let (updated, ()) = within(async {
            tokio::join!(subscriber.end_before_group(subscription, group_id), async {
                let event = next_event(&peers.client).await;
                assert!(matches!(event, SessionEvent::SubscribeUpdate(_)));
                peers.origin.handle(event).await;
            })
        })
        .await;
        updated.unwrap();
    }

    async fn write_one(peers: &Peers, group: GroupBoundary) -> WriteOutcome {
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(group, b"x"))
            .await
            .unwrap()
    }

    async fn next_object_id(subgroup: &mut StreamDataReceiver) -> Option<u64> {
        loop {
            match within(subgroup.receive()).await.unwrap() {
                Some(Subgroup::Header(_)) => {}
                Some(Subgroup::Object(object)) => return Some(object.location.object_id),
                None => return None,
            }
        }
    }

    #[tokio::test]
    async fn no_group_past_the_end_group_is_sent_and_the_end_group_is_finished() {
        for version in DRAFTS {
            for published in [false, true] {
                // Arrange
                let peers = origin_with_track("origin-filter-end", RETENTION, version).await;
                let filter_type = FilterType::AbsoluteRange {
                    location: location(FIRST_GROUP_ID, 0),
                    end_group: FIRST_GROUP_ID,
                };
                let subscription = if published {
                    publish_filtered(&peers, filter_type).await
                } else {
                    subscribe(&peers, filter_type).await
                };
                let first = write_one(&peers, GroupBoundary::Next).await;
                let mut streams = data_receiver(&peers.server, &subscription).await;
                let mut subgroup = within(next_subgroup(&mut streams)).await;

                // Act
                let last = write_one(&peers, GroupBoundary::Within).await;
                let past_end = write_one(&peers, GroupBoundary::Next).await;

                // Assert: the stream ends after both objects of the end group
                assert_eq!(first, sent(FIRST_GROUP_ID, 0, true), "{version:?}");
                assert_eq!(last, sent(FIRST_GROUP_ID, 1, false), "{version:?}");
                assert_eq!(past_end, WriteOutcome::NotSent, "{version:?} {published}");
                let mut objects = 0;
                while next_object_id(&mut subgroup).await.is_some() {
                    objects += 1;
                }
                // The two objects and the End of Group status object
                assert_eq!(objects, 3, "{version:?}");
            }
        }
    }

    #[tokio::test]
    async fn no_datagram_past_the_end_group_is_sent() {
        for version in DRAFTS {
            for published in [false, true] {
                // Arrange
                let peers =
                    origin_with_track("origin-filter-end-datagram", RETENTION, version).await;
                peers
                    .origin
                    .set_delivery(&NAMESPACE, &TRACK, true)
                    .await
                    .unwrap();
                let filter_type = FilterType::AbsoluteRange {
                    location: location(FIRST_GROUP_ID, 0),
                    end_group: FIRST_GROUP_ID,
                };
                if published {
                    publish_filtered(&peers, filter_type).await;
                } else {
                    subscribe(&peers, filter_type).await;
                }

                // Act
                let inside = write_one(&peers, GroupBoundary::Next).await;
                let past_end = write_one(&peers, GroupBoundary::Next).await;

                // Assert
                assert_eq!(inside, sent(FIRST_GROUP_ID, 0, true), "{version:?}");
                assert_eq!(past_end, WriteOutcome::NotSent, "{version:?} {published}");
            }
        }
    }

    #[tokio::test]
    async fn an_update_that_brings_the_end_group_in_stops_the_groups_past_it() {
        for version in DRAFTS {
            for published in [false, true] {
                // Arrange
                let peers = origin_with_track("origin-update-end", RETENTION, version).await;
                let subscription = if published {
                    publish_filtered(&peers, FilterType::LargestObject).await
                } else {
                    subscribe(&peers, FilterType::LargestObject).await
                };

                // Act
                end_before_group(&peers, &subscription, FIRST_GROUP_ID + 1).await;
                let inside = write_one(&peers, GroupBoundary::Next).await;
                let past_end = write_one(&peers, GroupBoundary::Next).await;

                // Assert
                assert_eq!(inside, sent(FIRST_GROUP_ID, 0, true), "{version:?}");
                assert_eq!(past_end, WriteOutcome::NotSent, "{version:?} {published}");
            }
        }
    }

    #[tokio::test]
    async fn an_update_that_drops_the_open_group_resets_its_stream() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-update-end-open", RETENTION, version).await;
            let (subscription, mut streams, _first) = open_group_stream(&peers).await;
            write_one(&peers, GroupBoundary::Next).await;
            let mut open = within(next_subgroup(&mut streams)).await;
            assert_eq!(next_object_id(&mut open).await, Some(0));

            // Act
            end_before_group(&peers, &subscription, FIRST_GROUP_ID + 1).await;
            write_one(&peers, GroupBoundary::Within).await;

            // Assert: the stream is reset (receive errors), not finished
            assert!(within(open.receive()).await.is_err(), "{version:?}");
        }
    }

    #[tokio::test]
    async fn an_end_group_moved_in_and_out_again_goes_on_in_the_open_group() {
        // Arrange: draft-18 §10.9.1 lets an update widen the range
        let peers = origin_with_track("origin-end-in-and-out", RETENTION, Version::Draft18).await;
        let (subscription, mut streams, _first) = open_group_stream(&peers).await;
        write_one(&peers, GroupBoundary::Next).await;
        let mut open = within(next_subgroup(&mut streams)).await;
        assert_eq!(next_object_id(&mut open).await, Some(0));

        // Act
        end_before_group(&peers, &subscription, FIRST_GROUP_ID + 1).await;
        end_before_group(&peers, &subscription, FIRST_GROUP_ID + 3).await;
        let resumed = write_one(&peers, GroupBoundary::Within).await;
        let mut rejoined = within(next_subgroup(&mut streams)).await;

        // Assert: nothing of the group is lost
        assert_eq!(resumed, sent(FIRST_GROUP_ID + 1, 1, false));
        assert_eq!(next_object_id(&mut rejoined).await, Some(1));
    }

    #[tokio::test]
    async fn an_update_that_moves_the_end_group_out_resumes_later_groups() {
        // Arrange: draft-18 §10.9.1 lets an update widen the range
        let peers = origin_with_track("origin-update-end-out", RETENTION, Version::Draft18).await;
        let subscription = subscribe(&peers, FilterType::LargestObject).await;
        end_before_group(&peers, &subscription, FIRST_GROUP_ID + 1).await;
        write_one(&peers, GroupBoundary::Next).await;
        let withheld = write_one(&peers, GroupBoundary::Next).await;

        // Act
        end_before_group(&peers, &subscription, FIRST_GROUP_ID + 3).await;
        let resumed = write_one(&peers, GroupBoundary::Within).await;
        let next = write_one(&peers, GroupBoundary::Next).await;
        let past_end = write_one(&peers, GroupBoundary::Next).await;

        // Assert
        assert_eq!(withheld, WriteOutcome::NotSent);
        assert_eq!(resumed, sent(FIRST_GROUP_ID + 1, 1, false));
        assert_eq!(next, sent(FIRST_GROUP_ID + 2, 0, true));
        assert_eq!(past_end, WriteOutcome::NotSent);
    }

    #[tokio::test]
    async fn an_update_that_moves_the_start_on_skips_objects_of_the_open_group() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-update-start", RETENTION, version).await;
            let (subscription, mut streams, _first) = open_group_stream(&peers).await;
            let context = peers.client.context();
            let update = SubscribeUpdateHandler::new(
                context.clone(),
                &context.connection(),
                SubscribeUpdate {
                    request_id: subscription.request_id() + 2,
                    subscription_request_id: subscription.request_id(),
                    start_location: location(FIRST_GROUP_ID, 2),
                    end_group_plus_one: 0,
                    subscriber_priority: 128,
                    forward: true,
                    authorization_tokens: vec![],
                    delivery_timeout: None,
                    new_group_request: None,
                },
            );

            // Act
            peers
                .origin
                .handle(SessionEvent::SubscribeUpdate(update))
                .await;
            let skipped = write_one(&peers, GroupBoundary::Within).await;
            let resumed = write_one(&peers, GroupBoundary::Within).await;
            let mut rejoined = within(next_subgroup(&mut streams)).await;

            // Assert: the object keeps its ID on a new stream
            assert_eq!(skipped, WriteOutcome::NotSent, "{version:?}");
            assert_eq!(resumed, sent(FIRST_GROUP_ID, 2, false), "{version:?}");
            assert_eq!(next_object_id(&mut rejoined).await, Some(2), "{version:?}");
        }
    }

    async fn open_group_stream(peers: &Peers) -> (Subscription, DataReceiver, StreamDataReceiver) {
        let subscription = subscribe(peers, FilterType::NextGroupStart).await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        let mut streams = data_receiver(&peers.server, &subscription).await;
        let mut subgroup = within(next_subgroup(&mut streams)).await;
        assert!(matches!(
            within(subgroup.receive()).await,
            Ok(Some(Subgroup::Header(_)))
        ));
        (subscription, streams, subgroup)
    }

    #[tokio::test]
    async fn an_unsubscribe_resets_the_open_group_instead_of_finishing_it() {
        for version in DRAFTS {
            // Arrange: the subscriber reads the first object of a group that stays open
            let peers = origin_with_track("origin-release-reset", RETENTION, version).await;
            let (subscription, _streams, mut subgroup) = open_group_stream(&peers).await;
            assert!(matches!(
                within(subgroup.receive()).await,
                Ok(Some(Subgroup::Object(_)))
            ));

            // Act
            unsubscribe(&peers, &subscription).await;

            // Assert: the stream is reset (receive errors), not finished
            assert!(within(subgroup.receive()).await.is_err());
        }
    }

    #[tokio::test]
    async fn end_track_finishes_the_open_group_and_counts_every_stream_in_publish_done() {
        // Arrange: two groups were sent, the second one is still open
        let peers = origin_with_track("origin-end-track", RETENTION, Version::Draft14).await;
        let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
        let mut streams = None;
        let mut subgroups = Vec::new();
        for payload in [b"a" as &'static [u8], b"b"] {
            peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, payload))
                .await
                .unwrap();
            if streams.is_none() {
                streams = Some(data_receiver(&peers.server, &subscription).await);
            }
            let mut subgroup = within(next_subgroup(streams.as_mut().unwrap())).await;
            assert!(matches!(
                within(subgroup.receive()).await,
                Ok(Some(Subgroup::Header(_)))
            ));
            assert!(matches!(
                within(subgroup.receive()).await,
                Ok(Some(Subgroup::Object(_)))
            ));
            subgroups.push(subgroup);
        }

        // Act
        let done = end_track(&peers).await;
        let end_of_group = within(subgroups[1].receive()).await;
        let fin = within(subgroups[1].receive()).await;

        // Assert: the open group ends with End of Group and a FIN, not a reset
        assert_eq!(done.request_id(), subscription.request_id());
        assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
        assert_eq!(done.stream_count(), 2);
        assert!(
            matches!(&end_of_group, Ok(Some(Subgroup::Object(object))) if object.status == ObjectStatus::EndOfGroup),
            "{end_of_group:?}"
        );
        assert!(matches!(fin, Ok(None)), "{fin:?}");
    }

    #[tokio::test]
    async fn end_group_finishes_the_open_group_and_the_next_object_starts_a_new_one() {
        for version in DRAFTS {
            // Arrange: the subscriber reads the first object of an open group
            let peers = origin_with_track("origin-end-group", RETENTION, version).await;
            let (_, mut streams, mut subgroup) = open_group_stream(&peers).await;
            assert!(matches!(
                within(subgroup.receive()).await,
                Ok(Some(Subgroup::Object(_)))
            ));

            // Act: the group ends before any other object is written
            peers.origin.end_group(&NAMESPACE, &TRACK).await.unwrap();
            let end_of_group = within(subgroup.receive()).await;
            let fin = within(subgroup.receive()).await;
            peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
                .await
                .unwrap();
            let mut next = within(next_subgroup(&mut streams)).await;
            assert!(matches!(
                within(next.receive()).await,
                Ok(Some(Subgroup::Header(_)))
            ));
            let next_object = within(next.receive()).await;

            // Assert: the open group ends with End of Group and a FIN, and the next object opens a new group
            assert!(
                matches!(&end_of_group, Ok(Some(Subgroup::Object(object))) if object.status == ObjectStatus::EndOfGroup),
                "{end_of_group:?}"
            );
            assert!(matches!(fin, Ok(None)), "{fin:?}");
            assert!(
                matches!(
                    next_object,
                    Ok(Some(Subgroup::Object(ref object)))
                        if object.location
                            == location(FIRST_GROUP_ID + 1, 0)
                            && object.payload == Bytes::from_static(b"b")
                ),
                "{next_object:?}"
            );
        }
    }

    #[tokio::test]
    async fn end_group_closes_the_group_in_the_numbering_and_calling_it_twice_is_a_no_op() {
        for version in DRAFTS {
            // Arrange: the subscriber reads the first object of an open group
            let peers = origin_with_track("origin-end-group-close", RETENTION, version).await;
            let (_, mut streams, mut subgroup) = open_group_stream(&peers).await;
            assert!(matches!(
                within(subgroup.receive()).await,
                Ok(Some(Subgroup::Object(_)))
            ));

            // Act: the group ends twice, then objects are written within, at and after it
            peers.origin.end_group(&NAMESPACE, &TRACK).await.unwrap();
            peers.origin.end_group(&NAMESPACE, &TRACK).await.unwrap();
            let within_closed = peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            let at_closed = peers
                .origin
                .write(
                    &NAMESPACE,
                    &TRACK,
                    plain(GroupBoundary::At(FIRST_GROUP_ID), b"c"),
                )
                .await;
            let next = peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"d"))
                .await
                .unwrap();
            let end_of_group = within(subgroup.receive()).await;
            let fin = within(subgroup.receive()).await;
            let mut next_stream = within(next_subgroup(&mut streams)).await;
            assert!(matches!(
                within(next_stream.receive()).await,
                Ok(Some(Subgroup::Header(_)))
            ));
            let next_object = within(next_stream.receive()).await;

            // Assert: no object is placed in the ended group, and the next group starts after it
            assert_eq!(within_closed, WriteOutcome::NotSent);
            assert!(at_closed.is_err());
            assert_eq!(next, sent(FIRST_GROUP_ID + 1, 0, true));
            assert!(
                matches!(
                    &end_of_group,
                    Ok(Some(Subgroup::Object(object)))
                        if object.status == ObjectStatus::EndOfGroup
                            && object.location == location(FIRST_GROUP_ID, 1)
                ),
                "{end_of_group:?}"
            );
            assert!(matches!(fin, Ok(None)), "{fin:?}");
            assert!(
                matches!(
                    next_object,
                    Ok(Some(Subgroup::Object(ref object)))
                        if object.location == location(FIRST_GROUP_ID + 1, 0)
                            && object.payload == Bytes::from_static(b"d")
                ),
                "{next_object:?}"
            );
        }
    }

    #[tokio::test]
    async fn write_group_closes_its_group_in_the_numbering() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-write-group-close", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;

            // Act: a whole group is written, then objects are written within and at it
            let first = origin
                .write_group(&NAMESPACE, &TRACK, Bytes::from_static(b"g"))
                .await
                .unwrap();
            let within_closed = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"x"))
                .await
                .unwrap();
            let at_closed = origin
                .write(
                    &NAMESPACE,
                    &TRACK,
                    plain(GroupBoundary::At(FIRST_GROUP_ID), b"y"),
                )
                .await;
            let largest = track_status(&peers, &TRACK).await.unwrap().content_exists;
            let next = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"h"))
                .await
                .unwrap();
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            let received = [
                within(reader.next_object()).await.unwrap().unwrap(),
                within(reader.next_object()).await.unwrap().unwrap(),
            ];

            // Assert
            assert_eq!(first, sent(FIRST_GROUP_ID, 0, true));
            assert_eq!(within_closed, WriteOutcome::NotSent);
            assert!(at_closed.is_err());
            assert_eq!(
                largest,
                ContentExists::True {
                    location: location(FIRST_GROUP_ID, 0)
                }
            );
            assert_eq!(next, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(
                received
                    .iter()
                    .map(|object| ((object.group_id, object.object_id), object.payload.clone()))
                    .collect::<Vec<_>>(),
                [
                    ((FIRST_GROUP_ID, 0), Bytes::from_static(b"g")),
                    ((FIRST_GROUP_ID + 1, 0), Bytes::from_static(b"h")),
                ]
            );
        }
    }

    #[tokio::test]
    async fn write_transform_builds_with_the_location_and_priority_the_subscriber_receives() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-write-transform", RETENTION, version).await;
            let origin = &peers.origin;
            origin
                .set_publisher_priority(&NAMESPACE, &TRACK, 9)
                .await
                .unwrap();
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            let mut seen = None;

            // Act
            let outcome = origin
                .write_transform(
                    &NAMESPACE,
                    &TRACK,
                    GroupBoundary::Next,
                    |location, priority| {
                        seen = Some((location, priority));
                        Ok::<_, ()>((ExtensionHeaders::default(), Bytes::from_static(b"a")))
                    },
                )
                .await
                .unwrap();
            let received = within(reader.next_object()).await.unwrap().unwrap();

            // Assert
            assert_eq!(outcome, Ok(sent(FIRST_GROUP_ID, 0, true)));
            assert_eq!(seen, Some((location(FIRST_GROUP_ID, 0), 9)));
            assert_eq!(
                (
                    received.group_id,
                    received.object_id,
                    received.publisher_priority,
                    received.payload
                ),
                (FIRST_GROUP_ID, 0, 9, Bytes::from_static(b"a"))
            );
        }
    }

    #[tokio::test]
    async fn a_new_publisher_priority_applies_from_the_next_group() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-group-priority", RETENTION, version).await;
            let origin = &peers.origin;
            origin
                .set_publisher_priority(&NAMESPACE, &TRACK, 7)
                .await
                .unwrap();
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            let mut built = Vec::new();

            // Act: the priority changes within the open group, then a new group starts
            let mut write = async |boundary: GroupBoundary, payload: &'static [u8]| {
                origin
                    .write_transform(&NAMESPACE, &TRACK, boundary, |location, priority| {
                        built.push((location, priority));
                        Ok::<_, ()>((ExtensionHeaders::default(), Bytes::from_static(payload)))
                    })
                    .await
                    .unwrap()
                    .unwrap()
            };
            write(GroupBoundary::Next, b"a").await;
            origin
                .set_publisher_priority(&NAMESPACE, &TRACK, 9)
                .await
                .unwrap();
            write(GroupBoundary::Within, b"b").await;
            write(GroupBoundary::Next, b"c").await;
            let live = [
                within(reader.next_object()).await.unwrap().unwrap(),
                within(reader.next_object()).await.unwrap().unwrap(),
                within(reader.next_object()).await.unwrap().unwrap(),
            ];
            let (_, cached) = fetch(
                &peers,
                &TRACK,
                location(FIRST_GROUP_ID, 0),
                location(FIRST_GROUP_ID + 2, 0),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();

            // Assert: build, live headers and FETCH all see 7, 7, 9
            assert_eq!(
                built,
                [
                    (location(FIRST_GROUP_ID, 0), 7),
                    (location(FIRST_GROUP_ID, 1), 7),
                    (location(FIRST_GROUP_ID + 1, 0), 9),
                ],
                "{version:?}"
            );
            assert_eq!(
                live.iter()
                    .map(|object| object.publisher_priority)
                    .collect::<Vec<_>>(),
                [7, 7, 9],
                "{version:?}"
            );
            assert_eq!(
                cached
                    .iter()
                    .map(|object| object.publisher_priority)
                    .collect::<Vec<_>>(),
                [7, 7, 9],
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_write_transform_leaves_the_numbering_and_cache_untouched() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-write-transform-fail", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            within(reader.next_object()).await.unwrap().unwrap();

            // Act: a build fails within the group, then the next one succeeds
            let failed = origin
                .write_transform(&NAMESPACE, &TRACK, GroupBoundary::Within, |location, _| {
                    Err::<(ExtensionHeaders, Bytes), _>(location)
                })
                .await
                .unwrap();
            let next = origin
                .write_transform(&NAMESPACE, &TRACK, GroupBoundary::Within, |location, _| {
                    Ok::<_, ()>((
                        ExtensionHeaders::default(),
                        Bytes::from(format!("{},{}", location.group_id, location.object_id)),
                    ))
                })
                .await
                .unwrap();
            let received = within(reader.next_object()).await.unwrap().unwrap();
            let (_, cached) = fetch(
                &peers,
                &TRACK,
                location(FIRST_GROUP_ID, 0),
                location(FIRST_GROUP_ID + 1, 0),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();

            // Assert
            assert_eq!(failed, Err(location(FIRST_GROUP_ID, 1)));
            assert_eq!(next, Ok(sent(FIRST_GROUP_ID, 1, false)));
            assert_eq!((received.group_id, received.object_id), (FIRST_GROUP_ID, 1));
            assert_eq!(
                received.payload,
                Bytes::from(format!("{},{}", FIRST_GROUP_ID, 1))
            );
            assert_eq!(ids(&cached), [(FIRST_GROUP_ID, 0), (FIRST_GROUP_ID, 1)]);
        }
    }

    #[tokio::test]
    async fn a_mismatched_extension_header_is_refused_before_numbering_and_caching() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-header-kind-fail", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            within(reader.next_object()).await.unwrap().unwrap();

            // Act: an odd ID with a varint value, and an odd ID with 65,536 bytes, are refused
            let wrong_kind = origin
                .write(
                    &NAMESPACE,
                    &TRACK,
                    OutgoingObject {
                        group: GroupBoundary::Within,
                        extension_headers: ExtensionHeaders::new(vec![KeyValuePair {
                            key: 0x0D,
                            value: VariantType::Even(5),
                        }]),
                        payload: Bytes::from_static(b"bad"),
                    },
                )
                .await;
            let too_long = origin
                .write(
                    &NAMESPACE,
                    &TRACK,
                    OutgoingObject {
                        group: GroupBoundary::Within,
                        extension_headers: ExtensionHeaders::new(vec![KeyValuePair {
                            key: 0x0D,
                            value: VariantType::Odd(Bytes::from(vec![0; 65_536])),
                        }]),
                        payload: Bytes::from_static(b"long"),
                    },
                )
                .await;
            let next = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"next"))
                .await
                .unwrap();
            let received = within(reader.next_object()).await.unwrap().unwrap();
            let (_, cached) = fetch(
                &peers,
                &TRACK,
                location(FIRST_GROUP_ID, 0),
                location(FIRST_GROUP_ID + 1, 0),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();

            // Assert: both are refused and the next write takes the refused objects' Location
            assert!(wrong_kind.is_err(), "{version:?}: {wrong_kind:?}");
            assert!(too_long.is_err(), "{version:?}: {too_long:?}");
            assert_eq!(next, sent(FIRST_GROUP_ID, 1, false));
            assert_eq!((received.group_id, received.object_id), (FIRST_GROUP_ID, 1));
            assert_eq!(received.payload, Bytes::from_static(b"next"));
            assert_eq!(ids(&cached), [(FIRST_GROUP_ID, 0), (FIRST_GROUP_ID, 1)]);
        }
    }

    #[tokio::test]
    async fn write_group_transform_sends_the_built_extension_headers_on_the_group_object() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-write-group-transform", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            let extension_headers = ExtensionHeaders::new(vec![KeyValuePair {
                key: 0x10,
                value: VariantType::Even(42),
            }]);

            // Act
            let outcome = origin
                .write_group_transform(&NAMESPACE, &TRACK, |_, _| {
                    Ok::<_, ()>((extension_headers.clone(), Bytes::from_static(b"g")))
                })
                .await
                .unwrap();
            let received = within(reader.next_object()).await.unwrap().unwrap();

            // Assert
            assert_eq!(outcome, Ok(sent(FIRST_GROUP_ID, 0, true)));
            assert_eq!(received.payload, Bytes::from_static(b"g"));
            assert_eq!(received.extension_headers, extension_headers);
        }
    }

    #[tokio::test]
    async fn end_group_skips_forward_state_0_outlets_and_closes_the_group_in_the_numbering() {
        for version in DRAFTS {
            // Arrange: a published track whose peer takes it in Forward State 0
            let peers = origin_with_track("origin-end-group-forward-0", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish_accepted_as_asked(&peers).await;
            update_forward(&peers, &accepted, false).await;

            // Act: the first group is written while not forwarded, ended, then forwarded again
            let before = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            origin.end_group(&NAMESPACE, &TRACK).await.unwrap();
            let within_closed = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            update_forward(&peers, &accepted, true).await;
            let next = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"c"))
                .await
                .unwrap();
            let received = next_object(&peers, &accepted).await;

            // Assert: nothing was sent for the ended group, and the next object opens the next group
            assert_eq!(before, WriteOutcome::NotSent);
            assert_eq!(within_closed, WriteOutcome::NotSent);
            assert_eq!(next, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(
                ((received.group_id, received.object_id), received.payload),
                ((FIRST_GROUP_ID + 1, 0), Bytes::from_static(b"c"))
            );
        }
    }

    #[tokio::test]
    async fn end_group_is_a_no_op_for_a_datagram_track() {
        for version in DRAFTS {
            // Arrange: a datagram track with a subscription
            let peers = origin_with_track("origin-end-group-datagrams", RETENTION, version).await;
            let origin = &peers.origin;
            origin.set_delivery(&NAMESPACE, &TRACK, true).await.unwrap();
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            let mut receiver = data_receiver(&peers.server, &subscription).await;
            origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            let first = within(next_datagram(&mut receiver)).await;

            // Act: ending the group leaves the datagram track's numbering open
            origin.end_group(&NAMESPACE, &TRACK).await.unwrap();
            let second = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            let received = within(next_datagram(&mut receiver)).await;

            // Assert: the next datagram is another object of the same group, not an End of Group
            assert_eq!(first.payload, Bytes::from_static(b"a"));
            assert_eq!(second, sent(FIRST_GROUP_ID, 1, false));
            assert_eq!(
                (received.location, received.status, received.payload),
                (
                    location(FIRST_GROUP_ID, 1),
                    ObjectStatus::Normal,
                    Bytes::from_static(b"b")
                )
            );
        }
    }

    #[tokio::test]
    async fn end_track_after_the_subscriber_closes_its_session_succeeds() {
        for version in DRAFTS {
            // Arrange: the only subscriber closes its session while a group is open
            let peers = origin_with_track("origin-end-closed", RETENTION, version).await;
            let (_subscription, _streams, _subgroup) = open_group_stream(&peers).await;
            peers.server.close().await;
            receive_disconnected(&peers.client).await.unwrap();

            // Act
            let ended = within(peers.origin.end_track(&NAMESPACE, &TRACK)).await;

            // Assert
            assert!(ended.is_ok(), "{ended:?}");
        }
    }

    #[tokio::test]
    async fn end_track_after_a_subscribe_is_unsubscribed_but_not_released_succeeds() {
        for version in DRAFTS {
            // Arrange: the session took the UNSUBSCRIBE before the origin released it
            let peers = origin_with_track("origin-end-unsubscribed", RETENTION, version).await;
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            let _unsubscribe = unsubscribe_unreleased(&peers, &subscription).await;

            // Act
            let ended = within(peers.origin.end_track(&NAMESPACE, &TRACK)).await;

            // Assert
            assert!(ended.is_ok(), "{version:?}: {ended:?}");
        }
    }

    #[tokio::test]
    async fn end_track_after_a_publish_is_unsubscribed_but_not_released_succeeds() {
        for version in DRAFTS {
            // Arrange: the session took the UNSUBSCRIBE before the origin released it
            let peers =
                origin_with_track("origin-end-unsubscribed-publish", RETENTION, version).await;
            let accepted = publish(&peers).await;
            let _unsubscribe = unsubscribe_unreleased(&peers, &accepted).await;

            // Act
            let ended = within(peers.origin.end_track(&NAMESPACE, &TRACK)).await;

            // Assert
            assert!(ended.is_ok(), "{version:?}: {ended:?}");
        }
    }

    #[tokio::test]
    async fn a_dropped_session_whose_publish_was_released_is_freed_before_end_track() {
        for version in DRAFTS {
            // Arrange: the track keeps the released PUBLISH as an outlet
            let peers = origin_with_track("origin-released-freed", RETENTION, version).await;
            let accepted = publish(&peers).await;
            unsubscribe(&peers, &accepted).await;
            let context = Arc::downgrade(peers.client.context());
            let Peers { origin, client, .. } = peers;

            // Act
            drop(client);

            // Assert: freed while the track still keeps the released outlet
            within(async {
                while context.strong_count() > 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert_eq!(
                origin.state.lock().await.tracks[&track_key(&NAMESPACE, &TRACK)]
                    .outlets
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn a_datagram_track_sends_each_object_in_a_datagram_and_counts_no_stream() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-datagrams", RETENTION, version).await;
            peers
                .origin
                .set_delivery(&NAMESPACE, &TRACK, true)
                .await
                .unwrap();
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            let mut reader = subscribed_track_reader(&peers.server, &subscription).await;

            // Act
            let first = peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            let second = peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                .await
                .unwrap();
            let received = [
                within(reader.next_object()).await.unwrap().unwrap(),
                within(reader.next_object()).await.unwrap().unwrap(),
            ];
            let done = end_track(&peers).await;

            // Assert: draft-14 §9.12 sets Stream Count to 0 for a datagram track
            assert_eq!(first, sent(FIRST_GROUP_ID, 0, true));
            assert_eq!(second, sent(FIRST_GROUP_ID, 1, false));
            assert_eq!(
                received
                    .iter()
                    .map(|object| (object.object_id, object.forwarding, object.payload.clone()))
                    .collect::<Vec<_>>(),
                vec![
                    (0, ForwardingPreference::Datagram, Bytes::from_static(b"a")),
                    (1, ForwardingPreference::Datagram, Bytes::from_static(b"b")),
                ]
            );
            assert_eq!(done.stream_count(), 0);
        }
    }

    #[tokio::test]
    async fn a_fetch_returns_the_forwarding_preference_of_the_track() {
        for version in DRAFTS {
            for datagrams in [false, true] {
                // Arrange
                let peers = origin_with_track("origin-fetch-forwarding", RETENTION, version).await;
                peers
                    .origin
                    .set_delivery(&NAMESPACE, &TRACK, datagrams)
                    .await
                    .unwrap();
                for (boundary, payload) in
                    [(GroupBoundary::Next, b"a"), (GroupBoundary::Within, b"b")]
                {
                    peers
                        .origin
                        .write(&NAMESPACE, &TRACK, plain(boundary, payload))
                        .await
                        .unwrap();
                }

                // Act
                let (_, fetched) = fetch(
                    &peers,
                    &TRACK,
                    location(FIRST_GROUP_ID, 0),
                    location(FIRST_GROUP_ID + 1, 0),
                    GroupOrder::Ascending,
                )
                .await
                .unwrap();

                // Assert: draft-18 §11.4.4.1 marks a datagram object; draft-14
                // §10.4.4 sends its Object ID as the Subgroup ID.
                let expected = [0, 1].map(|object_id| match (datagrams, version) {
                    (true, Version::Draft18) => ForwardingPreference::Datagram,
                    (true, Version::Draft14) => ForwardingPreference::Subgroup {
                        subgroup_id: object_id,
                    },
                    (false, _) => ForwardingPreference::Subgroup { subgroup_id: 0 },
                });
                let forwarding: Vec<_> = fetched.iter().map(|object| object.forwarding).collect();
                assert_eq!(forwarding, expected, "{version:?}, datagrams: {datagrams}");
            }
        }
    }

    #[tokio::test]
    async fn a_datagram_track_is_sent_only_while_a_subscription_forwards() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-datagram-forward", RETENTION, version).await;
            let origin = &peers.origin;
            origin.set_delivery(&NAMESPACE, &TRACK, true).await.unwrap();
            let (demand_sender, _demand_receiver) = mpsc::unbounded_channel();
            origin
                .publish_on_demand(&NAMESPACE, &TRACK, demand_sender)
                .await
                .unwrap();
            let accepted = publish_accepted_as_asked(&peers).await;

            // Act
            let before_update = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            update_forward(&peers, &accepted, true).await;
            let after_update = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
                .await
                .unwrap();
            let received = next_object(&peers, &accepted).await;

            // Assert
            assert_eq!(before_update, WriteOutcome::NotSent);
            assert_eq!(after_update, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(received.forwarding, ForwardingPreference::Datagram);
            assert_eq!(received.payload, Bytes::from_static(b"b"));
        }
    }

    #[tokio::test]
    async fn a_track_s_publisher_priority_is_on_its_subgroups_and_datagrams() {
        for version in DRAFTS {
            for datagrams in [false, true] {
                // Arrange
                let peers = origin_with_track("origin-priority", RETENTION, version).await;
                peers
                    .origin
                    .set_publisher_priority(&NAMESPACE, &TRACK, 7)
                    .await
                    .unwrap();
                if datagrams {
                    peers
                        .origin
                        .set_delivery(&NAMESPACE, &TRACK, true)
                        .await
                        .unwrap();
                }
                let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
                let mut receiver = data_receiver(&peers.server, &subscription).await;

                // Act
                peers
                    .origin
                    .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                    .await
                    .unwrap();
                let priority = if datagrams {
                    within(next_datagram(&mut receiver))
                        .await
                        .publisher_priority
                } else {
                    let mut stream = within(next_subgroup(&mut receiver)).await;
                    let Some(Subgroup::Header(header)) = within(stream.receive()).await.unwrap()
                    else {
                        panic!("expected a subgroup header");
                    };
                    header.publisher_priority
                };

                // Assert
                assert_eq!(priority, 7, "{version:?}, datagrams: {datagrams}");
            }
        }
    }

    #[tokio::test]
    async fn an_ended_datagram_track_asked_for_datagrams_again_still_sends_datagrams() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-datagrams-again", RETENTION, version).await;
            peers
                .origin
                .set_delivery(&NAMESPACE, &TRACK, true)
                .await
                .unwrap();
            peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            peers.origin.end_track(&NAMESPACE, &TRACK).await.unwrap();
            peers
                .origin
                .ensure_track(&NAMESPACE, &TRACK, FIRST_GROUP_ID, RETENTION)
                .await
                .unwrap();

            // Act
            let again = peers.origin.set_delivery(&NAMESPACE, &TRACK, true).await;
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            let mut receiver = data_receiver(&peers.server, &subscription).await;
            peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
                .await
                .unwrap();
            let object = within(next_datagram(&mut receiver)).await;

            // Assert
            again.unwrap();
            assert_eq!(object.forwarding, ForwardingPreference::Datagram);
            assert_eq!(object.payload, Bytes::from_static(b"b"));
        }
    }

    #[tokio::test]
    async fn a_datagram_track_that_sent_an_object_cannot_switch_to_streams() {
        // Arrange
        let peers = origin_with_track("origin-stream-switch", RETENTION, Version::Draft14).await;
        peers
            .origin
            .set_delivery(&NAMESPACE, &TRACK, true)
            .await
            .unwrap();
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();

        // Act
        let switched = peers.origin.set_delivery(&NAMESPACE, &TRACK, false).await;

        // Assert: draft-14 §10 gives a track one forwarding preference
        let error = switched.unwrap_err();
        assert!(
            matches!(
                error,
                PublishTrackError::OtherDelivery { datagram: true, .. }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_stream_track_that_sent_an_object_cannot_switch_to_datagrams() {
        // Arrange
        let peers = origin_with_track("origin-datagram-switch", RETENTION, Version::Draft14).await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();

        // Act
        let switched = peers.origin.set_delivery(&NAMESPACE, &TRACK, true).await;

        // Assert: draft-14 §10 gives a track one forwarding preference
        let error = switched.unwrap_err();
        assert!(
            matches!(
                error,
                PublishTrackError::OtherDelivery {
                    datagram: false,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_track_without_an_object_switches_its_delivery() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-delivery-switch", RETENTION, version).await;
            peers
                .origin
                .set_delivery(&NAMESPACE, &TRACK, true)
                .await
                .unwrap();

            // Act
            let switched = peers.origin.set_delivery(&NAMESPACE, &TRACK, false).await;
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            let mut receiver = data_receiver(&peers.server, &subscription).await;
            peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            let mut stream = within(next_subgroup(&mut receiver)).await;
            let header = within(stream.receive()).await.unwrap();

            // Assert
            switched.unwrap();
            assert!(
                matches!(header, Some(Subgroup::Header(_))),
                "{version:?}: {header:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_ended_track_is_published_again_and_continues_its_group_ids() {
        // Arrange
        let peers =
            origin_with_track("origin-end-track-republish", RETENTION, Version::Draft14).await;
        publish(&peers).await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        let done = end_track(&peers).await;

        // Act
        let while_ended = peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
            .await
            .unwrap();
        let accepted = publish(&peers).await;
        let after = peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"c"))
            .await
            .unwrap();
        let received = next_object(&peers, &accepted).await;

        // Assert
        assert_eq!(done.stream_count(), 1);
        assert_eq!(while_ended, WriteOutcome::NotSent);
        assert_eq!(after, sent(FIRST_GROUP_ID + 2, 0, true));
        assert_eq!(
            (received.group_id, received.payload),
            (FIRST_GROUP_ID + 2, Bytes::from_static(b"c"))
        );
    }

    #[tokio::test]
    async fn a_track_ended_while_its_publish_awaits_publish_ok_withdraws_the_publish() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-end-track-publishing", RETENTION, version).await;
            let origin = &peers.origin;

            // Act
            let (published, (handler, ended)) = within(async {
                tokio::join!(origin.publish(&peers.client, &NAMESPACE, &TRACK), async {
                    let SessionEvent::Publish(handler) = next_event(&peers.server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    (handler, origin.end_track(&NAMESPACE, &TRACK).await)
                })
            })
            .await;
            let done = within(late_publish_ok(&peers, &handler)).await;

            // Assert
            assert!(published.is_err(), "{version:?}");
            ended.unwrap();
            assert_eq!(done.request_id(), handler.request_id);
            assert_eq!(done.status_code(), PublishDoneCode::InternalError);
            assert!(!origin.is_serving(&peers.client).await);
        }
    }

    #[tokio::test]
    async fn a_track_ended_while_a_publish_waits_behind_another_withdraws_both() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-end-track-queued", RETENTION, version).await;
            let origin = &peers.origin;

            // Act: the second PUBLISH waits its turn while the first is unanswered
            let (first, queued, ended) = within(async {
                tokio::join!(
                    origin.publish(&peers.client, &NAMESPACE, &TRACK),
                    origin.publish(&peers.client, &NAMESPACE, &TRACK),
                    async {
                        let SessionEvent::Publish(_unanswered) = next_event(&peers.server).await
                        else {
                            panic!("expected PUBLISH from the client");
                        };
                        origin.end_track(&NAMESPACE, &TRACK).await
                    }
                )
            })
            .await;

            // Assert
            assert!(first.is_err(), "{version:?}");
            assert!(queued.is_err(), "{version:?}");
            ended.unwrap();
        }
    }

    #[tokio::test]
    async fn a_withdrawn_publish_fails_and_the_track_is_published_again() {
        for version in DRAFTS {
            // Arrange: the peer leaves the first PUBLISH unanswered
            let peers = origin_with_track("origin-withdraw-publish", RETENTION, version).await;
            let origin = &peers.origin;

            // Act
            let (withdrawn, handler) = within(async {
                tokio::join!(origin.publish(&peers.client, &NAMESPACE, &TRACK), async {
                    let SessionEvent::Publish(handler) = next_event(&peers.server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    origin.withdraw_publish(&NAMESPACE, &TRACK).await;
                    handler
                })
            })
            .await;
            let done = within(late_publish_ok(&peers, &handler)).await;
            let accepted = within(publish_accepted_as_asked(&peers)).await;

            // Assert
            assert!(withdrawn.is_err(), "{version:?}");
            assert_eq!(done.request_id(), handler.request_id);
            assert_eq!(done.status_code(), PublishDoneCode::InternalError);
            assert_ne!(accepted.request_id(), handler.request_id);
        }
    }

    #[tokio::test]
    async fn a_subgroup_the_subscriber_stops_is_reported_and_the_track_resumes_at_the_next_group() {
        for version in DRAFTS {
            // Arrange: the subscriber has the header of an open group's stream
            let peers = origin_with_track("origin-stop-sending", RETENTION, version).await;
            let origin = &peers.origin;
            let (_subscription, mut streams, stopped) = open_group_stream(&peers).await;

            // Act: dropping the stream sends STOP_SENDING; writes go on until it arrives
            drop(stopped);
            let outcome = within(async {
                loop {
                    let outcome = origin
                        .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
                        .await
                        .unwrap();
                    if !matches!(outcome, WriteOutcome::Sent(_)) {
                        return outcome;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let within_stopped = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"c"))
                .await
                .unwrap();
            let next_group = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"d"))
                .await
                .unwrap();
            let mut resumed = within(next_subgroup(&mut streams)).await;
            let header = within(resumed.receive()).await;
            let object = within(resumed.receive()).await;

            // Assert: the stopped group gets nothing more; the next one is delivered
            assert!(matches!(outcome, WriteOutcome::Stopped(_)), "{outcome:?}");
            assert_eq!(within_stopped, WriteOutcome::NotSent);
            assert_eq!(next_group, sent(FIRST_GROUP_ID + 1, 0, true));
            assert!(matches!(header, Ok(Some(Subgroup::Header(_)))));
            let Ok(Some(Subgroup::Object(object))) = object else {
                panic!("expected an object of the next group, got {object:?}");
            };
            assert_eq!(object.location, location(FIRST_GROUP_ID + 1, 0));
            assert_eq!(object.payload, Bytes::from_static(b"d"));
        }
    }

    #[tokio::test]
    async fn a_write_whose_only_send_fails_other_than_by_stop_sending_is_an_error() {
        for version in DRAFTS {
            // Arrange: the only subscriber closes its session
            let peers = origin_with_track("origin-send-failure", RETENTION, version).await;
            let origin = &peers.origin;
            let _accepted = publish(&peers).await;
            peers.server.close().await;

            // Act: writes go on until the closed connection fails a send
            let result = within(async {
                loop {
                    let result = origin
                        .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                        .await;
                    if !matches!(result, Ok(WriteOutcome::Sent(_))) {
                        return result;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;

            // Assert
            assert!(result.is_err(), "{result:?}");
        }
    }

    #[tokio::test]
    async fn fetch_is_served_from_the_cache_in_the_requested_group_order() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-fetch", RETENTION, version).await;
            let origin = &peers.origin;
            for (group, payload) in [
                (GroupBoundary::Next, b"a" as &[u8]),
                (GroupBoundary::Within, b"b"),
                (GroupBoundary::Next, b"c"),
                (GroupBoundary::Within, b"d"),
                (GroupBoundary::Within, b"e"),
                (GroupBoundary::Next, b"f"),
            ] {
                origin
                    .write(&NAMESPACE, &TRACK, plain(group, payload))
                    .await
                    .unwrap();
            }
            origin
                .ensure_track(
                    &NAMESPACE,
                    &TrackName::from("empty"),
                    FIRST_GROUP_ID,
                    RETENTION,
                )
                .await
                .unwrap();

            // Act
            let (ascending, ascending_objects) = fetch(
                &peers,
                &TRACK,
                location(7, 1),
                location(8, 2),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();
            let (descending, descending_objects) = fetch(
                &peers,
                &TRACK,
                location(7, 0),
                location(10, 0),
                GroupOrder::Descending,
            )
            .await
            .unwrap();
            let unknown = fetch(
                &peers,
                &TrackName::from("other"),
                location(7, 0),
                location(8, 0),
                GroupOrder::Ascending,
            )
            .await;
            let empty = fetch(
                &peers,
                &TrackName::from("empty"),
                location(7, 0),
                location(8, 0),
                GroupOrder::Ascending,
            )
            .await;
            let invalid = fetch(
                &peers,
                &TRACK,
                location(9, 1),
                location(10, 0),
                GroupOrder::Ascending,
            )
            .await;

            // Assert
            assert_eq!(ids(&ascending_objects), [(7, 1), (8, 0), (8, 1)]);
            assert_eq!(ascending.end_location, location(8, 2));
            assert_eq!(
                ids(&descending_objects),
                [(9, 0), (8, 0), (8, 1), (8, 2), (7, 0), (7, 1)]
            );
            assert_eq!(descending.end_location, location(9, 1));
            assert_eq!(rejection(unknown).code, RequestErrorCode::TrackDoesNotExist);
            let no_objects = match version {
                Version::Draft14 => RequestErrorCode::NoObjects,
                Version::Draft18 => RequestErrorCode::InvalidRange,
            };
            assert_eq!(rejection(empty).code, no_objects);
            assert_eq!(rejection(invalid).code, RequestErrorCode::InvalidRange);
        }
    }

    #[tokio::test]
    async fn an_idle_track_serves_no_object_past_its_retention_and_keeps_its_numbering() {
        // Arrange
        let retention = Duration::from_millis(50);
        let peers = origin_with_track(
            "origin-idle-expiry",
            Retention::For(retention),
            Version::Draft14,
        )
        .await;
        let origin = &peers.origin;
        origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;

        // Act
        let reclaimed = origin.state.lock().await.tracks[&track_key(&NAMESPACE, &TRACK)]
            .cache
            .is_empty();
        let expired = fetch(
            &peers,
            &TRACK,
            location(FIRST_GROUP_ID, 0),
            location(FIRST_GROUP_ID, 0),
            GroupOrder::Ascending,
        )
        .await;
        let next = origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
            .await
            .unwrap();

        // Assert: the cache is gone without a read, and the numbering goes on
        assert!(reclaimed);
        assert_eq!(rejection(expired).code, RequestErrorCode::NoObjects);
        assert_eq!(next, WriteOutcome::NotSent);
        assert_eq!(
            origin.state.lock().await.tracks[&track_key(&NAMESPACE, &TRACK)]
                .numbering
                .largest(),
            Some(location(FIRST_GROUP_ID + 1, 0))
        );
    }

    #[tokio::test]
    async fn a_track_released_after_a_subscribe_is_published_again() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-republish", RETENTION, version).await;
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            unsubscribe(&peers, &subscription).await;

            // Act
            let accepted = publish(&peers).await;
            let written = peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();

            // Assert
            assert_eq!(accepted.track_name(), &*TRACK);
            assert!(matches!(written, WriteOutcome::Sent(_)));
        }
    }

    #[tokio::test]
    async fn release_drops_the_writer_but_keeps_numbering_and_caching() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-release", RETENTION, version).await;
            let origin = &peers.origin;
            let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
            let live = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();

            // Act
            let released = unsubscribe(&peers, &subscription).await;
            let after_release = origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
                .await
                .unwrap();
            let (_, cached) = fetch(
                &peers,
                &TRACK,
                location(FIRST_GROUP_ID + 1, 0),
                location(FIRST_GROUP_ID + 2, 0),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();

            // Assert
            assert_eq!(live, sent(FIRST_GROUP_ID, 0, true));
            assert_eq!(released, Some((NAMESPACE.clone(), TRACK.clone())));
            assert_eq!(after_release, WriteOutcome::NotSent);
            assert_eq!(ids(&cached), [(FIRST_GROUP_ID + 1, 0)]);
        }
    }

    #[tokio::test]
    async fn write_group_finishes_each_group_at_once_and_newest_only_keeps_the_last() {
        for version in DRAFTS {
            // Arrange
            let peers =
                origin_with_track("origin-write-group", Retention::NewestOnly, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;

            // Act
            let first = origin
                .write_group(&NAMESPACE, &TRACK, Bytes::from_static(b"c1"))
                .await
                .unwrap();
            let second = origin
                .write_group(&NAMESPACE, &TRACK, Bytes::from_static(b"c2"))
                .await
                .unwrap();
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            let received_first = within(reader.next_object()).await.unwrap().unwrap();
            let received_second = within(reader.next_object()).await.unwrap().unwrap();
            let (handle, cached) = fetch(
                &peers,
                &TRACK,
                location(0, 0),
                location(FIRST_GROUP_ID + 100, 0),
                GroupOrder::Ascending,
            )
            .await
            .unwrap();

            // Assert
            assert_eq!(first, sent(FIRST_GROUP_ID, 0, true));
            assert_eq!(second, sent(FIRST_GROUP_ID + 1, 0, true));
            assert_eq!(
                (received_first.group_id, received_first.payload),
                (FIRST_GROUP_ID, Bytes::from_static(b"c1"))
            );
            assert_eq!(
                (received_second.group_id, received_second.payload),
                (FIRST_GROUP_ID + 1, Bytes::from_static(b"c2"))
            );
            assert_eq!(ids(&cached), [(FIRST_GROUP_ID + 1, 0)]);
            assert_eq!(handle.end_location, location(FIRST_GROUP_ID + 1, 1));
        }
    }

    #[tokio::test]
    async fn a_draft18_origin_writes_the_largest_group_id_and_fails_a_group_after_it() {
        // Arrange
        let peers = origin_with_track("origin-largest-group-id", RETENTION, Version::Draft18).await;
        let origin = &peers.origin;
        let accepted = publish(&peers).await;

        // Act
        let last = origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::At(u64::MAX), b"a"))
            .await
            .unwrap();
        let in_group = origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b"))
            .await
            .unwrap();
        let after = origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"c"))
            .await;
        let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
        let received_last = within(reader.next_object()).await.unwrap().unwrap();
        let received_in_group = within(reader.next_object()).await.unwrap().unwrap();

        // Assert
        assert_eq!(last, sent(u64::MAX, 0, true));
        assert_eq!(in_group, sent(u64::MAX, 1, false));
        assert!(after.is_err());
        assert_eq!(
            (received_last.group_id, received_last.object_id),
            (u64::MAX, 0)
        );
        assert_eq!(
            (received_in_group.group_id, received_in_group.object_id),
            (u64::MAX, 1)
        );
    }

    const LARGER_THAN_A_STREAM_WINDOW: usize = 2 * 1024 * 1024;

    fn large_payload() -> Bytes {
        Bytes::from(vec![0; LARGER_THAN_A_STREAM_WINDOW])
    }

    async fn read_objects(reader: &mut TrackReader, count: usize) -> Vec<(u64, u64, usize)> {
        let mut objects = Vec::new();
        for _ in 0..count {
            let object = reader.next_object().await.unwrap().unwrap();
            objects.push((object.group_id, object.object_id, object.payload.len()));
        }
        objects
    }

    async fn write_dropped_after_numbering(peers: &Peers, object: OutgoingObject) {
        let mut write = pin!(peers.origin.write(&NAMESPACE, &TRACK, object));
        let _ = futures::poll!(&mut write);
    }

    #[tokio::test]
    async fn groups_written_while_one_waits_for_the_subscriber_are_each_sent() {
        for version in DRAFTS {
            // Arrange: the groups are told apart by their payload length
            let peers = origin_with_track("origin-write-groups-at-once", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            let payloads: Vec<Bytes> = std::iter::once(large_payload())
                .chain((1..32).map(|length| Bytes::from(vec![0; length])))
                .collect();

            // Act
            let (written, mut received) = within(async {
                tokio::join!(
                    join_all(payloads.iter().map(|payload| origin.write_group(
                        &NAMESPACE,
                        &TRACK,
                        payload.clone()
                    ))),
                    read_objects(&mut reader, payloads.len())
                )
            })
            .await;

            // Assert: the groups take consecutive ids, and each arrives with the id its write returned
            let mut expected = Vec::new();
            for (written, payload) in written.into_iter().zip(&payloads) {
                let WriteOutcome::Sent(placement) = written.unwrap() else {
                    panic!("a group was not sent");
                };
                let Location {
                    group_id,
                    object_id,
                } = placement.location;
                expected.push((group_id, object_id, payload.len()));
            }
            expected.sort();
            received.sort();
            let group_ids: Vec<u64> = expected.iter().map(|(group_id, _, _)| *group_id).collect();
            assert_eq!(
                group_ids,
                (FIRST_GROUP_ID..FIRST_GROUP_ID + payloads.len() as u64).collect::<Vec<_>>()
            );
            assert_eq!(received, expected);
        }
    }

    #[tokio::test]
    async fn objects_written_while_the_first_waits_for_the_subscriber_are_each_sent_in_order() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-write-objects-at-once", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            let write = |group, payload| {
                origin.write(&NAMESPACE, &TRACK, OutgoingObject::plain(group, payload))
            };

            // Act
            let (first, second, third, fourth, received) = within(async {
                tokio::join!(
                    write(GroupBoundary::Next, large_payload()),
                    write(GroupBoundary::Within, Bytes::from_static(b"b")),
                    write(GroupBoundary::Within, Bytes::from_static(b"c")),
                    write(GroupBoundary::Within, Bytes::from_static(b"d")),
                    read_objects(&mut reader, 4)
                )
            })
            .await;

            // Assert
            assert_eq!(
                [first, second, third, fourth].map(Result::unwrap),
                [
                    sent(FIRST_GROUP_ID, 0, true),
                    sent(FIRST_GROUP_ID, 1, false),
                    sent(FIRST_GROUP_ID, 2, false),
                    sent(FIRST_GROUP_ID, 3, false),
                ]
            );
            assert_eq!(
                received,
                [
                    (FIRST_GROUP_ID, 0, LARGER_THAN_A_STREAM_WINDOW),
                    (FIRST_GROUP_ID, 1, 1),
                    (FIRST_GROUP_ID, 2, 1),
                    (FIRST_GROUP_ID, 3, 1),
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_write_dropped_once_numbered_is_still_sent_and_the_track_goes_on() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-dropped-write", RETENTION, version).await;
            let origin = &peers.origin;
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;

            // Act
            write_dropped_after_numbering(
                &peers,
                OutgoingObject::plain(GroupBoundary::Next, large_payload()),
            )
            .await;
            let (next, received) = within(async {
                tokio::join!(
                    origin.write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b")),
                    read_objects(&mut reader, 2)
                )
            })
            .await;

            // Assert
            assert_eq!(next.unwrap(), sent(FIRST_GROUP_ID, 1, false));
            assert_eq!(
                received,
                [
                    (FIRST_GROUP_ID, 0, LARGER_THAN_A_STREAM_WINDOW),
                    (FIRST_GROUP_ID, 1, 1)
                ]
            );
        }
    }

    #[tokio::test]
    async fn end_track_after_a_dropped_write_sends_publish_done_counting_its_stream() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-dropped-write-end", RETENTION, version).await;
            let accepted = publish(&peers).await;
            let mut reader = subscribed_track_reader(&peers.server, &accepted).await;
            write_dropped_after_numbering(
                &peers,
                OutgoingObject::plain(GroupBoundary::Next, large_payload()),
            )
            .await;

            // Act
            let (done, received) = tokio::join!(end_track(&peers), read_objects(&mut reader, 1));

            // Assert
            assert_eq!(received, [(FIRST_GROUP_ID, 0, LARGER_THAN_A_STREAM_WINDOW)]);
            assert_eq!(done.request_id(), accepted.request_id());
            assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
            assert_eq!(done.stream_count(), 1);
        }
    }

    #[tokio::test]
    async fn an_unsubscribe_while_a_send_waits_for_the_subscriber_neither_hangs_nor_stalls_the_track()
     {
        for version in DRAFTS {
            // Arrange: one subscriber holds its stream without reading it; another reads everything
            let peers = origin_with_track("origin-release-stalled", RETENTION, version).await;
            let origin = &peers.origin;
            let stalled = subscribe(&peers, FilterType::NextGroupStart).await;
            let mut stalled_streams = data_receiver(&peers.server, &stalled).await;
            let (client, server) = connected_sessions("origin-release-reading", version).await;
            let reading = Peers {
                origin: origin.clone(),
                client: Arc::new(client),
                server,
            };
            let accepted = publish(&reading).await;
            let mut reader = subscribed_track_reader(&reading.server, &accepted).await;
            let mut in_flight = pin!(origin.write(
                &NAMESPACE,
                &TRACK,
                OutgoingObject::plain(GroupBoundary::Next, large_payload())
            ));
            let (first_received, _held_stream) = within(async {
                tokio::select! {
                    _ = &mut in_flight => panic!("a write returned while a subscriber does not read"),
                    received = async {
                        tokio::join!(
                            read_objects(&mut reader, 1),
                            next_subgroup(&mut stalled_streams)
                        )
                    } => received,
                }
            })
            .await;

            // Act
            let released = unsubscribe(&peers, &stalled).await;
            let first = within(in_flight).await;
            let (next, next_received) = within(async {
                tokio::join!(
                    origin.write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"b")),
                    read_objects(&mut reader, 1)
                )
            })
            .await;

            // Assert
            assert_eq!(released, Some((NAMESPACE.clone(), TRACK.clone())));
            assert_eq!(first.unwrap(), sent(FIRST_GROUP_ID, 0, true));
            assert_eq!(next.unwrap(), sent(FIRST_GROUP_ID, 1, false));
            assert_eq!(
                [first_received, next_received].concat(),
                [
                    (FIRST_GROUP_ID, 0, LARGER_THAN_A_STREAM_WINDOW),
                    (FIRST_GROUP_ID, 1, 1)
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_joining_fetch_ends_at_the_largest_object_its_subscribe_ok_reported() {
        // Arrange
        let peers = origin_with_track("origin-joining-fetch", RETENTION, Version::Draft14).await;
        let origin = &peers.origin;
        for group in [
            GroupBoundary::Next,
            GroupBoundary::Next,
            GroupBoundary::Within,
        ] {
            origin
                .write(&NAMESPACE, &TRACK, plain(group, b"a"))
                .await
                .unwrap();
        }
        let subscription = subscribe(&peers, FilterType::LargestObject).await;
        origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"live"))
            .await
            .unwrap();

        // Act
        let (current_group, current_group_objects) =
            joining_fetch(&peers, &subscription, 0).await.unwrap();
        let (previous_groups, previous_groups_objects) =
            joining_fetch(&peers, &subscription, 1).await.unwrap();

        // Assert
        assert_eq!(current_group.end_location, location(8, 2));
        assert_eq!(ids(&current_group_objects), vec![(8, 0), (8, 1)]);
        assert_eq!(previous_groups.end_location, location(8, 2));
        assert_eq!(ids(&previous_groups_objects), vec![(7, 0), (8, 0), (8, 1)]);
    }

    #[tokio::test]
    async fn a_joining_fetch_of_a_gone_publish_does_not_wait_for_another_publish() {
        for unsubscribed in [false, true] {
            // Arrange: a Joining FETCH of a PUBLISH crosses its end
            let peers =
                origin_with_track("origin-joining-fetch-gone", RETENTION, Version::Draft18).await;
            let other = TrackName::from("other");
            peers
                .origin
                .ensure_track(&NAMESPACE, &other, 0, RETENTION)
                .await
                .unwrap();
            write_one(&peers, GroupBoundary::Next).await;
            let accepted = publish(&peers).await;
            let subscriber = peers.server.subscriber();
            let mut fetching = std::pin::pin!(subscriber.fetch_joining_by_request_id(&accepted, 0));
            let event = within(async {
                tokio::select! {
                    event = next_event(&peers.client) => event,
                    _ = &mut fetching => panic!("{unsubscribed}: answered"),
                }
            })
            .await;
            let SessionEvent::Fetch(handler) = event else {
                panic!("{unsubscribed}: expected FETCH, got {event:?}");
            };
            if unsubscribed {
                let unsubscribe = unsubscribe_unreleased(&peers, &accepted).await;
                within(peers.origin.release(&unsubscribe)).await;
            } else {
                peers.origin.end_track(&NAMESPACE, &TRACK).await.unwrap();
                next_event(&peers.server).await;
            }
            let mut publishing =
                std::pin::pin!(peers.origin.publish(&peers.client, &NAMESPACE, &other));
            let _unanswered = within(async {
                tokio::select! {
                    event = next_event(&peers.server) => event,
                    _ = &mut publishing => panic!("{unsubscribed}: answered"),
                }
            })
            .await;

            // Act
            within(peers.origin.serve_fetch(handler)).await.unwrap();
            let refused = within(fetching).await;

            // Assert
            assert!(
                matches!(
                    refused,
                    Err(RequestFailure::Rejected {
                        code: RequestErrorCode::InvalidJoiningRequestId,
                        ..
                    })
                ),
                "{unsubscribed}"
            );
        }
    }

    #[tokio::test]
    async fn a_draft18_joining_fetch_of_a_publish_ends_at_the_largest_object_it_carried() {
        // Arrange: an object is written while the PUBLISH is unanswered
        let peers =
            origin_with_track("origin-joining-fetch-publish", RETENTION, Version::Draft18).await;
        let origin = &peers.origin;
        for group in [
            GroupBoundary::Next,
            GroupBoundary::Within,
            GroupBoundary::Next,
        ] {
            origin
                .write(&NAMESPACE, &TRACK, plain(group, b"a"))
                .await
                .unwrap();
        }
        let publish = origin.publish(&peers.client, &NAMESPACE, &TRACK);
        tokio::pin!(publish);
        let accepted = within(async {
            tokio::select! {
                biased;
                accepted = accept_publish(&peers.server) => accepted,
                _ = &mut publish => panic!("answered before the PUBLISH_OK"),
            }
        })
        .await;
        origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Within, b"a"))
            .await
            .unwrap();

        // Act: the FETCH is served before `publish` has taken its PUBLISH_OK
        let mut subscriber = peers.server.subscriber();
        let (handle, published) = within(async {
            tokio::join!(
                subscriber.fetch_joining_by_request_id(&accepted, 1),
                async {
                    let SessionEvent::Fetch(handler) = next_event(&peers.client).await else {
                        panic!("expected FETCH from the relay");
                    };
                    let (served, published) =
                        tokio::join!(origin.serve_fetch(handler), &mut publish);
                    served.unwrap();
                    published
                }
            )
        })
        .await;
        published.unwrap();
        let (handle, objects) = read_fetch(&mut subscriber, handle.unwrap()).await.unwrap();

        // Assert
        assert_eq!(handle.end_location, location(8, 1));
        assert_eq!(ids(&objects), vec![(7, 0), (7, 1), (8, 0)]);
    }

    #[tokio::test]
    async fn a_joining_fetch_of_a_subscription_answered_without_content_is_an_invalid_range() {
        // Arrange
        let peers =
            origin_with_track("origin-joining-fetch-empty", RETENTION, Version::Draft14).await;
        let subscription = subscribe(&peers, FilterType::LargestObject).await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();

        // Act
        let result = joining_fetch(&peers, &subscription, 0).await;

        // Assert
        assert_eq!(rejection(result).code, RequestErrorCode::InvalidRange);
    }

    #[tokio::test]
    async fn a_joining_fetch_of_a_released_subscription_names_an_invalid_request_id() {
        // Arrange
        let peers =
            origin_with_track("origin-joining-fetch-released", RETENTION, Version::Draft14).await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        let subscription = subscribe(&peers, FilterType::LargestObject).await;
        unsubscribe(&peers, &subscription).await.unwrap();

        // Act
        let result = joining_fetch(&peers, &subscription, 0).await;

        // Assert
        assert_eq!(
            rejection(result).code,
            RequestErrorCode::InvalidJoiningRequestId
        );
    }

    #[tokio::test]
    async fn a_joining_fetch_of_a_next_group_start_subscription_closes_the_session() {
        // Arrange
        let peers = origin_with_track(
            "origin-joining-fetch-violation",
            RETENTION,
            Version::Draft14,
        )
        .await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        let subscription = subscribe(&peers, FilterType::NextGroupStart).await;

        // Act
        let mut subscriber = peers.server.subscriber();
        let (result, event) = within(async {
            tokio::join!(
                subscriber.fetch_relative_joining(&subscription, 0, FetchOption::default()),
                async {
                    let SessionEvent::Fetch(handler) = next_event(&peers.client).await else {
                        panic!("expected FETCH from the relay");
                    };
                    peers.origin.serve_fetch(handler).await.unwrap();
                    next_event(&peers.client).await
                }
            )
        })
        .await;

        // Assert
        assert!(result.is_err());
        assert!(matches!(event, SessionEvent::ProtocolViolation()));
    }

    #[tokio::test]
    async fn a_draft18_joining_fetch_of_a_paused_subscription_is_an_invalid_range() {
        // Arrange
        let peers =
            origin_with_track("origin-joining-fetch-paused", RETENTION, Version::Draft18).await;
        write_objects(&peers, GroupBoundary::Next, 1).await;
        let option = SubscribeOption {
            forward: false,
            ..subscribe_option(FilterType::LargestObject)
        };
        let subscription = subscribe_with(&peers, option).await;

        // Act
        let result = joining_fetch(&peers, &subscription, 0).await;

        // Assert: draft-18 §10.12.2
        assert_eq!(rejection(result).code, RequestErrorCode::InvalidRange);
    }

    #[tokio::test]
    async fn a_draft18_joining_fetch_of_a_next_group_start_subscription_is_served() {
        // Arrange
        let peers = origin_with_track(
            "origin-joining-fetch-next-group",
            RETENTION,
            Version::Draft18,
        )
        .await;
        write_objects(&peers, GroupBoundary::Next, 2).await;
        let subscription = subscribe(&peers, FilterType::NextGroupStart).await;

        // Act
        let (_, fetched) = joining_fetch(&peers, &subscription, 0).await.unwrap();

        // Assert: draft-18 §10.12.2 sets no filter condition
        assert_eq!(ids(&fetched), [0, 1].map(|id| (FIRST_GROUP_ID, id)));
    }

    #[tokio::test]
    async fn a_draft18_joining_fetch_after_an_update_turned_forwarding_off_is_an_invalid_range() {
        // Arrange
        let peers = origin_with_track(
            "origin-joining-fetch-turned-off",
            RETENTION,
            Version::Draft18,
        )
        .await;
        write_objects(&peers, GroupBoundary::Next, 1).await;
        let subscription = subscribe(&peers, FilterType::LargestObject).await;
        update_forward(&peers, &subscription, false).await;

        // Act
        let result = joining_fetch(&peers, &subscription, 0).await;

        // Assert: draft-18 §10.12.2
        assert_eq!(rejection(result).code, RequestErrorCode::InvalidRange);
    }

    #[tokio::test]
    async fn cancel_fetch_aborts_the_pending_response() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-fetch-cancel", RETENTION, version).await;
            let origin = &peers.origin;
            origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();

            // Act
            let mut subscriber = peers.server.subscriber();
            let (result, ()) = within(async {
                tokio::join!(
                    subscriber.fetch(
                        NAMESPACE.clone(),
                        TRACK.clone(),
                        location(FIRST_GROUP_ID, 0),
                        location(FIRST_GROUP_ID + 1, 0),
                        FetchOption::default()
                    ),
                    async {
                        let SessionEvent::Fetch(handler) = next_event(&peers.client).await else {
                            panic!("expected FETCH from the relay");
                        };
                        let cancel = FetchCancelHandler::for_request(
                            peers.client.context().clone(),
                            LogicalRequestId::new(handler.request_id),
                        );
                        origin.serve_fetch(handler).await.unwrap();
                        origin.cancel_fetch(&cancel).await;
                    }
                )
            })
            .await;

            // Assert
            assert!(origin.state.lock().await.fetches.is_empty());
            assert_eq!(rejection(result).code, RequestErrorCode::NotSupported);
        }
    }

    #[tokio::test]
    async fn a_track_taken_on_two_sessions_is_written_to_both_until_one_releases_it() {
        for version in DRAFTS {
            // Arrange
            let first = origin_with_track("origin-two-sessions-a", RETENTION, version).await;
            let (client, server) = connected_sessions("origin-two-sessions-b", version).await;
            let second = Peers {
                origin: first.origin.clone(),
                client: Arc::new(client),
                server,
            };
            let accepted_first = publish(&first).await;
            let accepted_second = publish(&second).await;
            let origin = &first.origin;

            // Act
            let both = origin
                .write_group(&NAMESPACE, &TRACK, Bytes::from_static(b"g0"))
                .await
                .unwrap();
            let first_object = next_object(&first, &accepted_first).await;
            let second_object = next_object(&second, &accepted_second).await;
            unsubscribe(&first, &accepted_first).await;
            let one = origin
                .write_group(&NAMESPACE, &TRACK, Bytes::from_static(b"g1"))
                .await
                .unwrap();

            // Assert
            assert_eq!(both, sent(FIRST_GROUP_ID, 0, true));
            assert_eq!(first_object.payload, Bytes::from_static(b"g0"));
            assert_eq!(second_object.payload, Bytes::from_static(b"g0"));
            assert!(!origin.is_serving(&first.client).await);
            assert!(origin.is_serving(&second.client).await);
            assert_eq!(one, sent(FIRST_GROUP_ID + 1, 0, true));
        }
    }

    fn serve(peers: &Peers) -> executor::AbortOnDrop {
        let origin = peers.origin.clone();
        let session = peers.client.clone();
        executor::spawn("origin test events", async move {
            while let Ok(event) = session.receive_event().await {
                origin.handle(event).await;
            }
        })
        .abort_on_drop()
    }

    #[tokio::test]
    async fn a_draft14_subscribe_crossing_the_publish_of_its_track_is_withdrawn_for_the_publish() {
        // Arrange: the origin's session reads no control message while its
        // events wait unread, so the peer's SUBSCRIBE goes out unseen
        const SUBSCRIBE_REQUEST_ID: u64 = 1;
        let peers = origin_with_track("origin-crossing-draft14", RETENTION, Version::Draft14).await;
        let peer_publisher = peers.server.publisher();
        for _ in 0..=MAX_UNREAD_EVENTS {
            peer_publisher
                .publish_namespace_done(TrackNamespace::from(["other"]))
                .await
                .unwrap();
        }
        unread_events_at_the_limit(&peers.client).await;
        let mut subscriber = peers.server.subscriber();
        let subscribed = tokio::spawn(async move {
            let option = SubscribeOption::default();
            subscriber
                .subscribe(NAMESPACE.clone(), TRACK.clone(), option)
                .await
        });
        let peer_control = &peers.server.context().connection().control;
        within(async {
            while !peer_control.wrote_request_id(WireRequestId::new(SUBSCRIBE_REQUEST_ID)) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;

        // Act: the peer accepts the PUBLISH before the origin reads the
        // SUBSCRIBE
        let mut published = pin!(peers.origin.publish(&peers.client, &NAMESPACE, &TRACK));
        let accepted = within(async {
            tokio::select! {
                _ = &mut published => panic!("publish returned before PUBLISH_OK was read"),
                accepted = accept_publish(&peers.server) => accepted,
            }
        })
        .await;
        let _serving = serve(&peers);
        let published = within(published).await;
        let subscribed = within(subscribed).await.unwrap();
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        let received = next_object(&peers, &accepted).await;

        // Assert: draft-18 §5.1, the PUBLISH carries the track and the
        // SUBSCRIBE, ended before PUBLISH_OK, takes none of it
        published.unwrap();
        assert!(
            matches!(subscribed, Err(RequestFailure::Withdrawn)),
            "{subscribed:?}"
        );
        assert_eq!(received.payload, Bytes::from_static(b"a"));
    }

    #[tokio::test]
    async fn a_draft18_subscribe_arriving_while_the_publish_of_its_track_awaits_publish_ok_is_refused()
     {
        // Arrange: the peer holds the PUBLISH unanswered
        let peers = origin_with_track("origin-crossing-draft18", RETENTION, Version::Draft18).await;
        let _serving = serve(&peers);
        let mut published = pin!(peers.origin.publish(&peers.client, &NAMESPACE, &TRACK));
        let handler = tokio::select! {
            _ = &mut published => panic!("publish returned before PUBLISH_OK"),
            event = next_event(&peers.server) => {
                let SessionEvent::Publish(handler) = event else {
                    panic!("expected PUBLISH from the client");
                };
                handler
            }
        };

        // Act: a peer that keeps no account of its subscriptions subscribes
        // to the track all the same, then accepts the PUBLISH
        let (_subscribe_stream, mut answers) =
            raw_draft18_subscribe(&peers.server, &NAMESPACE, &TRACK).await;
        let answer = within(answers.receive()).await;
        let (published, accepted) = within(async {
            tokio::join!(&mut published, async {
                let accepted = handler
                    .ok(128, FilterType::LargestObject, true)
                    .await
                    .unwrap();
                handler.accept_data_receiver().await;
                accepted
            })
        })
        .await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        let received = next_object(&peers, &accepted).await;

        // Assert: draft-18 §5.1
        assert!(
            matches!(
                answer,
                Ok(Some(Message::RequestError(RequestErrorMessage {
                    code: RequestErrorCode::DuplicateSubscription,
                    ..
                })))
            ),
            "{answer:?}"
        );
        published.unwrap();
        assert_eq!(received.payload, Bytes::from_static(b"a"));
    }

    #[test]
    fn content_exists_reports_the_largest_location() {
        // Act / Assert
        assert_eq!(content_exists(None), ContentExists::False);
        assert_eq!(
            content_exists(Some(location(3, 4))),
            ContentExists::True {
                location: location(3, 4)
            }
        );
    }

    #[test]
    fn write_outcome_treats_a_stop_without_a_code_as_stopped_by_peer() {
        // Arrange: a browser stream the peer stopped reports no code
        let key = track_key(&NAMESPACE, &TRACK);
        let placement = Placement {
            location: location(FIRST_GROUP_ID, 0),
            starts_group: true,
            prior_group_id_gap: 0,
        };
        let stopped = Err::<bool, _>(TransportSendError::Stopped { code: None })
            .context("send subgroup object");

        // Act
        let outcome = write_outcome(&key, placement, vec![stopped]);

        // Assert
        assert!(
            matches!(outcome, Ok(WriteOutcome::Stopped(found)) if found.location == placement.location),
            "{outcome:?}"
        );
    }

    #[test]
    fn write_outcome_returns_a_send_error_that_is_not_stop_sending() {
        // Arrange
        let key = track_key(&NAMESPACE, &TRACK);
        let placement = Placement {
            location: location(FIRST_GROUP_ID, 0),
            starts_group: true,
            prior_group_id_gap: 0,
        };
        let lost = Err::<bool, _>(TransportSendError::ConnectionLost {
            reason: "lost".into(),
        })
        .context("send subgroup object");

        // Act
        let outcome = write_outcome(&key, placement, vec![lost]);

        // Assert
        assert!(matches!(
            outcome
                .as_ref()
                .err()
                .and_then(TransportSendError::in_chain),
            Some(TransportSendError::ConnectionLost { .. })
        ));
    }

    #[tokio::test]
    async fn handle_serves_a_subscribe_to_a_track_it_has() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-handle-subscribe", RETENTION, version).await;
            let mut subscriber = peers.server.subscriber();

            // Act
            let (subscription, unhandled) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        NAMESPACE.clone(),
                        TRACK.clone(),
                        subscribe_option(FilterType::NextGroupStart)
                    ),
                    async {
                        let event = next_event(&peers.client).await;
                        peers.origin.handle(event).await
                    }
                )
            })
            .await;

            // Assert
            assert!(unhandled.is_none());
            let subscription = subscription.unwrap();
            peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
                .await
                .unwrap();
            assert_eq!(
                next_object(&peers, &subscription).await.payload,
                Bytes::from_static(b"a")
            );
        }
    }

    #[tokio::test]
    async fn handle_returns_a_subscribe_to_a_track_it_does_not_have() {
        for version in DRAFTS {
            // Arrange
            let peers =
                origin_with_track("origin-handle-unknown-subscribe", RETENTION, version).await;
            let mut subscriber = peers.server.subscriber();

            // Act
            let (subscription, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        NAMESPACE.clone(),
                        TrackName::from("other"),
                        subscribe_option(FilterType::NextGroupStart)
                    ),
                    async {
                        let event = next_event(&peers.client).await;
                        let Some(SessionEvent::Subscribe(handler)) =
                            peers.origin.handle(event).await
                        else {
                            panic!("expected the SUBSCRIBE back");
                        };
                        handler
                            .error(RequestErrorCode::TrackDoesNotExist, "unknown".to_string())
                            .await
                            .unwrap();
                    }
                )
            })
            .await;

            // Assert: the caller's answer reaches the subscriber
            assert_eq!(
                rejection(subscription).code,
                RequestErrorCode::TrackDoesNotExist
            );
        }
    }

    #[tokio::test]
    async fn handle_returns_a_subscribe_to_an_ended_track() {
        for version in DRAFTS {
            // Arrange
            let peers =
                origin_with_track("origin-handle-ended-subscribe", RETENTION, version).await;
            peers.origin.end_track(&NAMESPACE, &TRACK).await.unwrap();
            let mut subscriber = peers.server.subscriber();

            // Act
            let (subscription, returned) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        NAMESPACE.clone(),
                        TRACK.clone(),
                        subscribe_option(FilterType::NextGroupStart)
                    ),
                    async {
                        let event = next_event(&peers.client).await;
                        let Some(SessionEvent::Subscribe(handler)) =
                            peers.origin.handle(event).await
                        else {
                            return false;
                        };
                        handler
                            .error(RequestErrorCode::TrackDoesNotExist, "ended".to_string())
                            .await
                            .unwrap();
                        true
                    }
                )
            })
            .await;

            // Assert
            assert!(returned, "the origin served a SUBSCRIBE to an ended track");
            assert_eq!(
                rejection(subscription).code,
                RequestErrorCode::TrackDoesNotExist
            );
        }
    }

    #[tokio::test]
    async fn a_subscribe_handled_while_its_track_ends_is_answered() {
        for version in DRAFTS {
            // Arrange
            let peers =
                origin_with_track("origin-subscribe-while-ending", RETENTION, version).await;
            let mut subscriber = peers.server.subscriber();

            // Act: `handle` and `end_track` queue on `state` in this order
            let (subscription, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        NAMESPACE.clone(),
                        TRACK.clone(),
                        subscribe_option(FilterType::NextGroupStart)
                    ),
                    async {
                        let event = next_event(&peers.client).await;
                        let state = peers.origin.state.lock().await;
                        let (_, ended, ()) = tokio::join!(
                            peers.origin.handle(event),
                            peers.origin.end_track(&NAMESPACE, &TRACK),
                            async {
                                tokio::task::yield_now().await;
                                drop(state);
                            }
                        );
                        ended.unwrap();
                    }
                )
            })
            .await;

            // Assert: the SUBSCRIBE is accepted before the track ends
            assert!(
                subscription.is_ok(),
                "{version:?}: {:?}",
                subscription.err()
            );
        }
    }

    #[tokio::test]
    async fn an_ended_track_registered_again_is_subscribed_to_from_the_next_group() {
        // Arrange
        let peers =
            origin_with_track("origin-ended-registered-again", RETENTION, Version::Draft14).await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"a"))
            .await
            .unwrap();
        peers.origin.end_track(&NAMESPACE, &TRACK).await.unwrap();

        // Act
        peers
            .origin
            .ensure_track(&NAMESPACE, &TRACK, FIRST_GROUP_ID, RETENTION)
            .await
            .unwrap();
        let subscription = subscribe(&peers, FilterType::NextGroupStart).await;
        peers
            .origin
            .write(&NAMESPACE, &TRACK, plain(GroupBoundary::Next, b"b"))
            .await
            .unwrap();
        let received = next_object(&peers, &subscription).await;

        // Assert
        assert_eq!(
            (received.group_id, received.payload),
            (FIRST_GROUP_ID + 1, Bytes::from_static(b"b"))
        );
    }

    #[tokio::test]
    async fn track_status_of_an_ended_track_is_track_does_not_exist() {
        // Arrange
        let peers =
            origin_with_track("origin-ended-track-status", RETENTION, Version::Draft14).await;
        peers.origin.end_track(&NAMESPACE, &TRACK).await.unwrap();

        // Act
        let status = track_status(&peers, &TRACK).await;

        // Assert
        assert_eq!(rejection(status).code, RequestErrorCode::TrackDoesNotExist);
    }

    #[tokio::test]
    async fn handle_returns_events_that_are_not_about_its_tracks() {
        for version in DRAFTS {
            // Arrange
            let peers = origin_with_track("origin-handle-other", RETENTION, version).await;
            let publisher = peers.server.publisher();

            // Act
            let (published, unhandled) = within(async {
                tokio::join!(
                    publisher.publish_namespace(TrackNamespace::from(["other"])),
                    async {
                        let event = next_event(&peers.client).await;
                        let unhandled = peers.origin.handle(event).await;
                        if let Some(SessionEvent::PublishNamespace(handler)) = &unhandled {
                            handler.ok().await.unwrap();
                        }
                        unhandled
                    }
                )
            })
            .await;

            // Assert
            assert!(matches!(unhandled, Some(SessionEvent::PublishNamespace(_))));
            published.unwrap();
        }
    }

    async fn origin_with_dynamic_groups(name: &str) -> (Peers, Arc<Notify>) {
        let peers = origin_with_track(name, RETENTION, Version::Draft18).await;
        let requested = Arc::new(Notify::new());
        peers
            .origin
            .accept_new_group_requests(&NAMESPACE, &TRACK, requested.clone())
            .await
            .unwrap();
        (peers, requested)
    }

    async fn request_new_group(
        peers: &Peers,
        subscription: &Subscription,
        largest_group: Option<u64>,
    ) {
        let sent = peers
            .server
            .subscriber()
            .request_new_group(subscription, largest_group)
            .await
            .unwrap();
        assert!(sent);
        let event = next_event(&peers.client).await;
        let returned = peers.origin.handle(event).await;
        assert!(matches!(returned, Some(SessionEvent::SubscribeUpdate(_))));
    }

    async fn write_objects(peers: &Peers, group: GroupBoundary, objects: u64) {
        for object_id in 0..objects {
            let group = if object_id == 0 {
                group
            } else {
                GroupBoundary::Within
            };
            peers
                .origin
                .write(&NAMESPACE, &TRACK, plain(group, b"a"))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_new_group_request_that_cannot_be_written_to_the_current_connection_fails() {
        // Arrange
        let (peers, _requested) = origin_with_dynamic_groups("origin-new-group-closed").await;
        let accepted = publish(&peers).await;
        peers
            .server
            .close_with_error(TerminationErrorCode::NoError, "closing");

        // Act
        let sent = within(peers.server.subscriber().request_new_group(&accepted, None)).await;

        // Assert
        assert!(sent.is_err(), "{sent:?}");
    }

    #[tokio::test]
    async fn no_new_group_is_requested_after_the_largest_group_id() {
        // Arrange
        let (peers, requested) = origin_with_dynamic_groups("origin-new-group-last").await;
        let accepted = publish(&peers).await;

        // Act
        let sent = within(
            peers
                .server
                .subscriber()
                .request_new_group(&accepted, Some(u64::MAX)),
        )
        .await
        .unwrap();

        // Assert
        assert!(!sent);
        assert!(!is_notified(&requested));
    }

    #[tokio::test]
    async fn a_new_group_request_on_a_published_track_is_notified() {
        // Arrange
        let (peers, requested) = origin_with_dynamic_groups("origin-new-group-publish").await;
        let accepted = publish(&peers).await;

        // Act
        request_new_group(&peers, &accepted, None).await;

        // Assert
        assert!(accepted.track_properties().dynamic_groups());
        assert!(is_notified(&requested));
    }

    #[tokio::test]
    async fn a_new_group_request_for_a_group_that_began_is_not_notified() {
        // Arrange: the track is in group FIRST_GROUP_ID, long enough to be ended
        let (peers, requested) = origin_with_dynamic_groups("origin-new-group-stale").await;
        let accepted = publish(&peers).await;
        write_objects(&peers, GroupBoundary::Next, MIN_GROUP_OBJECTS).await;

        // Act: the subscriber knows only the group before it, then the group itself
        request_new_group(&peers, &accepted, Some(FIRST_GROUP_ID - 1)).await;
        let for_begun_group = is_notified(&requested);
        request_new_group(&peers, &accepted, Some(FIRST_GROUP_ID)).await;
        let for_next_group = is_notified(&requested);

        // Assert
        assert!(!for_begun_group);
        assert!(for_next_group);
    }

    #[tokio::test]
    async fn a_new_group_request_in_a_short_group_is_notified_once_the_group_is_long_enough() {
        // Arrange
        let (peers, requested) = origin_with_dynamic_groups("origin-new-group-short").await;
        let accepted = publish(&peers).await;
        write_objects(&peers, GroupBoundary::Next, 1).await;

        // Act
        request_new_group(&peers, &accepted, None).await;
        let in_short_group = is_notified(&requested);
        write_objects(&peers, GroupBoundary::Within, MIN_GROUP_OBJECTS - 1).await;
        let in_long_group = tokio::time::timeout(MIN_GROUP_DURATION / 2, requested.notified())
            .await
            .is_ok();

        // Assert: the objects made the group long enough before its age did
        assert!(!in_short_group);
        assert!(in_long_group);
    }

    #[tokio::test]
    async fn a_new_group_request_held_back_survives_accepting_requests_again() {
        // Arrange: a request waits for the short group to be long enough
        let (peers, requested) = origin_with_dynamic_groups("origin-new-group-reenable").await;
        let accepted = publish(&peers).await;
        write_objects(&peers, GroupBoundary::Next, 1).await;
        request_new_group(&peers, &accepted, None).await;

        // Act
        peers
            .origin
            .accept_new_group_requests(&NAMESPACE, &TRACK, requested.clone())
            .await
            .unwrap();
        write_objects(&peers, GroupBoundary::Within, MIN_GROUP_OBJECTS - 1).await;
        let in_long_group = tokio::time::timeout(MIN_GROUP_DURATION / 2, requested.notified())
            .await
            .is_ok();

        // Assert
        assert!(in_long_group);
    }

    #[tokio::test]
    async fn a_new_group_request_in_a_short_group_written_before_accepting_requests_waits() {
        // Arrange: the track's group began before it had dynamic groups
        let peers = origin_with_track("origin-new-group-late", RETENTION, Version::Draft18).await;
        write_objects(&peers, GroupBoundary::Next, 1).await;
        let requested = Arc::new(Notify::new());
        peers
            .origin
            .accept_new_group_requests(&NAMESPACE, &TRACK, requested.clone())
            .await
            .unwrap();
        let accepted = publish(&peers).await;

        // Act
        request_new_group(&peers, &accepted, None).await;

        // Assert
        assert!(!is_notified(&requested));
    }

    #[tokio::test]
    async fn a_subscribe_with_a_new_group_request_is_notified() {
        // Arrange
        let (peers, requested) = origin_with_dynamic_groups("origin-new-group-subscribe").await;
        let option = SubscribeOption {
            new_group_request: Some(0),
            ..SubscribeOption::default()
        };
        let mut subscriber = peers.server.subscriber();

        // Act
        let (subscription, ()) = within(async {
            tokio::join!(
                subscriber.subscribe(NAMESPACE.clone(), TRACK.clone(), option),
                async {
                    let event = next_event(&peers.client).await;
                    assert!(peers.origin.handle(event).await.is_none());
                }
            )
        })
        .await;

        // Assert
        assert!(subscription.unwrap().track_properties().dynamic_groups());
        assert!(is_notified(&requested));
    }

    #[tokio::test]
    async fn a_publish_answered_with_a_new_group_request_is_notified() {
        // Arrange
        let (peers, requested) = origin_with_dynamic_groups("origin-new-group-publish-ok").await;

        // Act
        let (published, ()) = within(async {
            tokio::join!(
                peers.origin.publish(&peers.client, &NAMESPACE, &TRACK),
                async {
                    let SessionEvent::Publish(mut handler) = next_event(&peers.server).await else {
                        panic!("expected PUBLISH from the client");
                    };
                    handler.new_group_request = Some(0);
                    handler
                        .ok(128, FilterType::LargestObject, true)
                        .await
                        .unwrap();
                    handler.accept_data_receiver().await;
                }
            )
        })
        .await;

        // Assert
        published.unwrap();
        assert!(is_notified(&requested));
    }

    #[tokio::test]
    async fn a_track_status_says_the_track_has_dynamic_groups() {
        // Arrange
        let (peers, _requested) = origin_with_dynamic_groups("origin-new-group-track-status").await;

        // Act
        let status = track_status(&peers, &TRACK).await;

        // Assert: draft-18 §10.14, the Track Properties of a SUBSCRIBE_OK
        assert!(status.unwrap().track_properties.dynamic_groups());
    }

    #[tokio::test]
    async fn a_track_without_dynamic_groups_does_not_say_it_has_them() {
        // Arrange
        let peers = origin_with_track("origin-static-groups", RETENTION, Version::Draft18).await;

        // Act
        let accepted = publish(&peers).await;

        // Assert
        assert!(!accepted.track_properties().dynamic_groups());
    }

    mod properties {
        use proptest::prelude::*;

        use super::super::Delivery;

        #[derive(Clone, Copy, Debug)]
        enum Step {
            Set(bool),
            Place,
        }

        fn step() -> impl Strategy<Value = Step> {
            prop_oneof![any::<bool>().prop_map(Step::Set), Just(Step::Place)]
        }

        proptest! {
            #[test]
            fn delivery_matches_a_flag_fixed_by_the_first_placed_object(
                steps in prop::collection::vec(step(), 0..12),
            ) {
                // Arrange
                let mut delivery = Delivery::Undecided { datagrams: false };
                let (mut datagrams, mut placed) = (false, false);
                for step in steps {
                    // Act
                    let result = match step {
                        Step::Set(wanted) => delivery.set(wanted).map_err(Delivery::datagrams),
                        Step::Place => {
                            delivery.decide();
                            Ok(())
                        }
                    };
                    let expected = match step {
                        Step::Set(wanted) if placed && wanted != datagrams => Err(datagrams),
                        Step::Set(wanted) => {
                            datagrams = wanted;
                            Ok(())
                        }
                        Step::Place => {
                            placed = true;
                            Ok(())
                        }
                    };
                    // Assert
                    prop_assert_eq!(result, expected);
                    prop_assert_eq!(delivery.datagrams(), datagrams);
                    prop_assert_eq!(matches!(delivery, Delivery::Undecided { .. }), !placed);
                }
            }
        }
    }
}
