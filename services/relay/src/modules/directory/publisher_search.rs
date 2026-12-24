use std::collections::{BTreeMap, HashSet};

use moqt::RequestErrorCode;
use tokio::sync::watch;

use crate::modules::domain::{
    publish_done_reason::PublishDoneReason, publisher_id::PublisherId,
    publisher_match::PublisherMatch, session_peer::SessionPeer,
};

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

/// What waits for a track, as its search needs to know it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Waiters {
    pub(crate) has_producers: bool,
    /// A client SUBSCRIBE under way or a client consumer.
    pub(crate) client: bool,
    /// A relay holds a reservation.
    pub(crate) relay: bool,
    /// A publisher lookup can be dispatched.
    pub(crate) can_look_up: bool,
}

/// What the track does once an attempt ended or became overdue, or its last
/// producer left.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Keep,
    /// The track stays, and the caller starts the publisher lookup of the
    /// attempt, as for this peer.
    LookUp(SessionPeer, AttemptId),
    CreationFailed,
    Ended(PublishDoneReason),
}

/// Publisher lookups one search starts by itself, without a new SUBSCRIBE.
const MAX_LOOKUPS: usize = 3;

/// What one search for a producer remembers. Clients and relays each have
/// their own, so that what one asked long ago does not limit the other.
#[derive(Default)]
struct Round {
    lookups: usize,
    /// The publishers sent a SUBSCRIBE.
    tried: HashSet<PublisherId>,
    /// The publishers whose SUBSCRIBE timed out.
    timed_out: HashSet<PublisherId>,
}

/// What an upstream SUBSCRIBE under way can bring the track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Attempt {
    pub(crate) match_kind: PublisherMatch,
    pub(crate) peer: SessionPeer,
}

impl Attempt {
    /// Also a publisher lookup not yet dispatched, which may find one.
    pub(crate) const EXACT_CLIENT: Self = Self {
        match_kind: PublisherMatch::Exact,
        peer: SessionPeer::Client,
    };
}

/// Whom an attempt asks.
enum Target {
    Publisher(PublisherId),
    /// A publisher lookup not yet dispatched, run as for this peer.
    Lookup(SessionPeer),
}

impl Target {
    fn publisher(&self) -> Option<&PublisherId> {
        match self {
            Self::Publisher(publisher) => Some(publisher),
            Self::Lookup(_) => None,
        }
    }
}

struct Pending {
    attempt: Attempt,
    target: Target,
    /// Unanswered for `PATIENCE`. It refuses nobody and still brings its
    /// producer, but publishers not asked yet are looked up, and it no longer
    /// keeps relay consumers served.
    overdue: bool,
}

/// Names one attempt of one track entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AttemptId(u64);

/// Who a track could still get a producer from.
pub(crate) struct PublisherSearch {
    /// Upstream SUBSCRIBEs under way, and publisher lookups not yet dispatched.
    attempts: BTreeMap<AttemptId, Pending>,
    next_attempt: u64,
    creation: watch::Sender<CreationState>,
    /// What a relay SUBSCRIBE waits for on a track that only relays feed.
    /// `Created` also while none waits.
    client_producer: watch::Sender<CreationState>,
    last_failure: Option<CreationFailure>,
    /// The last failure of an attempt that could bring a client producer, for a
    /// relay SUBSCRIBE that waits for one.
    client_failure: Option<CreationFailure>,
    last_producer_end: Option<PublishDoneReason>,
    /// Begins anew when the track loses its last producer. Once it has a
    /// lookup, a track without a producer waits for prefix matches too.
    client_round: Round,
    /// Begins anew with each wait for a client producer.
    relay_round: Round,
}

impl PublisherSearch {
    pub(crate) fn new(state: CreationState) -> Self {
        Self {
            attempts: BTreeMap::new(),
            next_attempt: 0,
            creation: watch::channel(state).0,
            client_producer: watch::channel(CreationState::Created).0,
            last_failure: None,
            client_failure: None,
            last_producer_end: None,
            client_round: Round::default(),
            relay_round: Round::default(),
        }
    }

    /// Creating a track that has not lost a producer.
    pub(crate) fn is_first_creation(&self) -> bool {
        *self.creation.borrow() == CreationState::Creating && self.last_producer_end.is_none()
    }

    pub(crate) fn creation(&self) -> watch::Receiver<CreationState> {
        self.creation.subscribe()
    }

    /// The attempts that are not overdue.
    fn fresh(&self) -> impl Iterator<Item = &Attempt> {
        self.attempts
            .values()
            .filter(|pending| !pending.overdue)
            .map(|pending| &pending.attempt)
    }

    pub(crate) fn has_fresh_attempts(&self) -> bool {
        self.fresh().next().is_some()
    }

    fn has_client_attempt(&self) -> bool {
        self.attempts
            .values()
            .any(|pending| pending.attempt.peer == SessionPeer::Client)
    }

    fn has_fresh_client_attempt(&self) -> bool {
        self.fresh()
            .any(|attempt| attempt.peer == SessionPeer::Client)
    }

    /// Whether the track waits for `attempt`: one that lost its producers
    /// waits for exact matches only, until it looks up publishers again.
    fn counts(&self, attempt: &Attempt) -> bool {
        self.last_producer_end.is_none()
            || self.client_round.lookups > 0
            || attempt.match_kind == PublisherMatch::Exact
    }

    fn has_fresh_counted_attempt(&self) -> bool {
        self.fresh().any(|attempt| self.counts(attempt))
    }

    fn has_counted_attempt(&self) -> bool {
        self.attempts
            .values()
            .any(|pending| self.counts(&pending.attempt))
    }

    pub(crate) fn start_lookup(&mut self, requester: SessionPeer) -> AttemptId {
        self.insert(Attempt::EXACT_CLIENT, Target::Lookup(requester))
    }

    /// Starts the attempt of a SUBSCRIBE to `publisher`.
    pub(crate) fn start_for(&mut self, publisher: PublisherId, attempt: Attempt) -> AttemptId {
        self.client_round.tried.insert(publisher.clone());
        self.relay_round.tried.insert(publisher.clone());
        self.insert(attempt, Target::Publisher(publisher))
    }

    fn insert(&mut self, attempt: Attempt, target: Target) -> AttemptId {
        if attempt.peer == SessionPeer::Client
            && !self.has_client_attempt()
            && *self.client_producer.borrow() != CreationState::Creating
        {
            self.client_failure = None;
        }
        let id = AttemptId(self.next_attempt);
        self.next_attempt += 1;
        self.attempts.insert(
            id,
            Pending {
                attempt,
                target,
                overdue: false,
            },
        );
        id
    }

    pub(crate) fn producer_joined(&mut self, peer: SessionPeer) {
        self.last_failure = None;
        settle(&self.creation, CreationState::Created);
        if peer == SessionPeer::Client {
            settle(&self.client_producer, CreationState::Created);
        }
    }

    /// For a relay SUBSCRIBE on a track without a client producer. An
    /// `AttemptId` means no attempt that is not overdue can bring one, so the
    /// caller must start the publisher lookup it names.
    pub(crate) fn await_client_producer(
        &mut self,
    ) -> (watch::Receiver<CreationState>, Option<AttemptId>) {
        self.relay_round = Round {
            // Those still asked are part of this search.
            tried: self
                .attempts
                .values()
                .filter_map(|pending| pending.target.publisher().cloned())
                .collect(),
            ..Round::default()
        };
        let lookup = (!self.has_fresh_client_attempt()).then(|| {
            self.relay_round.lookups += 1;
            self.start_lookup(SessionPeer::Relay)
        });
        self.client_producer.send_replace(CreationState::Creating);
        (self.client_producer.subscribe(), lookup)
    }

    /// For a client SUBSCRIBE on a track without a producer. An `AttemptId`
    /// means only overdue attempts are left to wait for, so the caller must
    /// start the publisher lookup it names.
    pub(crate) fn look_up_for_arriving_client(&mut self) -> Option<AttemptId> {
        (!self.has_fresh_counted_attempt()).then(|| {
            self.client_round.lookups += 1;
            self.start_lookup(SessionPeer::Client)
        })
    }

    /// Whether an attempt keeps the track whose last producer ended with `end`,
    /// with nothing else to do for it.
    pub(crate) fn outlive_last_producer(&mut self, end: PublishDoneReason) -> bool {
        if !self
            .fresh()
            .any(|attempt| attempt.match_kind == PublisherMatch::Exact)
        {
            return false;
        }
        self.note_last_producer(end);
        self.creation.send_replace(CreationState::Creating);
        true
    }

    pub(crate) fn last_producer_left(
        &mut self,
        end: PublishDoneReason,
        waiters: Waiters,
    ) -> Decision {
        self.note_last_producer(end);
        let decision = self.decide(waiters, None);
        // A track that ends at once keeps `Created`, so that a SUBSCRIBE still
        // resuming from the creation looks the track up again.
        if !matches!(decision, Decision::Ended(_)) {
            self.creation.send_replace(CreationState::Creating);
        }
        decision
    }

    fn note_last_producer(&mut self, end: PublishDoneReason) {
        self.last_producer_end = Some(end);
        self.last_failure = None;
        self.client_round = Round::default();
    }

    fn may_look_up(&self, round: &Round) -> bool {
        round.lookups < MAX_LOOKUPS
            && !self
                .last_failure
                .as_ref()
                .is_some_and(|failure| failure.code == RequestErrorCode::MalformedTrack)
    }

    /// Whether a lookup for `requester` asks `publisher`: never one that is
    /// overdue or timed out in its search. A client's lookup for a track that
    /// lost its producers asks every other publisher; any other, once the
    /// search has a lookup, only those it has not sent a SUBSCRIBE.
    pub(crate) fn may_try(&self, publisher: &PublisherId, requester: SessionPeer) -> bool {
        let (round, asks_again) = match requester {
            SessionPeer::Client => (&self.client_round, self.last_producer_end.is_some()),
            SessionPeer::Relay => (&self.relay_round, false),
        };
        !round.timed_out.contains(publisher)
            && !self
                .attempts
                .values()
                .any(|pending| pending.overdue && pending.target.publisher() == Some(publisher))
            && (round.lookups == 0 || asks_again || !round.tried.contains(publisher))
    }

    pub(crate) fn fail_creation(&mut self) {
        let failure = self
            .last_failure
            .take()
            .unwrap_or_else(CreationFailure::publisher_not_found);
        settle(&self.creation, CreationState::Failed(failure));
    }

    pub(crate) fn attempt_ended(
        &mut self,
        id: AttemptId,
        failure: Option<CreationFailure>,
        waiters: Waiters,
    ) -> Decision {
        let Some(ended) = self.attempts.remove(&id) else {
            return Decision::Keep;
        };
        if let Some(failure) = &failure {
            if ended.attempt.peer == SessionPeer::Client {
                self.client_failure = Some(failure.clone());
            }
            if failure.code == RequestErrorCode::Timeout {
                let publisher = ended.target.publisher().cloned();
                self.client_round.timed_out.extend(publisher.clone());
                self.relay_round.timed_out.extend(publisher);
            }
        }
        if !waiters.has_producers && failure.is_some() {
            self.last_failure = failure;
        }
        let looked_up_for = match ended.target {
            Target::Lookup(requester) => Some(requester),
            Target::Publisher(_) => None,
        };
        self.decide(waiters, looked_up_for)
    }

    pub(crate) fn attempt_overdue(&mut self, id: AttemptId, waiters: Waiters) -> Decision {
        match self.attempts.get_mut(&id) {
            Some(pending) if !pending.overdue => pending.overdue = true,
            _ => return Decision::Keep,
        }
        self.decide(waiters, None)
    }

    /// Publishers not asked yet are looked up once nothing fresh can feed a
    /// client SUBSCRIBE or consumer, or the relays waiting for a client
    /// producer. The end of a lookup (`looked_up_for`) starts one only for the
    /// other kind of waiter, and only if its search has had none. The track
    /// stays while a counted attempt is left, whoever waits.
    fn decide(&mut self, waiters: Waiters, looked_up_for: Option<SessionPeer>) -> Decision {
        let may_follow = |requester, round: &Round| {
            looked_up_for.is_none_or(|asked| asked != requester && round.lookups == 0)
        };
        let mut lookup = None;
        if waiters.can_look_up {
            if !waiters.has_producers
                && waiters.client
                && !self.has_fresh_counted_attempt()
                && may_follow(SessionPeer::Client, &self.client_round)
                && self.may_look_up(&self.client_round)
                && self
                    .last_producer_end
                    .as_ref()
                    .is_none_or(PublishDoneReason::is_publisher_lost)
            {
                self.client_round.lookups += 1;
                let attempt = self.start_lookup(SessionPeer::Client);
                lookup = Some((SessionPeer::Client, attempt));
            } else if waiters.relay
                && may_follow(SessionPeer::Relay, &self.relay_round)
                && *self.client_producer.borrow() == CreationState::Creating
                && !self.has_fresh_client_attempt()
                && self.may_look_up(&self.relay_round)
            {
                self.relay_round.lookups += 1;
                let attempt = self.start_lookup(SessionPeer::Relay);
                lookup = Some((SessionPeer::Relay, attempt));
            }
        }
        if !self.has_client_attempt() {
            let failure = self
                .client_failure
                .clone()
                .unwrap_or_else(CreationFailure::publisher_not_found);
            settle(&self.client_producer, CreationState::Failed(failure));
        }
        if let Some((peer, attempt)) = lookup {
            return Decision::LookUp(peer, attempt);
        }
        let relay_waits =
            waiters.relay && *self.client_producer.borrow() == CreationState::Creating;
        if waiters.has_producers || self.has_counted_attempt() || relay_waits {
            return Decision::Keep;
        }
        match self.last_producer_end.take() {
            Some(end) => Decision::Ended(end),
            None => Decision::CreationFailed,
        }
    }

    #[cfg(test)]
    pub(crate) fn attempts(&self) -> impl Iterator<Item = &Attempt> {
        self.attempts.values().map(|pending| &pending.attempt)
    }

    #[cfg(test)]
    pub(crate) fn overdue_attempts(&self) -> usize {
        self.attempts.len() - self.fresh().count()
    }

    #[cfg(test)]
    pub(crate) fn client_producer_state(&self) -> CreationState {
        self.client_producer.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn lost_a_producer(&self) -> bool {
        self.last_producer_end.is_some()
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

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*, sample::Index};

    use super::*;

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

    const BOTH_WAIT: Waiters = Waiters {
        has_producers: false,
        client: true,
        relay: true,
        can_look_up: true,
    };

    #[test]
    fn a_track_nobody_has_costs_one_lookup() {
        // Arrange
        let mut search = PublisherSearch::new(CreationState::Creating);
        let lookup = search.look_up_for_arriving_client().unwrap();
        let waiters = Waiters {
            relay: false,
            ..BOTH_WAIT
        };

        // Act
        let decision = search.attempt_ended(lookup, None, waiters);

        // Assert
        assert_eq!(decision, Decision::CreationFailed);
    }

    #[test]
    fn every_relay_subscribe_that_waits_begins_a_search() {
        // Arrange: a silent publisher and one that refused the first relay
        let [silent, refusing] = [1, 2].map(PublisherId::Session);
        let mut search = PublisherSearch::new(CreationState::Created);
        let (_wait, lookup) = search.await_client_producer();
        let overdue = search.start_for(silent, Attempt::EXACT_CLIENT);
        let refused = search.start_for(refusing.clone(), Attempt::EXACT_CLIENT);
        let waiters = Waiters {
            client: false,
            ..BOTH_WAIT
        };
        search.attempt_ended(lookup.unwrap(), None, waiters);
        search.attempt_ended(
            refused,
            Some(CreationFailure::publisher_not_found()),
            waiters,
        );
        search.attempt_overdue(overdue, waiters);

        // Act: the next relay, after the first one cancelled
        search.await_client_producer();

        // Assert
        assert!(search.may_try(&refusing, SessionPeer::Relay));
    }

    #[test]
    fn a_clients_lookup_is_followed_by_the_relays_own() {
        // Arrange: a relay starts to wait while a client's lookup is under way
        let mut search = PublisherSearch::new(CreationState::Creating);
        let client_lookup = search.look_up_for_arriving_client().unwrap();
        search.await_client_producer();

        // Act
        let decision = search.attempt_ended(client_lookup, None, BOTH_WAIT);

        // Assert: one lookup each, and nobody has the track
        let Decision::LookUp(SessionPeer::Relay, relay_lookup) = decision else {
            panic!("the relay should have its lookup, got {decision:?}");
        };
        assert_eq!(
            search.attempt_ended(relay_lookup, None, BOTH_WAIT),
            Decision::CreationFailed
        );
    }

    #[derive(Clone, Debug)]
    enum Operation {
        Start(Attempt),
        AwaitClientProducer,
        End(Index, bool),
        EndAgain(Index),
        Overdue(Index),
        LastProducerLeft,
        ProducerJoined(SessionPeer),
        ArrivingClient,
    }

    fn operation() -> impl Strategy<Value = Operation> {
        let peer = || prop_oneof![Just(SessionPeer::Client), Just(SessionPeer::Relay)];
        let match_kind = prop_oneof![Just(PublisherMatch::Exact), Just(PublisherMatch::Prefix)];
        prop_oneof![
            (match_kind, peer())
                .prop_map(|(match_kind, peer)| Operation::Start(Attempt { match_kind, peer })),
            Just(Operation::AwaitClientProducer),
            (any::<Index>(), any::<bool>()).prop_map(|(pick, fails)| Operation::End(pick, fails)),
            any::<Index>().prop_map(Operation::EndAgain),
            peer().prop_map(Operation::ProducerJoined),
            any::<Index>().prop_map(Operation::Overdue),
            Just(Operation::LastProducerLeft),
            Just(Operation::ArrivingClient),
        ]
    }

    fn waiters() -> impl Strategy<Value = Waiters> {
        any::<(bool, bool, bool)>().prop_map(|(has_producers, client, relay)| Waiters {
            has_producers,
            client,
            relay,
            can_look_up: true,
        })
    }

    proptest! {
        #[test]
        fn a_search_ends_each_attempt_once_and_bounds_its_lookups(
            operations in vec((operation(), waiters()), 1..60),
        ) {
            // Arrange
            let mut search = PublisherSearch::new(CreationState::Creating);
            let (mut live, mut ended) = (Vec::new(), Vec::new());
            let (mut client_lookups, mut relay_lookups) = (0, 0);

            for (operation, waiters) in operations {
                // Act: a search begins anew, and its lookups with it
                match operation {
                    Operation::LastProducerLeft => client_lookups = 0,
                    Operation::AwaitClientProducer => relay_lookups = 0,
                    _ => {}
                }
                let decision = match operation {
                    Operation::Start(attempt) => {
                        let publisher = PublisherId::Session(1);
                        live.push(search.start_for(publisher, attempt));
                        None
                    }
                    Operation::AwaitClientProducer => {
                        live.extend(search.await_client_producer().1);
                        None
                    }
                    Operation::ArrivingClient => {
                        live.extend(search.look_up_for_arriving_client());
                        None
                    }
                    Operation::End(pick, fails) if !live.is_empty() => {
                        let id = live.remove(pick.index(live.len()));
                        let failure = fails.then(CreationFailure::lookup_failed);
                        ended.push(id);
                        Some(search.attempt_ended(id, failure, waiters))
                    }
                    Operation::Overdue(pick) if !live.is_empty() => {
                        Some(search.attempt_overdue(live[pick.index(live.len())], waiters))
                    }
                    Operation::EndAgain(pick) if !ended.is_empty() => {
                        let id = ended[pick.index(ended.len())];
                        let failure = Some(CreationFailure::lookup_failed());
                        let decision = search.attempt_ended(id, failure, waiters);
                        prop_assert_eq!(&decision, &Decision::Keep);
                        prop_assert_eq!(search.attempt_overdue(id, waiters), Decision::Keep);
                        None
                    }
                    Operation::End(..) | Operation::EndAgain(_) | Operation::Overdue(_) => None,
                    Operation::ProducerJoined(peer) => {
                        search.producer_joined(peer);
                        None
                    }
                    Operation::LastProducerLeft => {
                        let end = PublishDoneReason::publisher_session_closed();
                        Some(search.last_producer_left(end, waiters))
                    }
                };
                if let Some(Decision::LookUp(peer, lookup)) = decision {
                    match peer {
                        SessionPeer::Client => client_lookups += 1,
                        SessionPeer::Relay => relay_lookups += 1,
                    }
                    live.push(lookup);
                }

                // Assert
                prop_assert_eq!(search.attempts().count(), live.len());
                prop_assert!(client_lookups <= MAX_LOOKUPS);
                prop_assert!(relay_lookups <= MAX_LOOKUPS);
                prop_assert!(
                    search.client_producer_state() != CreationState::Creating
                        || search.has_client_attempt(),
                    "a relay SUBSCRIBE waits for nothing"
                );
            }
        }
    }
}
