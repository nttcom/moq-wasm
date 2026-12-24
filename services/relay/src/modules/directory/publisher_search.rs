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

/// Publisher lookups one round starts by itself; the one of a new SUBSCRIBE
/// does not count.
const MAX_LOOKUPS: usize = 3;

/// What one search for a producer remembers. Clients and relays each have
/// their own, so that what one asked long ago does not limit the other.
#[derive(Default)]
struct Round {
    /// Something happened that no lookup of this kind has covered. The end of
    /// a lookup is not one.
    owes_lookup: bool,
    automatic_lookups: usize,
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
    /// Set by a client lookup since the last producer left. A track without a
    /// producer then waits for prefix matches too.
    looked_up_since_loss: bool,
    /// The last producer ended for a reason other than a lost publisher, and
    /// no client SUBSCRIBE has arrived since: no client lookup starts.
    awaits_arrival: bool,
    /// Begins anew with each client SUBSCRIBE that waits, and when the track
    /// loses its last producer.
    client_round: Round,
    /// Begins anew with each relay SUBSCRIBE that waits.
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
            looked_up_since_loss: false,
            awaits_arrival: false,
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
            || self.looked_up_since_loss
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
        match requester {
            SessionPeer::Client => {
                self.client_round.owes_lookup = false;
                self.looked_up_since_loss = true;
            }
            SessionPeer::Relay => self.relay_round.owes_lookup = false,
        }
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

    /// Begins the round of a SUBSCRIBE of `peer` that has to wait.
    fn new_round(&mut self, peer: SessionPeer) {
        let looking_up = self.attempts.values().any(
            |pending| matches!(pending.target, Target::Lookup(requester) if requester == peer),
        );
        // Those still asked are part of this search.
        let tried = self
            .attempts
            .values()
            .filter_map(|pending| pending.target.publisher().cloned())
            .collect();
        let round = match peer {
            SessionPeer::Client => &mut self.client_round,
            SessionPeer::Relay => &mut self.relay_round,
        };
        *round = Round {
            // A lookup under way covers this SUBSCRIBE, not what an earlier
            // one is still owed.
            owes_lookup: round.owes_lookup || !looking_up,
            tried,
            ..Round::default()
        };
    }

    /// For a relay SUBSCRIBE on a track without a client producer. An
    /// `AttemptId` means no attempt that is not overdue can bring one, so the
    /// caller must start the publisher lookup it names.
    pub(crate) fn await_client_producer(
        &mut self,
    ) -> (watch::Receiver<CreationState>, Option<AttemptId>) {
        self.new_round(SessionPeer::Relay);
        let lookup =
            (!self.has_fresh_client_attempt()).then(|| self.start_lookup(SessionPeer::Relay));
        self.client_producer.send_replace(CreationState::Creating);
        (self.client_producer.subscribe(), lookup)
    }

    /// For a client SUBSCRIBE on a track without a producer. An `AttemptId`
    /// means only overdue attempts are left to wait for, so the caller must
    /// start the publisher lookup it names.
    pub(crate) fn look_up_for_arriving_client(&mut self) -> Option<AttemptId> {
        self.awaits_arrival = false;
        self.new_round(SessionPeer::Client);
        (!self.has_fresh_counted_attempt()).then(|| self.start_lookup(SessionPeer::Client))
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
        let decision = self.decide(waiters);
        // A track that ends at once keeps `Created`, so that a SUBSCRIBE still
        // resuming from the creation looks the track up again.
        if !matches!(decision, Decision::Ended(_)) {
            self.creation.send_replace(CreationState::Creating);
        }
        decision
    }

    fn note_last_producer(&mut self, end: PublishDoneReason) {
        self.awaits_arrival = !end.is_publisher_lost();
        self.looked_up_since_loss = false;
        self.last_producer_end = Some(end);
        self.last_failure = None;
        self.client_round = Round {
            owes_lookup: true,
            ..Round::default()
        };
    }

    fn may_look_up(&self, round: &Round) -> bool {
        round.owes_lookup
            && round.automatic_lookups < MAX_LOOKUPS
            && !self
                .last_failure
                .as_ref()
                .is_some_and(|failure| failure.code == RequestErrorCode::MalformedTrack)
    }

    /// Whether a lookup for `requester` asks `publisher`: never one that is
    /// overdue or timed out in its round. A client's lookup for a track that
    /// lost its producers asks every other publisher; any other, only those
    /// not sent a SUBSCRIBE in its round.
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
            && (asks_again || !round.tried.contains(publisher))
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
        if ended.target.publisher().is_some() {
            self.owe_lookups(ended.attempt.peer);
        }
        self.decide(waiters)
    }

    pub(crate) fn attempt_overdue(&mut self, id: AttemptId, waiters: Waiters) -> Decision {
        let publisher_peer = match self.attempts.get_mut(&id) {
            Some(pending) if !pending.overdue => {
                pending.overdue = true;
                pending.attempt.peer
            }
            _ => return Decision::Keep,
        };
        self.owe_lookups(publisher_peer);
        self.decide(waiters)
    }

    /// A SUBSCRIBE to a publisher ended or became overdue. Relays wait for a
    /// client producer only, so only a client publisher's is news to them; for
    /// the same reason the loss of the last producer, a relay's whenever one
    /// waits, owes them nothing.
    fn owe_lookups(&mut self, publisher_peer: SessionPeer) {
        self.client_round.owes_lookup = true;
        if publisher_peer == SessionPeer::Client {
            self.relay_round.owes_lookup = true;
        }
    }

    /// A publisher lookup owed to a waiter starts once nothing fresh can feed
    /// its client SUBSCRIBE or consumer, or the relays waiting for a client
    /// producer. The track stays while a counted attempt is left, whoever
    /// waits.
    fn decide(&mut self, waiters: Waiters) -> Decision {
        let mut lookup = None;
        if waiters.can_look_up {
            let requester = if !waiters.has_producers
                && waiters.client
                && !self.awaits_arrival
                && !self.has_fresh_counted_attempt()
                && self.may_look_up(&self.client_round)
            {
                Some(SessionPeer::Client)
            } else if waiters.relay
                && *self.client_producer.borrow() == CreationState::Creating
                && !self.has_fresh_client_attempt()
                && self.may_look_up(&self.relay_round)
            {
                Some(SessionPeer::Relay)
            } else {
                None
            };
            lookup = requester.map(|requester| {
                match requester {
                    SessionPeer::Client => self.client_round.automatic_lookups += 1,
                    SessionPeer::Relay => self.relay_round.automatic_lookups += 1,
                }
                (requester, self.start_lookup(requester))
            });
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

    #[test]
    fn a_viewer_arriving_during_the_relays_lookup_gets_its_own() {
        // Arrange: a viewer and a relay wait, the clients have had a lookup and
        // the relay's own lookup runs
        let mut search = PublisherSearch::new(CreationState::Creating);
        let client_lookup = search.look_up_for_arriving_client().unwrap();
        search.await_client_producer();
        let Decision::LookUp(SessionPeer::Relay, relay_lookup) =
            search.attempt_ended(client_lookup, None, BOTH_WAIT)
        else {
            panic!("the relay should have its lookup");
        };

        // Act: the second viewer arrives, and the relay's lookup finds nobody
        search.look_up_for_arriving_client();
        let decision = search.attempt_ended(relay_lookup, None, BOTH_WAIT);

        // Assert
        assert!(
            matches!(decision, Decision::LookUp(SessionPeer::Client, _)),
            "the second viewer was not looked up for: {decision:?}"
        );
    }

    #[derive(Clone, Debug)]
    enum Operation {
        Start(Attempt),
        AwaitClientProducer,
        End(Index, Option<RequestErrorCode>),
        EndAgain(Index),
        Overdue(Index),
        LastProducerLeft { publisher_lost: bool },
        ProducerJoined(SessionPeer),
        ArrivingClient,
    }

    fn operation() -> impl Strategy<Value = Operation> {
        let peer = || prop_oneof![Just(SessionPeer::Client), Just(SessionPeer::Relay)];
        let match_kind = prop_oneof![Just(PublisherMatch::Exact), Just(PublisherMatch::Prefix)];
        let failure = prop_oneof![
            3 => Just(None),
            3 => Just(Some(RequestErrorCode::InternalError)),
            1 => Just(Some(RequestErrorCode::Timeout)),
            1 => Just(Some(RequestErrorCode::MalformedTrack)),
        ];
        prop_oneof![
            3 => (match_kind, peer())
                .prop_map(|(match_kind, peer)| Operation::Start(Attempt { match_kind, peer })),
            2 => Just(Operation::AwaitClientProducer),
            8 => (any::<Index>(), failure).prop_map(|(pick, code)| Operation::End(pick, code)),
            1 => any::<Index>().prop_map(Operation::EndAgain),
            1 => peer().prop_map(Operation::ProducerJoined),
            3 => any::<Index>().prop_map(Operation::Overdue),
            1 => any::<bool>()
                .prop_map(|publisher_lost| Operation::LastProducerLeft { publisher_lost }),
            4 => Just(Operation::ArrivingClient),
        ]
    }

    /// Whom a live attempt of the test asks.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Asked {
        Publisher(SessionPeer),
        Lookup(SessionPeer),
    }

    /// What the SUBSCRIBEs of one kind that wait were given.
    struct Waiting {
        /// A lookup of the kind was under way or started since the last one
        /// arrived.
        covered: bool,
        /// One was under way at its arrival, or started, since the last end of
        /// a publisher attempt that could serve them.
        covered_every_end: bool,
    }

    /// Another SUBSCRIBE of `kind` waits.
    fn arrive(waiting: &mut Option<Waiting>, kind: SessionPeer, live: &[(AttemptId, Asked)]) {
        let under_way = live.iter().any(|(_, asked)| *asked == Asked::Lookup(kind));
        let covered_every_end = waiting
            .as_ref()
            .is_none_or(|waiting| waiting.covered_every_end);
        *waiting = Some(Waiting {
            covered: under_way,
            covered_every_end,
        });
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]

        #[test]
        fn a_search_ends_each_attempt_once_and_refuses_only_after_a_lookup(
            operations in vec((operation(), any::<(bool, bool)>()), 1..60),
        ) {
            // Arrange
            let mut search = PublisherSearch::new(CreationState::Creating);
            let mut live: Vec<(AttemptId, Asked)> = Vec::new();
            let mut ended = Vec::new();
            // Lookups `decide` started since the kind's last SUBSCRIBE or, for
            // clients, the last producer left.
            let (mut client_lookups, mut relay_lookups) = (0, 0);
            let (mut has_producers, mut has_client_producer) = (false, false);
            let mut waiting: Option<Waiting> = None;
            let mut waiting_relays: Option<Waiting> = None;

            for (operation, (other_clients, other_relays)) in operations {
                // Act
                match operation {
                    Operation::LastProducerLeft { .. } if has_producers => client_lookups = 0,
                    Operation::ArrivingClient if !has_producers => {
                        client_lookups = 0;
                        arrive(&mut waiting, SessionPeer::Client, &live);
                    }
                    Operation::AwaitClientProducer if !has_client_producer => {
                        relay_lookups = 0;
                        arrive(&mut waiting_relays, SessionPeer::Relay, &live);
                    }
                    _ => {}
                }
                let waiters = Waiters {
                    has_producers,
                    client: waiting.is_some() || other_clients,
                    relay: waiting_relays.is_some() || other_relays,
                    can_look_up: true,
                };
                let (mut client_lookup_started, mut relay_lookup_started) = (false, false);
                let decision = match operation {
                    Operation::Start(attempt) => {
                        let publisher = PublisherId::Session(1);
                        let id = search.start_for(publisher, attempt);
                        live.push((id, Asked::Publisher(attempt.peer)));
                        None
                    }
                    Operation::AwaitClientProducer if !has_client_producer => {
                        let lookup = search.await_client_producer().1;
                        relay_lookup_started = lookup.is_some();
                        live.extend(lookup.map(|id| (id, Asked::Lookup(SessionPeer::Relay))));
                        None
                    }
                    Operation::ArrivingClient if !has_producers => {
                        let lookup = search.look_up_for_arriving_client();
                        client_lookup_started = lookup.is_some();
                        live.extend(lookup.map(|id| (id, Asked::Lookup(SessionPeer::Client))));
                        None
                    }
                    Operation::End(pick, code) if !live.is_empty() => {
                        let (id, asked) = live.remove(pick.index(live.len()));
                        ended.push(id);
                        if let Asked::Publisher(peer) = asked {
                            if let Some(waiting) = &mut waiting {
                                waiting.covered_every_end = false;
                            }
                            if peer == SessionPeer::Client
                                && let Some(waiting) = &mut waiting_relays
                            {
                                waiting.covered_every_end = false;
                            }
                        }
                        let failure = code.map(|code| CreationFailure {
                            code,
                            reason: String::new(),
                        });
                        Some(search.attempt_ended(id, failure, waiters))
                    }
                    // Only a SUBSCRIBE to a publisher becomes overdue.
                    Operation::Overdue(pick) if !live.is_empty() => {
                        let (id, asked) = live[pick.index(live.len())];
                        matches!(asked, Asked::Publisher(_))
                            .then(|| search.attempt_overdue(id, waiters))
                    }
                    Operation::EndAgain(pick) if !ended.is_empty() => {
                        let id = ended[pick.index(ended.len())];
                        let failure = Some(CreationFailure::lookup_failed());
                        let decision = search.attempt_ended(id, failure, waiters);
                        prop_assert_eq!(&decision, &Decision::Keep);
                        prop_assert_eq!(search.attempt_overdue(id, waiters), Decision::Keep);
                        None
                    }
                    Operation::ProducerJoined(peer) => {
                        search.producer_joined(peer);
                        has_producers = true;
                        waiting = None;
                        if peer == SessionPeer::Client {
                            has_client_producer = true;
                            waiting_relays = None;
                        }
                        None
                    }
                    Operation::LastProducerLeft { publisher_lost } if has_producers => {
                        (has_producers, has_client_producer) = (false, false);
                        let end = if publisher_lost {
                            PublishDoneReason::publisher_session_closed()
                        } else {
                            PublishDoneReason {
                                status_code: moqt::publish::PublishDoneCode::TrackEnded,
                                error_reason: String::new(),
                            }
                        };
                        let waiters = Waiters { has_producers, ..waiters };
                        Some(search.last_producer_left(end, waiters))
                    }
                    _ => None,
                };
                if let Some(Decision::LookUp(peer, lookup)) = &decision {
                    match peer {
                        SessionPeer::Client => {
                            client_lookups += 1;
                            client_lookup_started = true;
                        }
                        SessionPeer::Relay => {
                            relay_lookups += 1;
                            relay_lookup_started = true;
                        }
                    }
                    live.push((*lookup, Asked::Lookup(*peer)));
                }
                for (started, waiting) in [
                    (client_lookup_started, &mut waiting),
                    (relay_lookup_started, &mut waiting_relays),
                ] {
                    if started && let Some(waiting) = waiting {
                        waiting.covered = true;
                        waiting.covered_every_end = true;
                    }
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
                let malformed = search.last_failure.as_ref().is_some_and(|failure| {
                    failure.code == RequestErrorCode::MalformedTrack
                });
                let track_gone =
                    matches!(decision, Some(Decision::CreationFailed | Decision::Ended(_)));
                let relays_refused = matches!(
                    search.client_producer_state(),
                    CreationState::Failed(_)
                );
                for (kind, refused, waiting, lookups) in [
                    ("viewer", track_gone, &waiting, client_lookups),
                    ("relay", relays_refused, &waiting_relays, relay_lookups),
                ] {
                    if let Some(waiting) = waiting
                        && refused
                        && !malformed
                    {
                        prop_assert!(waiting.covered, "a {kind} was refused without a lookup");
                        prop_assert!(
                            lookups >= MAX_LOOKUPS || waiting.covered_every_end,
                            "a {kind} was refused without a lookup after a publisher ended"
                        );
                    }
                }
                if relays_refused {
                    waiting_relays = None;
                }
                if track_gone {
                    // The track is gone.
                    break;
                }
            }
        }
    }
}
