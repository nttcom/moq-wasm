use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use moqt::{TrackProperties, object::Location, subscribe::FilterType};
use tokio::{
    sync::{oneshot, watch},
    time::Instant,
};

use crate::modules::{
    data_plane::ingress::ingest_task::{IngestTask, UpstreamEnd},
    directory::publisher_search::{
        AttemptId, CreationFailure, CreationState, Decision, PublisherSearch, Waiters,
    },
    domain::{
        delivery_control::{DeliveryControl, ResumingDelivery},
        delivery_stats::{DeliveryCounters, DeliveryStats},
        ending_subscription::EndingSubscriptionGuard,
        new_group_request_gate::NewGroupRequestGate,
        publish_done_reason::PublishDoneReason,
        request_key::{DownstreamRequestKey, UpstreamRequestKey},
        runner_signals::DownstreamRunnerSignals,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{session_event::SessionEvent, subscription::UpstreamSubscription},
};

/// How long a SUBSCRIBE of a paused track is held for the publisher's
/// REQUEST_OK: one round trip, with room for a retransmission on a long path.
/// Past it the subscriber is told the Largest Object known so far.
pub(crate) const RESUME_ANSWER_WAIT: Duration = Duration::from_secs(1);

/// The Forward State of a producer's upstream subscription.
enum Forwarding {
    Paused,
    /// Forward State 1 is wanted and the publisher has not answered. `sent`
    /// once the update is on its way; dropping `answered` ends the waits.
    Resuming {
        deadline: Instant,
        sent: bool,
        answered: watch::Sender<()>,
    },
    Flowing,
}

impl Forwarding {
    fn resuming(sent: bool) -> Self {
        Self::Resuming {
            deadline: Instant::now() + RESUME_ANSWER_WAIT,
            sent,
            answered: watch::channel(()).0,
        }
    }

    /// The Forward State the publisher was last told.
    fn told(&self) -> bool {
        matches!(self, Self::Flowing | Self::Resuming { sent: true, .. })
    }

    /// Whether the publisher sends the track: it answered, or was asked and
    /// has been waited for long enough.
    fn is_sending(&self) -> bool {
        match self {
            Self::Paused => false,
            Self::Resuming { deadline, sent, .. } => *sent && Instant::now() >= *deadline,
            Self::Flowing => true,
        }
    }
}

/// What a SUBSCRIBE held for a resuming publisher waits for: the answer, until
/// the deadline.
pub(crate) type ResumeWait = (Instant, watch::Receiver<()>);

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
    forwarding: Forwarding,
}

impl Producer {
    pub(crate) fn new(state: ProducerState, ingest: IngestTask) -> Self {
        Self {
            state,
            ingest,
            held_end: None,
            forwarding: Forwarding::Flowing,
        }
    }

    /// Whether PUBLISH_DONE of the subscription arrived.
    pub(crate) fn upstream_ended(&self) -> bool {
        self.held_end.is_some() || self.ingest.upstream_ended()
    }

    /// Records the Largest Object of the SUBSCRIBE_OK or PUBLISH, done while
    /// the producer joins so that forgetting a departed publisher's cannot
    /// wipe it.
    fn note_reported_largest(&self) {
        if let Some(largest) = self.state.subscription.content_exists().largest() {
            self.ingest.note_largest(largest);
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

/// Applies an update to a subscription's delivery. An update that turns
/// Forward on makes the Largest Object the subscriber was told the Joining
/// Location (draft-18 §5.1).
pub(crate) fn apply_delivery(
    delivery_control_sender: &watch::Sender<DeliveryControl>,
    subscription: &mut DownstreamSubscription,
    requested: DeliveryControl,
    told_largest: Option<Option<Location>>,
) {
    let mut forward_turned_on = false;
    delivery_control_sender.send_if_modified(|control| {
        let previous = *control;
        control.apply_update(requested);
        forward_turned_on = !previous.forward && control.forward;
        *control != previous
    });
    if forward_turned_on && let Some(largest_location) = told_largest {
        subscription.joining_location = largest_location;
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
        apply_delivery(
            &self.delivery_control_sender,
            &mut self.subscription,
            requested,
            told_largest,
        );
    }

    /// The delivery control of a subscription whose update is taken and not
    /// yet applied.
    pub(crate) fn resuming_delivery(&self) -> Option<watch::Sender<DeliveryControl>> {
        self.delivery_control_sender
            .borrow()
            .resuming
            .then(|| self.delivery_control_sender.clone())
    }

    pub(crate) fn mark_resuming(&self) -> ResumingDelivery {
        ResumingDelivery::mark(self.delivery_control_sender.clone())
    }

    pub(crate) fn delivery_counters(&self) -> DeliveryCounters {
        self.delivery_stats.counters()
    }

    pub(crate) fn delivery_control(&self) -> DeliveryControl {
        *self.delivery_control_sender.borrow()
    }
}

#[derive(Default)]
struct Reservations {
    client: usize,
    relay: usize,
}

enum UpstreamSubscribe {
    Unanswered {
        /// The publisher's PUBLISH_DONEs handled meanwhile, by Request ID; they
        /// may be for its other tracks.
        ended: HashMap<u64, UpstreamEnd>,
        publish_handled: bool,
        attempt: AttemptId,
    },
    /// The publisher's PUBLISH of the track took the SUBSCRIBE's place
    /// (draft-18 §5.1), and the relay has yet to handle that PUBLISH.
    TakenByPublish(AttemptId),
}

pub(crate) struct Track {
    pub(crate) producers: BTreeMap<SessionId, Producer>,
    pub(crate) consumers: HashMap<DownstreamRequestKey, Consumer>,
    pub(crate) search: PublisherSearch,
    subscribing: HashMap<SessionId, UpstreamSubscribe>,
    /// The latest client to reserve the track, named in the logs of a retried
    /// creation; `reservations` says whether a client still waits.
    waiting_client: Option<SessionId>,
    /// The latest relay to reserve the track, named in the logs of a lookup.
    waiting_relay: Option<SessionId>,
    reservations: Reservations,
    pending_consumers: HashSet<SessionId>,
    /// The PUBLISH of each remote offer under way, one per relay.
    remote_offers: watch::Sender<Vec<UpstreamRequestKey>>,
    /// The subscribers of the SUBSCRIBEs held until a paused publisher sends
    /// the track again: they want it as a consumer in Forward State 1 does.
    resume_demand: Vec<SessionPeer>,
    pub(crate) new_group_requests: NewGroupRequestGate,
    pub(super) generation: u64,
}

impl Track {
    pub(crate) fn new(state: CreationState, generation: u64) -> Self {
        Self {
            producers: BTreeMap::new(),
            consumers: HashMap::new(),
            search: PublisherSearch::new(state),
            subscribing: HashMap::new(),
            waiting_client: None,
            waiting_relay: None,
            reservations: Reservations::default(),
            pending_consumers: HashSet::new(),
            remote_offers: watch::Sender::new(Vec::new()),
            resume_demand: Vec::new(),
            new_group_requests: NewGroupRequestGate::default(),
            generation,
        }
    }

    pub(crate) fn insert_producer(
        &mut self,
        publisher_session_id: SessionId,
        mut producer: Producer,
    ) -> (bool, Option<Producer>) {
        let forward = self.upstream_forward(&producer.state);
        if !forward {
            producer.forwarding = Forwarding::Paused;
        }
        producer.note_reported_largest();
        let peer = producer.state.peer;
        let replaced = self.producers.insert(publisher_session_id, producer);
        self.search.producer_joined(peer);
        (forward, replaced)
    }

    /// Whether the publisher's PUBLISH or SUBSCRIBE_OK `publisher` names still
    /// feeds the track.
    pub(crate) fn has_producer(&self, publisher: UpstreamRequestKey) -> bool {
        self.producers
            .get(&publisher.session_id)
            .is_some_and(|producer| {
                producer.state.subscription.request_id() == publisher.request_id
            })
    }

    pub(crate) fn has_client_producer(&self) -> bool {
        self.producers
            .values()
            .any(|producer| producer.state.peer == SessionPeer::Client)
    }

    pub(crate) fn begin_upstream_subscribe(
        &mut self,
        publisher_session_id: SessionId,
        attempt: AttemptId,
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
                attempt,
            },
        );
        true
    }

    pub(crate) fn upstream_subscription_ended(
        &mut self,
        key: UpstreamRequestKey,
        end: &UpstreamEnd,
    ) -> bool {
        let Some(UpstreamSubscribe::Unanswered { ended, .. }) =
            self.subscribing.get_mut(&key.session_id)
        else {
            return false;
        };
        ended.insert(key.request_id, end.clone());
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
        producer.note_reported_largest();
        let peer = producer.state.peer;
        self.producers.insert(publisher_session_id, producer);
        self.search.producer_joined(peer);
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
    pub(crate) fn take_by_publish(&mut self, publisher_session_id: SessionId) -> Option<AttemptId> {
        match self.subscribing.get(&publisher_session_id) {
            Some(UpstreamSubscribe::Unanswered {
                publish_handled: false,
                attempt,
                ..
            }) => {
                let attempt = *attempt;
                self.subscribing.insert(
                    publisher_session_id,
                    UpstreamSubscribe::TakenByPublish(attempt),
                );
                Some(attempt)
            }
            _ => {
                self.subscribing.remove(&publisher_session_id);
                None
            }
        }
    }

    pub(crate) fn publish_handled(&mut self, publisher_session_id: SessionId) -> Option<AttemptId> {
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
    ) -> Option<AttemptId> {
        let Some(UpstreamSubscribe::TakenByPublish(attempt)) =
            self.subscribing.get(&publisher_session_id)
        else {
            return None;
        };
        let attempt = *attempt;
        self.subscribing.remove(&publisher_session_id);
        Some(attempt)
    }

    /// Gives up the wait the attempt started, not a later attempt's.
    pub(crate) fn give_up_publish_wait(
        &mut self,
        publisher_session_id: SessionId,
        attempt: AttemptId,
    ) -> bool {
        let waits = matches!(
            self.subscribing.get(&publisher_session_id),
            Some(UpstreamSubscribe::TakenByPublish(current)) if *current == attempt
        );
        if waits {
            self.subscribing.remove(&publisher_session_id);
        }
        waits
    }

    pub(crate) fn awaits_publish_of(&self, publisher_session_id: SessionId) -> bool {
        matches!(
            self.subscribing.get(&publisher_session_id),
            Some(UpstreamSubscribe::TakenByPublish(_))
        )
    }

    fn waiters(&self, can_look_up: bool) -> Waiters {
        Waiters {
            has_producers: !self.producers.is_empty(),
            client: self
                .waiting(SessionPeer::Client)
                .filter(|_| self.client_remains()),
            relay: self
                .waiting(SessionPeer::Relay)
                .filter(|_| self.reservations.relay > 0),
            can_look_up,
        }
    }

    /// Whether a SUBSCRIBE or consumer of `peer` already waits for the track.
    pub(crate) fn awaits(&self, peer: SessionPeer) -> bool {
        self.search.waits(peer, self.waiters(false))
    }

    pub(crate) fn attempt_ended(
        &mut self,
        attempt: AttemptId,
        failure: Option<CreationFailure>,
        can_look_up: bool,
    ) -> Decision {
        let waiters = self.waiters(can_look_up);
        self.search.attempt_ended(attempt, failure, waiters)
    }

    pub(crate) fn attempt_overdue(&mut self, attempt: AttemptId, can_look_up: bool) -> Decision {
        let waiters = self.waiters(can_look_up);
        self.search.attempt_overdue(attempt, waiters)
    }

    pub(crate) fn last_producer_left(
        &mut self,
        end: PublishDoneReason,
        can_look_up: bool,
    ) -> Decision {
        // What the publishers that left were asked is outstanding nowhere.
        self.new_group_requests = NewGroupRequestGate::default();
        let waiters = self.waiters(can_look_up);
        self.search.last_producer_left(end, waiters)
    }

    /// The subscriber a lookup for `requester` is named after in the logs.
    fn waiting(&self, requester: SessionPeer) -> Option<SessionId> {
        match requester {
            SessionPeer::Client => self
                .consumers
                .iter()
                .find(|(_, consumer)| consumer.peer == SessionPeer::Client)
                .map(|(key, _)| key.session_id)
                .or(self.waiting_client),
            SessionPeer::Relay => self.waiting_relay,
        }
    }

    pub(crate) fn reserve(&mut self, session_id: SessionId, peer: SessionPeer) {
        match peer {
            SessionPeer::Client => {
                self.reservations.client += 1;
                self.waiting_client = Some(session_id);
            }
            SessionPeer::Relay => {
                self.reservations.relay += 1;
                self.waiting_relay = Some(session_id);
            }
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
            receives_the_track: self
                .producers
                .values()
                .any(|producer| producer.forwarding.is_sending()),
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
    /// track or an attempt that is not overdue (split horizon).
    pub(crate) fn serves_relay_consumers(&self) -> bool {
        self.has_client_producer() || self.search.has_fresh_attempts()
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
        !self.producers.contains_key(&publisher_session_id)
            && ((self.search.is_first_creation() && publisher_peer == SessionPeer::Client)
                || self.wants(publisher_peer))
    }

    /// The Forward State the upstream subscription of `producer` belongs
    /// in. An on-demand one is in 1 only while a subscriber its publisher
    /// serves (see `wants`) is in Forward State 1 (draft-18 §9.5); any other
    /// stays in 1.
    pub(crate) fn upstream_forward(&self, producer: &ProducerState) -> bool {
        !producer.on_demand
            || self.consumers.values().any(|consumer| {
                consumer.delivery_control().forward && producer.peer.serves(consumer.peer)
            })
            || self
                .resume_demand
                .iter()
                .any(|&peer| producer.peer.serves(peer))
    }

    /// Asks the paused publishers that serve `subscriber` to send the track
    /// again, and returns the waits for their Largest Objects. Empty when a
    /// publisher already sends it to that subscriber.
    pub(crate) fn demand_resume(
        &mut self,
        track_key: &TrackKey,
        subscriber: SessionPeer,
    ) -> Vec<ResumeWait> {
        let serves = |producer: &Producer| producer.state.peer.serves(subscriber);
        let mut waits = Vec::new();
        if self
            .producers
            .values()
            .any(|producer| serves(producer) && producer.forwarding.is_sending())
        {
            return waits;
        }
        let now = Instant::now();
        for producer in self.producers.values_mut() {
            if !serves(producer) || !producer.state.on_demand {
                continue;
            }
            if matches!(producer.forwarding, Forwarding::Paused) {
                producer.forwarding = Forwarding::resuming(false);
            }
            if let Forwarding::Resuming {
                deadline, answered, ..
            } = &producer.forwarding
                && now < *deadline
            {
                waits.push((*deadline, answered.subscribe()));
            }
        }
        if !waits.is_empty() {
            self.resume_demand.push(subscriber);
            self.report_upstream_forward(track_key);
        }
        waits
    }

    pub(crate) fn end_resume_demand(&mut self, track_key: &TrackKey, subscriber: SessionPeer) {
        if let Some(index) = self
            .resume_demand
            .iter()
            .position(|&peer| peer == subscriber)
        {
            self.resume_demand.swap_remove(index);
            self.report_upstream_forward(track_key);
        }
    }

    /// Ends the waits for `resume`, unless the publisher was paused since:
    /// that dropped its sender.
    pub(crate) fn resumed(
        &mut self,
        publisher_session_id: SessionId,
        resume: &watch::Receiver<()>,
    ) {
        if let Some(producer) = self.producers.get_mut(&publisher_session_id)
            && resume.has_changed().is_ok()
        {
            producer.forwarding = Forwarding::Flowing;
        }
    }

    pub(crate) fn report_upstream_forward(&mut self, track_key: &TrackKey) {
        let wanted: Vec<_> = self
            .producers
            .iter()
            .map(|(session_id, producer)| (*session_id, self.upstream_forward(&producer.state)))
            .collect();
        for (session_id, forward) in wanted {
            let Some(producer) = self.producers.get_mut(&session_id) else {
                continue;
            };
            if producer.forwarding.told() != forward {
                producer
                    .ingest
                    .notify_publisher(SessionEvent::UpstreamForwardChanged(track_key.clone()));
            } else if !forward {
                // A resume nobody wants any more, before it was sent.
                producer.forwarding = Forwarding::Paused;
            }
        }
    }

    /// The update to send the publisher: it turns Forward State on when it
    /// comes with what the held SUBSCRIBEs wait on, and off without.
    pub(crate) fn take_upstream_forward_update(
        &mut self,
        publisher_session_id: SessionId,
    ) -> Option<(UpstreamSubscription, Option<watch::Receiver<()>>)> {
        let forward = self.upstream_forward(&self.producers.get(&publisher_session_id)?.state);
        let producer = self.producers.get_mut(&publisher_session_id)?;
        let told = producer.forwarding.told();
        if !forward {
            producer.forwarding = Forwarding::Paused;
            return told.then(|| (producer.state.subscription.clone(), None));
        }
        if told {
            return None;
        }
        if matches!(producer.forwarding, Forwarding::Paused) {
            producer.forwarding = Forwarding::resuming(true);
        }
        let Forwarding::Resuming { sent, answered, .. } = &mut producer.forwarding else {
            unreachable!("a publisher not told Forward State 1 is paused or about to resume");
        };
        *sent = true;
        let resume = answered.subscribe();
        Some((producer.state.subscription.clone(), Some(resume)))
    }

    pub(crate) fn begin_forwarded_publish(&mut self, session_id: SessionId) -> bool {
        !self
            .consumers
            .keys()
            .any(|key| key.session_id == session_id)
            && self.pending_consumers.insert(session_id)
    }

    pub(crate) fn end_forwarded_publish(&mut self, session_id: SessionId) {
        self.pending_consumers.remove(&session_id);
    }

    pub(crate) fn begin_remote_offer(&mut self, publisher: UpstreamRequestKey) {
        self.remote_offers
            .send_modify(|offers| offers.push(publisher));
    }

    pub(crate) fn end_remote_offer(&mut self, publisher: UpstreamRequestKey) {
        self.remote_offers.send_modify(|offers| {
            if let Some(ended) = offers.iter().position(|offer| *offer == publisher) {
                offers.swap_remove(ended);
            }
        });
    }

    /// The remote offers under way, to wait on.
    pub(crate) fn remote_offers(&self) -> watch::Receiver<Vec<UpstreamRequestKey>> {
        self.remote_offers.subscribe()
    }

    pub(crate) fn has_pending_consumers(&self) -> bool {
        !self.pending_consumers.is_empty() || !self.remote_offers.borrow().is_empty()
    }

    pub(crate) fn has_pending_consumer(&self, session_id: SessionId) -> bool {
        self.pending_consumers.contains(&session_id)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TrackState {
    pub(crate) producers: BTreeMap<SessionId, ProducerState>,
    /// Whether a publisher sends the track to the relay now: otherwise the
    /// publishers may hold objects past every Largest Location known here.
    pub(crate) receives_the_track: bool,
}

impl TrackState {
    /// Whether the publisher's PUBLISH or SUBSCRIBE_OK `publisher` names still
    /// feeds the track.
    pub(crate) fn has_producer(&self, publisher: UpstreamRequestKey) -> bool {
        self.producers
            .get(&publisher.session_id)
            .is_some_and(|producer| producer.subscription.request_id() == publisher.request_id)
    }

    pub(crate) fn expires(&self) -> Option<Duration> {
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
            .filter(|(_, producer)| producer.subscription.track_properties().dynamic_groups())
            .map(|(session_id, producer)| (*session_id, producer.subscription.clone()))
            .collect()
    }

    pub(crate) fn track_properties(&self) -> TrackProperties {
        self.producers
            .values()
            .next_back()
            .map(|producer| producer.subscription.track_properties().clone())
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
mod forwarding_properties;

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
        upstream_track
            .producers
            .insert(SessionId::new(1), upstream_carrying(older));
        upstream_track
            .producers
            .insert(SessionId::new(3), upstream_carrying(newer.clone()));

        // Act
        let track_properties = upstream_track.track_properties();

        // Assert: draft-18 §2.5 forbids merging sets
        assert_eq!(track_properties, newer);
    }

    #[test]
    fn a_relay_about_to_subscribe_wants_client_publishers_only() {
        // Arrange
        let mut track = Track::new(CreationState::Created, 0);

        // Act
        track.reserve(SessionId::new(1), SessionPeer::Relay);

        // Assert
        assert!(track.wants(SessionPeer::Client));
        assert!(!track.wants(SessionPeer::Relay));
    }

    #[test]
    fn a_client_about_to_subscribe_wants_relay_publishers_too() {
        // Arrange
        let mut track = Track::new(CreationState::Created, 0);

        // Act
        track.reserve(SessionId::new(1), SessionPeer::Client);

        // Assert
        assert!(track.wants(SessionPeer::Client));
        assert!(track.wants(SessionPeer::Relay));
    }

    #[test]
    fn a_track_expires_when_its_newest_publisher_says() {
        // Arrange
        let mut upstream_track = TrackState::default();
        for (session_id, expires) in [(SessionId::new(1), 2_000), (SessionId::new(3), 1_000)] {
            upstream_track.producers.insert(
                session_id,
                ProducerState {
                    subscription: upstream_subscription_with(0, |subscription| {
                        subscription.expires = Duration::from_millis(expires);
                    }),
                    ..active_upstream(SubscriptionInitiator::Subscriber)
                },
            );
        }

        // Act / Assert: session 3 is the newest, not the one with the largest value
        assert_eq!(upstream_track.expires(), Some(Duration::from_millis(1_000)));
    }
}
