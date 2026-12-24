use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use moqt::{RequestErrorCode, TrackProperties, object::Location, subscribe::FilterType};
use tokio::sync::{oneshot, watch};

use crate::modules::{
    data_plane::ingress::ingest_task::{IngestTask, UpstreamEnd},
    domain::{
        delivery_control::DeliveryControl,
        delivery_stats::{DeliveryCounters, DeliveryStats},
        ending_subscription::EndingSubscriptionGuard,
        new_group_request_gate::NewGroupRequestGate,
        publish_done_reason::PublishDoneReason,
        publisher_id::PublisherId,
        publisher_match::PublisherMatch,
        runner_signals::DownstreamRunnerSignals,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{session_event::SessionEvent, subscription::UpstreamSubscription},
};

/// Which side started a producer's upstream subscription: the publisher with
/// `PUBLISH`, or the relay with `SUBSCRIBE` (draft-ietf-moq-transport-14 §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubscriptionInitiator {
    Publisher,
    Subscriber,
}

#[derive(Clone, Debug)]
pub(crate) struct ProducerState {
    pub(crate) subscription: UpstreamSubscription,
    pub(crate) initiator: SubscriptionInitiator,
    pub(crate) peer: SessionPeer,
    pub(crate) forward: bool,
    /// The publisher sent PUBLISH in Forward State 0: it sends the track
    /// only while the relay asks for it (draft-18 §10.10).
    pub(crate) on_demand: bool,
}

pub(crate) struct Producer {
    pub(crate) state: ProducerState,
    pub(crate) ingest: IngestTask,
    /// A PUBLISH_DONE handled before this producer joined the track, held until
    /// no SUBSCRIBE for the track is waiting for its answer.
    held_end: Option<UpstreamEnd>,
}

impl Producer {
    pub(crate) fn new(state: ProducerState, ingest: IngestTask) -> Self {
        Self {
            state,
            ingest,
            held_end: None,
        }
    }

    fn pass_held_end(&mut self) {
        let Some(end) = self.held_end.take() else {
            return;
        };
        if let Err(end) = self.ingest.end_upstream(end) {
            self.ingest
                .notify_publisher(SessionEvent::UpstreamSubscriptionDrained {
                    request_id: self.state.subscription.request_id(),
                    reason: end.reason,
                });
        }
    }
}

pub(crate) struct Consumer {
    pub(crate) subscription: DownstreamSubscription,
    pub(crate) peer: SessionPeer,
    runner_stop_sender: oneshot::Sender<PublishDoneReason>,
    delivery_control_sender: watch::Sender<DeliveryControl>,
    delivery_stats: Arc<DeliveryStats>,
    ending_subscription_sender: oneshot::Sender<EndingSubscriptionGuard>,
}

impl Consumer {
    pub(crate) fn new(
        subscription: DownstreamSubscription,
        peer: SessionPeer,
        delivery_control: DeliveryControl,
    ) -> (Self, DownstreamRunnerSignals) {
        let (runner_stop_sender, stop_receiver) = oneshot::channel();
        let (delivery_control_sender, delivery_control_receiver) = watch::channel(delivery_control);
        let delivery_stats = Arc::new(DeliveryStats::default());
        let (ending_subscription_sender, ending_subscription) = oneshot::channel();
        (
            Self {
                subscription,
                peer,
                runner_stop_sender,
                delivery_control_sender,
                delivery_stats: delivery_stats.clone(),
                ending_subscription_sender,
            },
            DownstreamRunnerSignals {
                stop_receiver,
                delivery_control_receiver,
                delivery_stats,
                ending_subscription,
            },
        )
    }

    pub(crate) fn end(self, reason: PublishDoneReason, guard: EndingSubscriptionGuard) {
        let _ = self.ending_subscription_sender.send(guard);
        let _ = self.runner_stop_sender.send(reason);
    }

    pub(crate) fn update_delivery(
        &mut self,
        requested: DeliveryControl,
        told_largest: Option<Option<Location>>,
    ) {
        let mut forward_turned_on = false;
        self.delivery_control_sender.send_if_modified(|control| {
            let previous = *control;
            control.apply_update(requested);
            forward_turned_on = !previous.forward && control.forward;
            *control != previous
        });
        if forward_turned_on && let Some(largest_location) = told_largest {
            self.subscription.joining_location = largest_location;
        }
    }

    pub(crate) fn delivery_counters(&self) -> DeliveryCounters {
        self.delivery_stats.counters()
    }

    pub(crate) fn delivery_control(&self) -> DeliveryControl {
        *self.delivery_control_sender.borrow()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CreationFailure {
    pub(crate) code: RequestErrorCode,
    pub(crate) reason: String,
}

impl CreationFailure {
    pub(crate) fn lookup_failed() -> Self {
        Self {
            code: RequestErrorCode::InternalError,
            reason: "Publisher lookup failed.".to_string(),
        }
    }

    pub(crate) fn publisher_not_found() -> Self {
        Self {
            code: RequestErrorCode::TrackDoesNotExist,
            reason: "Designated namespace and track name do not exist.".to_string(),
        }
    }
}

impl From<moqt::RequestFailure> for CreationFailure {
    fn from(failure: moqt::RequestFailure) -> Self {
        Self {
            code: failure.code(),
            reason: failure.reason(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CreationState {
    Creating,
    Created,
    Failed(CreationFailure),
}

#[derive(Default)]
struct Reservations {
    client: usize,
    relay: usize,
}

pub(crate) enum PendingProducersOutcome {
    Kept,
    CreationFailed,
    Ended(PublishDoneReason),
}

/// Publisher lookups in a row that bring no producer before a track ends.
const MAX_LOOKUPS: usize = 3;

/// Identifies one wait for a PUBLISH, so a task gives up only its own wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PublishWaitId(u64);

enum UpstreamSubscribe {
    Unanswered {
        /// The publisher's PUBLISH_DONEs handled meanwhile, by Request ID; they
        /// may be for its other tracks.
        ended: HashMap<u64, UpstreamEnd>,
        publish_handled: bool,
        pending: PendingProducer,
    },
    /// The publisher's PUBLISH of the track took the SUBSCRIBE's place
    /// (draft-18 §5.1), and the relay has yet to handle that PUBLISH.
    TakenByPublish {
        wait: PublishWaitId,
        pending: PendingProducer,
    },
}

/// What an upstream SUBSCRIBE under way can bring the track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingProducer {
    pub(crate) match_kind: PublisherMatch,
    pub(crate) peer: SessionPeer,
}

impl PendingProducer {
    /// Also a publisher lookup not yet dispatched, which may find one.
    pub(crate) const EXACT_CLIENT: Self = Self {
        match_kind: PublisherMatch::Exact,
        peer: SessionPeer::Client,
    };
}

#[derive(Default)]
struct PendingProducers {
    total: usize,
    exact: usize,
    /// Those that can still bring a client producer: upstream SUBSCRIBEs to
    /// client sessions and publisher lookups not yet dispatched.
    client: usize,
    /// The last failure of one of those, for a relay SUBSCRIBE that waits for
    /// a client producer.
    client_failure: Option<CreationFailure>,
}

impl PendingProducers {
    fn add(&mut self, pending: PendingProducer) {
        self.total += 1;
        if pending.match_kind == PublisherMatch::Exact {
            self.exact += 1;
        }
        if pending.peer == SessionPeer::Client {
            if self.client == 0 {
                self.client_failure = None;
            }
            self.client += 1;
        }
    }

    fn end(&mut self, pending: PendingProducer, failure: Option<&CreationFailure>) {
        self.total = self.total.saturating_sub(1);
        if pending.match_kind == PublisherMatch::Exact {
            self.exact = self.exact.saturating_sub(1);
        }
        if pending.peer == SessionPeer::Client {
            self.client = self.client.saturating_sub(1);
            if failure.is_some() {
                self.client_failure = failure.cloned();
            }
        }
    }
}

pub(crate) struct Track {
    pub(crate) producers: BTreeMap<SessionId, Producer>,
    pub(crate) consumers: HashMap<(SessionId, u64), Consumer>,
    creation: watch::Sender<CreationState>,
    /// What a relay SUBSCRIBE waits for on a track that only relays feed.
    /// `Created` also while none waits.
    client_producer: watch::Sender<CreationState>,
    pending_producers: PendingProducers,
    subscribing: HashMap<SessionId, UpstreamSubscribe>,
    next_publish_wait: u64,
    last_failure: Option<CreationFailure>,
    last_producer_end: Option<PublishDoneReason>,
    /// Lookups started since a producer last joined.
    lookups: usize,
    /// The publishers sent a SUBSCRIBE since a producer last joined.
    tried: HashSet<PublisherId>,
    /// The latest client to reserve the track, named in the logs of a retried
    /// creation; `reservations` says whether a client still waits.
    waiting_client: Option<SessionId>,
    reservations: Reservations,
    pending_consumers: HashSet<SessionId>,
    pub(crate) new_group_requests: NewGroupRequestGate,
    pub(super) generation: u64,
}

impl Track {
    pub(crate) fn new(state: CreationState, generation: u64) -> Self {
        Self {
            producers: BTreeMap::new(),
            consumers: HashMap::new(),
            creation: watch::channel(state).0,
            client_producer: watch::channel(CreationState::Created).0,
            pending_producers: PendingProducers::default(),
            subscribing: HashMap::new(),
            next_publish_wait: 0,
            last_failure: None,
            last_producer_end: None,
            lookups: 0,
            tried: HashSet::new(),
            waiting_client: None,
            reservations: Reservations::default(),
            pending_consumers: HashSet::new(),
            new_group_requests: NewGroupRequestGate::default(),
            generation,
        }
    }

    pub(crate) fn is_creating(&self) -> bool {
        *self.creation.borrow() == CreationState::Creating
    }

    pub(crate) fn creation(&self) -> watch::Receiver<CreationState> {
        self.creation.subscribe()
    }

    pub(crate) fn insert_producer(
        &mut self,
        publisher_session_id: SessionId,
        mut producer: Producer,
    ) -> (bool, Option<Producer>) {
        let forward = self.upstream_forward(&producer.state);
        producer.state.forward = forward;
        let peer = producer.state.peer;
        let replaced = self.producers.insert(publisher_session_id, producer);
        self.producer_joined(peer);
        (forward, replaced)
    }

    pub(crate) fn producer_joined(&mut self, peer: SessionPeer) {
        self.lookups = 0;
        self.tried.clear();
        self.last_failure = None;
        settle(&self.creation, CreationState::Created);
        if peer == SessionPeer::Client {
            settle(&self.client_producer, CreationState::Created);
        }
    }

    pub(crate) fn has_client_producer(&self) -> bool {
        self.producers
            .values()
            .any(|producer| producer.state.peer == SessionPeer::Client)
    }

    /// For a relay SUBSCRIBE on a track without a client producer. `true`:
    /// no pending producer can bring one, so the caller must start a publisher
    /// lookup, which is counted here as a pending producer.
    pub(crate) fn await_client_producer(&mut self) -> (watch::Receiver<CreationState>, bool) {
        let start_lookup = self.pending_producers.client == 0;
        if start_lookup {
            self.pending_producers.add(PendingProducer::EXACT_CLIENT);
        }
        self.client_producer.send_replace(CreationState::Creating);
        (self.client_producer.subscribe(), start_lookup)
    }

    pub(crate) fn add_pending_producers(
        &mut self,
        pending: impl IntoIterator<Item = PendingProducer>,
    ) {
        for pending in pending {
            self.pending_producers.add(pending);
        }
    }

    pub(crate) fn begin_upstream_subscribe(
        &mut self,
        publisher_session_id: SessionId,
        pending: PendingProducer,
    ) -> bool {
        if self.producers.contains_key(&publisher_session_id)
            || self.subscribing.contains_key(&publisher_session_id)
        {
            return false;
        }
        self.subscribing.insert(
            publisher_session_id,
            UpstreamSubscribe::Unanswered {
                ended: HashMap::new(),
                publish_handled: false,
                pending,
            },
        );
        true
    }

    pub(crate) fn upstream_subscription_ended(
        &mut self,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
        end: &UpstreamEnd,
    ) -> bool {
        let Some(UpstreamSubscribe::Unanswered { ended, .. }) =
            self.subscribing.get_mut(&publisher_session_id)
        else {
            return false;
        };
        ended.insert(upstream_request_id, end.clone());
        true
    }

    /// A producer whose PUBLISH_DONE came first still joins, so that the
    /// SUBSCRIBEs waiting for the track can be answered SUBSCRIBE_OK.
    pub(crate) fn join_subscribed_producer(
        &mut self,
        publisher_session_id: SessionId,
        mut producer: Producer,
    ) {
        if let Some(UpstreamSubscribe::Unanswered { ended, .. }) =
            self.subscribing.get_mut(&publisher_session_id)
        {
            producer.held_end = ended.remove(&producer.state.subscription.request_id());
        }
        let peer = producer.state.peer;
        self.producers.insert(publisher_session_id, producer);
        self.producer_joined(peer);
        self.pass_held_ends();
    }

    fn pass_held_ends(&mut self) {
        if self.reservations.client + self.reservations.relay == 0 {
            self.producers
                .values_mut()
                .for_each(Producer::pass_held_end);
        }
    }

    pub(crate) fn end_upstream_subscribe(&mut self, publisher_session_id: SessionId) {
        self.subscribing.remove(&publisher_session_id);
    }

    /// The publisher's PUBLISH of the track took the place of the upstream
    /// SUBSCRIBE to it (draft-18 §5.1).
    pub(crate) fn take_by_publish(
        &mut self,
        publisher_session_id: SessionId,
    ) -> Option<PublishWaitId> {
        match self.subscribing.get(&publisher_session_id) {
            Some(UpstreamSubscribe::Unanswered {
                publish_handled: false,
                pending,
                ..
            }) => {
                let pending = *pending;
                let wait = PublishWaitId(self.next_publish_wait);
                self.next_publish_wait += 1;
                self.subscribing.insert(
                    publisher_session_id,
                    UpstreamSubscribe::TakenByPublish { wait, pending },
                );
                Some(wait)
            }
            _ => {
                self.subscribing.remove(&publisher_session_id);
                None
            }
        }
    }

    pub(crate) fn publish_handled(
        &mut self,
        publisher_session_id: SessionId,
    ) -> Option<PendingProducer> {
        if let Some(UpstreamSubscribe::Unanswered {
            publish_handled, ..
        }) = self.subscribing.get_mut(&publisher_session_id)
        {
            *publish_handled = true;
            return None;
        }
        self.end_publish_wait(publisher_session_id)
    }

    pub(crate) fn end_publish_wait(
        &mut self,
        publisher_session_id: SessionId,
    ) -> Option<PendingProducer> {
        let Some(UpstreamSubscribe::TakenByPublish { pending, .. }) =
            self.subscribing.get(&publisher_session_id)
        else {
            return None;
        };
        let pending = *pending;
        self.subscribing.remove(&publisher_session_id);
        Some(pending)
    }

    pub(crate) fn give_up_publish_wait(
        &mut self,
        publisher_session_id: SessionId,
        wait: PublishWaitId,
    ) -> bool {
        let waits = matches!(
            self.subscribing.get(&publisher_session_id),
            Some(UpstreamSubscribe::TakenByPublish { wait: current, .. }) if *current == wait
        );
        if waits {
            self.subscribing.remove(&publisher_session_id);
        }
        waits
    }

    pub(crate) fn awaits_publish_of(&self, publisher_session_id: SessionId) -> bool {
        matches!(
            self.subscribing.get(&publisher_session_id),
            Some(UpstreamSubscribe::TakenByPublish { .. })
        )
    }

    pub(crate) fn outlive_last_producer(&mut self, end: PublishDoneReason) -> bool {
        if self.pending_producers.exact == 0 {
            return false;
        }
        self.last_producer_end = Some(end);
        self.last_failure = None;
        self.creation.send_replace(CreationState::Creating);
        true
    }

    /// Keeps a watched track whose publisher was lost, with one pending producer
    /// that stands for the lookup the caller starts for the returned viewer.
    pub(crate) fn begin_lookup(&mut self, end: &PublishDoneReason) -> Option<SessionId> {
        let viewer_session_id = self
            .consumers
            .iter()
            .find(|(_, consumer)| consumer.peer == SessionPeer::Client)
            .map(|((session_id, _), _)| *session_id)?;
        if !end.is_publisher_lost() || !self.may_look_up() {
            return None;
        }
        self.lookups += 1;
        self.pending_producers.add(PendingProducer::EXACT_CLIENT);
        self.last_producer_end = Some(end.clone());
        self.last_failure = None;
        self.creation.send_replace(CreationState::Creating);
        Some(viewer_session_id)
    }

    /// Keeps a failed creation a client waits for, with one pending producer
    /// that stands for the lookup the caller starts for the returned client.
    pub(crate) fn begin_retry(&mut self) -> Option<SessionId> {
        if self.reservations.client == 0 || !self.may_look_up() {
            return None;
        }
        let waiting_client = self.waiting_client?;
        self.lookups += 1;
        self.pending_producers.add(PendingProducer::EXACT_CLIENT);
        Some(waiting_client)
    }

    fn may_look_up(&self) -> bool {
        self.lookups < MAX_LOOKUPS
            && !self.last_failure.as_ref().is_some_and(|failure| {
                matches!(
                    failure.code,
                    RequestErrorCode::Timeout | RequestErrorCode::MalformedTrack
                )
            })
    }

    pub(crate) fn record_tried(&mut self, publishers: impl IntoIterator<Item = PublisherId>) {
        self.tried.extend(publishers);
    }

    /// The lookup that retries a failed creation does not ask a publisher
    /// twice; one for a track that lost its producers asks every publisher.
    pub(crate) fn may_try(&self, publisher: &PublisherId) -> bool {
        self.lookups == 0 || self.last_producer_end.is_some() || !self.tried.contains(publisher)
    }

    /// Looking again at once would find nobody either.
    pub(crate) fn found_no_publisher(&mut self) {
        if self.producers.is_empty() {
            self.lookups = MAX_LOOKUPS;
        }
    }

    pub(crate) fn fail_creation(&mut self) {
        let failure = self
            .last_failure
            .take()
            .unwrap_or_else(CreationFailure::publisher_not_found);
        let _ = self.creation.send(CreationState::Failed(failure));
    }

    pub(crate) fn pending_producer_ended(
        &mut self,
        failure: Option<CreationFailure>,
        pending: PendingProducer,
    ) -> PendingProducersOutcome {
        self.pending_producers.end(pending, failure.as_ref());
        if self.pending_producers.client == 0 {
            let failure = self
                .pending_producers
                .client_failure
                .clone()
                .unwrap_or_else(CreationFailure::publisher_not_found);
            settle(&self.client_producer, CreationState::Failed(failure));
        }
        if !self.producers.is_empty() {
            return PendingProducersOutcome::Kept;
        }
        if failure.is_some() {
            self.last_failure = failure;
        }
        let waits_for_every_producer = self.last_producer_end.is_none() || self.lookups > 0;
        if self.pending_producers.exact > 0
            || (waits_for_every_producer && self.pending_producers.total > 0)
        {
            return PendingProducersOutcome::Kept;
        }
        match self.last_producer_end.take() {
            Some(end) => PendingProducersOutcome::Ended(end),
            None => PendingProducersOutcome::CreationFailed,
        }
    }

    pub(crate) fn reserve(&mut self, session_id: SessionId, peer: SessionPeer) {
        match peer {
            SessionPeer::Client => {
                self.reservations.client += 1;
                self.waiting_client = Some(session_id);
            }
            SessionPeer::Relay => self.reservations.relay += 1,
        }
    }

    pub(crate) fn release_reservation(&mut self, peer: SessionPeer) {
        let count = match peer {
            SessionPeer::Client => &mut self.reservations.client,
            SessionPeer::Relay => &mut self.reservations.relay,
        };
        *count = count.saturating_sub(1);
        self.pass_held_ends();
    }

    pub(crate) fn state(&self) -> TrackState {
        TrackState {
            producers: self
                .producers
                .iter()
                .map(|(session_id, producer)| (*session_id, producer.state.clone()))
                .collect(),
        }
    }

    pub(crate) fn publishers(&self) -> impl Iterator<Item = (SessionId, SessionPeer)> {
        self.producers
            .iter()
            .filter(|(_, producer)| producer.state.initiator == SubscriptionInitiator::Publisher)
            .map(|(session_id, producer)| (*session_id, producer.state.peer))
    }

    pub(crate) fn has_client_consumer(&self) -> bool {
        self.consumers
            .values()
            .any(|consumer| consumer.peer == SessionPeer::Client)
    }

    /// Whether a relay consumer may be served: a client producer feeds the
    /// track or an upstream SUBSCRIBE is still pending (split horizon).
    pub(crate) fn serves_relay_consumers(&self) -> bool {
        self.has_client_producer() || self.pending_producers.total > 0
    }

    pub(crate) fn downstream_remains(&self) -> bool {
        !self.consumers.is_empty() || self.reservations.client + self.reservations.relay > 0
    }

    pub(crate) fn client_remains(&self) -> bool {
        self.has_client_consumer() || self.reservations.client > 0
    }

    pub(crate) fn wants(&self, publisher_peer: SessionPeer) -> bool {
        match publisher_peer {
            SessionPeer::Client => self.downstream_remains(),
            SessionPeer::Relay => self.client_remains(),
        }
    }

    pub(crate) fn takes(
        &self,
        publisher_session_id: SessionId,
        publisher_peer: SessionPeer,
    ) -> bool {
        let is_first_creation = self.is_creating() && self.last_producer_end.is_none();
        !self.producers.contains_key(&publisher_session_id)
            && ((is_first_creation && publisher_peer == SessionPeer::Client)
                || self.wants(publisher_peer))
    }

    /// The Forward State the upstream subscription of `producer` belongs
    /// in. An on-demand one is in 1 only while a subscriber its publisher
    /// serves (see `wants`) is in Forward State 1 (draft-18 §9.5); any other
    /// stays in 1.
    pub(crate) fn upstream_forward(&self, producer: &ProducerState) -> bool {
        !producer.on_demand
            || self.consumers.values().any(|consumer| {
                consumer.delivery_control().forward
                    && (producer.peer == SessionPeer::Client
                        || consumer.peer == SessionPeer::Client)
            })
    }

    pub(crate) fn report_upstream_forward(&self, track_key: &TrackKey) {
        for producer in self.producers.values() {
            if producer.state.forward != self.upstream_forward(&producer.state) {
                producer
                    .ingest
                    .notify_publisher(SessionEvent::UpstreamForwardChanged(track_key.clone()));
            }
        }
    }

    pub(crate) fn take_upstream_forward_update(
        &mut self,
        publisher_session_id: SessionId,
    ) -> Option<(UpstreamSubscription, bool)> {
        let forward = self.upstream_forward(&self.producers.get(&publisher_session_id)?.state);
        let state = &mut self.producers.get_mut(&publisher_session_id)?.state;
        if state.forward == forward {
            return None;
        }
        state.forward = forward;
        Some((state.subscription.clone(), forward))
    }

    pub(crate) fn begin_forwarded_publish(&mut self, session_id: SessionId) -> bool {
        !self
            .consumers
            .keys()
            .any(|(consumer_session_id, _)| *consumer_session_id == session_id)
            && self.pending_consumers.insert(session_id)
    }

    pub(crate) fn end_forwarded_publish(&mut self, session_id: SessionId) {
        self.pending_consumers.remove(&session_id);
    }

    pub(crate) fn has_pending_consumers(&self) -> bool {
        !self.pending_consumers.is_empty()
    }

    pub(crate) fn has_pending_consumer(&self, session_id: SessionId) -> bool {
        self.pending_consumers.contains(&session_id)
    }
}

/// Ends the wait on `creation`, if one is on.
fn settle(creation: &watch::Sender<CreationState>, state: CreationState) {
    creation.send_if_modified(|current| {
        let creating = *current == CreationState::Creating;
        if creating {
            *current = state;
        }
        creating
    });
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TrackState {
    pub(crate) producers: BTreeMap<SessionId, ProducerState>,
}

impl TrackState {
    pub(crate) fn has_client_producer(&self) -> bool {
        self.producers
            .values()
            .any(|producer| producer.peer == SessionPeer::Client)
    }

    pub(crate) fn largest_location(&self) -> Option<Location> {
        self.producers
            .values()
            .filter_map(|producer| producer.subscription.content_exists().largest())
            .max()
    }

    pub(crate) fn expires(&self) -> Option<u64> {
        self.producers
            .values()
            .next_back()
            .and_then(|producer| producer.subscription.expires())
    }

    /// The upstream subscriptions of the publishers whose track has dynamic
    /// groups (draft-18 §12.6): the ones a NEW_GROUP_REQUEST may go to.
    pub(crate) fn dynamic_group_subscriptions(&self) -> Vec<(SessionId, UpstreamSubscription)> {
        self.producers
            .iter()
            .filter(|(_, producer)| {
                producer
                    .subscription
                    .as_moqt()
                    .track_properties()
                    .dynamic_groups()
            })
            .map(|(session_id, producer)| (*session_id, producer.subscription.clone()))
            .collect()
    }

    pub(crate) fn track_properties(&self) -> TrackProperties {
        self.producers
            .values()
            .next_back()
            .map(|producer| producer.subscription.as_moqt().track_properties().clone())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DownstreamSubscription {
    pub(crate) track_key: TrackKey,
    pub(crate) filter_type: FilterType,
    /// The Largest Location the subscription was accepted with, `None` when
    /// the track had no objects; draft-18 §5.1 calls it the Joining Location.
    pub(crate) joining_location: Option<Location>,
}

#[derive(Clone, Debug)]
pub(crate) struct ReleasedUpstreamSubscription {
    pub(crate) publisher_session_id: SessionId,
    pub(crate) subscription: UpstreamSubscription,
    pub(crate) initiator: SubscriptionInitiator,
}

#[derive(Clone, Debug)]
pub(crate) struct RemovedDownstreamSubscription {
    pub(crate) track_key: TrackKey,
    pub(crate) released_upstream_subscriptions: Vec<ReleasedUpstreamSubscription>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RemovedSessionSubscriptions {
    pub(crate) downstream_subscriptions: Vec<RemovedDownstreamSubscription>,
    pub(crate) upstream_track_keys: Vec<TrackKey>,
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use moqt::object::{KeyValuePair, VariantType};

    use super::*;
    use crate::modules::test_support::{
        directory_fixtures::{active_upstream, upstream_carrying},
        relay_harness::fixtures::subscription::{
            unknown_track_properties, upstream_subscription_with,
        },
    };

    #[test]
    fn the_newest_publishers_track_properties_replace_the_others_unmerged() {
        // Arrange: the older set holds a property the newer one lacks
        let mut older_pairs: Vec<KeyValuePair> =
            unknown_track_properties(1).iter().cloned().collect();
        older_pairs.push(KeyValuePair {
            key: 0x3A,
            value: VariantType::Even(7),
        });
        let mut older = moqt::TrackProperties::from_pairs(older_pairs);
        older.set_max_cache_duration(Some(1_000));
        let newer = moqt::TrackProperties::from_pairs(vec![KeyValuePair {
            key: 0x38,
            value: VariantType::Even(2),
        }]);
        let mut upstream_track = TrackState::default();
        upstream_track.producers.insert(1, upstream_carrying(older));
        upstream_track
            .producers
            .insert(3, upstream_carrying(newer.clone()));

        // Act
        let track_properties = upstream_track.track_properties();

        // Assert: draft-18 §2.5 forbids merging sets
        assert_eq!(track_properties, newer);
    }

    #[test]
    fn an_upstream_timeout_fails_the_creation_with_timeout() {
        // Act
        let failure = CreationFailure::from(moqt::RequestFailure::Timeout);

        // Assert
        assert_eq!(failure.code, RequestErrorCode::Timeout);
    }

    #[test]
    fn an_upstream_subscribe_error_is_relayed_verbatim() {
        // Act
        let failure = CreationFailure::from(moqt::RequestFailure::Rejected {
            request_id: 7,
            code: RequestErrorCode::Unauthorized,
            reason: "unauthorized".to_string(),
        });

        // Assert
        assert_eq!(failure.code, RequestErrorCode::Unauthorized);
        assert_eq!(failure.reason, "unauthorized");
    }

    #[test]
    fn a_relay_about_to_subscribe_wants_client_publishers_only() {
        // Arrange
        let mut track = Track::new(CreationState::Created, 0);

        // Act
        track.reserve(1, SessionPeer::Relay);

        // Assert
        assert!(track.wants(SessionPeer::Client));
        assert!(!track.wants(SessionPeer::Relay));
    }

    #[test]
    fn a_client_about_to_subscribe_wants_relay_publishers_too() {
        // Arrange
        let mut track = Track::new(CreationState::Created, 0);

        // Act
        track.reserve(1, SessionPeer::Client);

        // Assert
        assert!(track.wants(SessionPeer::Client));
        assert!(track.wants(SessionPeer::Relay));
    }

    #[test]
    fn a_track_expires_when_its_newest_publisher_says() {
        // Arrange
        let mut upstream_track = TrackState::default();
        for (session_id, expires) in [(1, 2_000), (3, 1_000)] {
            upstream_track.producers.insert(
                session_id,
                ProducerState {
                    subscription: upstream_subscription_with(0, |subscription| {
                        subscription.expires = expires;
                    }),
                    ..active_upstream(SubscriptionInitiator::Subscriber)
                },
            );
        }

        // Act / Assert: session 3 is the newest, not the one with the largest value
        assert_eq!(upstream_track.expires(), Some(1_000));
    }
}
