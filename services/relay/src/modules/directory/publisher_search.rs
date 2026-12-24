use std::collections::{BTreeMap, HashMap};

use moqt::RequestErrorCode;
use tokio::sync::watch;

use crate::modules::domain::{
    publish_done_reason::PublishDoneReason, publisher_id::PublisherId,
    publisher_match::PublisherMatch, session_id::SessionId, session_peer::SessionPeer,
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
    /// A client with a SUBSCRIBE under way or a consumer.
    pub(crate) client: Option<SessionId>,
    /// A relay holding a reservation.
    pub(crate) relay: Option<SessionId>,
    /// A publisher lookup can be dispatched.
    pub(crate) can_look_up: bool,
}

/// What the track does once an attempt ended or became overdue, or its last
/// producer left.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Keep,
    /// The track stays, and the caller starts the publisher lookup of the
    /// attempt, as for this peer, on behalf of this waiting session.
    LookUp(SessionPeer, AttemptId, SessionId),
    CreationFailed,
    Ended(PublishDoneReason),
}

/// Times the lookups of a client round on a track whose publisher was lost ask
/// one publisher. Every refusal owes another lookup, so without a limit one that
/// keeps refusing is asked for ever. More than once, because a relay that refuses
/// may have the publisher by the next lookup.
const MAX_LOOKUPS: usize = 3;

/// The search of one kind, from the first SUBSCRIBE that waits, or the loss of
/// the publisher a client waits on, until the kind is served or nobody of it
/// waits.
#[derive(Default)]
struct Round {
    owes_lookup: bool,
    /// The times the round's lookups asked each publisher.
    sent: HashMap<PublisherId, usize>,
    /// The publishers whose SUBSCRIBE ended, and whether it timed out. Its
    /// lookups ask none of them, but `ask_again` drops those it may ask again.
    asked: HashMap<PublisherId, bool>,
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
    /// `None` until a client SUBSCRIBE waits or a publisher is lost: clients
    /// are owed no lookup.
    client_round: Option<Round>,
    relay_round: Option<Round>,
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
            client_round: None,
            relay_round: None,
        }
    }

    /// Creating a track that has not lost a producer.
    pub(crate) fn is_first_creation(&self) -> bool {
        *self.creation.borrow() == CreationState::Creating && self.last_producer_end.is_none()
    }

    #[cfg(test)]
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

    fn round(&mut self, peer: SessionPeer) -> &mut Option<Round> {
        match peer {
            SessionPeer::Client => &mut self.client_round,
            SessionPeer::Relay => &mut self.relay_round,
        }
    }

    /// Whether `attempt` can serve a waiting `peer`.
    fn can_serve(&self, attempt: &Attempt, peer: SessionPeer) -> bool {
        match peer {
            SessionPeer::Client => self.counts(attempt),
            SessionPeer::Relay => attempt.peer == SessionPeer::Client,
        }
    }

    fn has_attempt_for(&self, peer: SessionPeer) -> bool {
        self.attempts
            .values()
            .any(|pending| self.can_serve(&pending.attempt, peer))
    }

    fn has_fresh_attempt_for(&self, peer: SessionPeer) -> bool {
        self.fresh().any(|attempt| self.can_serve(attempt, peer))
    }

    /// Whether the track waits for `attempt`: one that lost its producers
    /// waits for exact matches only, until it looks up publishers again.
    fn counts(&self, attempt: &Attempt) -> bool {
        self.last_producer_end.is_none()
            || self.looked_up_since_loss
            || attempt.match_kind == PublisherMatch::Exact
    }

    fn start_lookup(&mut self, requester: SessionPeer) -> AttemptId {
        if requester == SessionPeer::Client {
            self.ask_again();
            self.looked_up_since_loss = true;
        }
        if let Some(round) = self.round(requester) {
            round.owes_lookup = false;
        }
        self.insert(Attempt::EXACT_CLIENT, Target::Lookup(requester))
    }

    /// Starts the attempt of a SUBSCRIBE to `publisher`.
    pub(crate) fn start_for(&mut self, publisher: PublisherId, attempt: Attempt) -> AttemptId {
        self.insert(attempt, Target::Publisher(publisher))
    }

    fn insert(&mut self, attempt: Attempt, target: Target) -> AttemptId {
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

    fn looking_up(&self, peer: SessionPeer) -> bool {
        self.attempts
            .values()
            .any(|pending| matches!(pending.target, Target::Lookup(requester) if requester == peer))
    }

    /// For a SUBSCRIBE of `peer` that has to wait; `joins` when one of its kind
    /// already does. An `AttemptId` means nothing fresh can serve it, so the
    /// caller must start the lookup it names.
    pub(crate) fn arrive(
        &mut self,
        peer: SessionPeer,
        joins: bool,
    ) -> (watch::Receiver<CreationState>, Option<AttemptId>) {
        // A lookup under way covers this SUBSCRIBE, not what an earlier one is
        // still owed. A client's also asks the local publishers, so it covers a
        // relay joining a round. Otherwise relays and clients arriving in each
        // other's lookups would keep them going for ever.
        let covered = self.looking_up(peer)
            || (joins && peer == SessionPeer::Relay && self.looking_up(SessionPeer::Client));
        if !joins {
            *self.round(peer) = None;
            if peer == SessionPeer::Relay {
                self.client_failure = None;
            }
        }
        self.round(peer).get_or_insert_default().owes_lookup |= !covered;
        let lookup = (!self.has_fresh_attempt_for(peer)).then(|| self.start_lookup(peer));
        let wait = match peer {
            SessionPeer::Client => &self.creation,
            SessionPeer::Relay => {
                self.client_producer.send_replace(CreationState::Creating);
                &self.client_producer
            }
        };
        (wait.subscribe(), lookup)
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
        self.client_round = end.is_publisher_lost().then(|| Round {
            owes_lookup: true,
            ..Round::default()
        });
        self.looked_up_since_loss = false;
        self.last_producer_end = Some(end);
        self.last_failure = None;
    }

    fn may_look_up(&self, round: &Option<Round>) -> bool {
        round.as_ref().is_some_and(|round| round.owes_lookup)
            && !self
                .last_failure
                .as_ref()
                .is_some_and(|failure| failure.code == RequestErrorCode::MalformedTrack)
    }

    /// Whether a lookup for `requester` asks `publisher`, which the round then
    /// counts.
    pub(crate) fn ask(&mut self, publisher: &PublisherId, requester: SessionPeer) -> bool {
        let under_way = self
            .attempts
            .values()
            .any(|pending| pending.target.publisher() == Some(publisher));
        match self.round(requester) {
            _ if under_way => false,
            Some(round) if round.asked.contains_key(publisher) => false,
            Some(round) => {
                *round.sent.entry(publisher.clone()).or_default() += 1;
                true
            }
            None => true,
        }
    }

    pub(crate) fn last_producer_end(&self) -> Option<&PublishDoneReason> {
        self.last_producer_end.as_ref()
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
        if ended.attempt.peer == SessionPeer::Client && failure.is_some() {
            self.client_failure = failure.clone();
        }
        if let Some(publisher) = ended.target.publisher() {
            let timed_out = failure
                .as_ref()
                .is_some_and(|failure| failure.code == RequestErrorCode::Timeout);
            for round in [&mut self.client_round, &mut self.relay_round]
                .into_iter()
                .flatten()
            {
                *round.asked.entry(publisher.clone()).or_default() |= timed_out;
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
        if let Some(round) = &mut self.client_round {
            round.owes_lookup = true;
        }
        if publisher_peer == SessionPeer::Client
            && let Some(round) = &mut self.relay_round
        {
            round.owes_lookup = true;
        }
    }

    /// A publisher lookup owed to a waiter starts once nothing fresh can feed
    /// its client SUBSCRIBE or consumer, or the relays waiting for a client
    /// producer. The track stays while a counted attempt is left, whoever
    /// waits.
    fn decide(&mut self, waiters: Waiters) -> Decision {
        let lookup = [SessionPeer::Client, SessionPeer::Relay]
            .into_iter()
            .find_map(|peer| {
                let (round, session_id) = match peer {
                    SessionPeer::Client => (&self.client_round, waiters.client),
                    SessionPeer::Relay => (&self.relay_round, waiters.relay),
                };
                let starts = waiters.can_look_up
                    && self.waits(peer, waiters)
                    && !self.has_fresh_attempt_for(peer)
                    && self.may_look_up(round);
                starts.then_some((peer, session_id?))
            })
            .map(|(peer, session_id)| Decision::LookUp(peer, self.start_lookup(peer), session_id));
        if !self.has_attempt_for(SessionPeer::Relay) {
            let failure = self
                .client_failure
                .take()
                .unwrap_or_else(CreationFailure::publisher_not_found);
            settle(&self.client_producer, CreationState::Failed(failure));
        }
        if let Some(lookup) = lookup {
            return lookup;
        }
        if waiters.has_producers
            || self.has_attempt_for(SessionPeer::Client)
            || self.waits(SessionPeer::Relay, waiters)
        {
            return Decision::Keep;
        }
        match self.last_producer_end.take() {
            Some(end) => Decision::Ended(end),
            None => Decision::CreationFailed,
        }
    }

    /// For a client lookup about to start. On a track whose publisher was lost,
    /// one that finds no attempt to a publisher left asks everyone again, except those
    /// that timed out or were asked `MAX_LOOKUPS` times.
    fn ask_again(&mut self) {
        let asking = self
            .attempts
            .values()
            .any(|pending| pending.target.publisher().is_some());
        if !asking
            && self
                .last_producer_end
                .as_ref()
                .is_some_and(PublishDoneReason::is_publisher_lost)
            && let Some(Round { sent, asked, .. }) = &mut self.client_round
        {
            asked.retain(|publisher, timed_out| {
                *timed_out || sent.get(publisher).is_some_and(|&sent| sent >= MAX_LOOKUPS)
            });
        }
    }

    /// Whether a SUBSCRIBE or consumer of `peer` waits for the track.
    pub(crate) fn waits(&self, peer: SessionPeer, waiters: Waiters) -> bool {
        match peer {
            SessionPeer::Client => !waiters.has_producers && waiters.client.is_some(),
            SessionPeer::Relay => {
                waiters.relay.is_some() && *self.client_producer.borrow() == CreationState::Creating
            }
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
    use std::collections::HashMap;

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
        client: Some(SessionId::new(1)),
        relay: Some(SessionId::new(2)),
        can_look_up: true,
    };

    #[test]
    fn a_track_nobody_has_costs_one_lookup() {
        // Arrange
        let mut search = PublisherSearch::new(CreationState::Creating);
        let lookup = search.arrive(SessionPeer::Client, false).1.unwrap();
        let waiters = Waiters {
            relay: None,
            ..BOTH_WAIT
        };

        // Act
        let decision = search.attempt_ended(lookup, None, waiters);

        // Assert
        assert_eq!(decision, Decision::CreationFailed);
    }

    #[test]
    fn only_the_viewers_own_lookups_use_up_its_three() {
        // Arrange: a publisher sent three SUBSCRIBEs no lookup of the viewer
        // asked for, as on its announcements
        let publisher = PublisherId::Session(SessionId::new(1));
        let mut search = PublisherSearch::new(CreationState::Created);
        let waiters = Waiters {
            relay: None,
            ..BOTH_WAIT
        };
        let lost =
            search.last_producer_left(PublishDoneReason::publisher_session_closed(), waiters);
        let Decision::LookUp(_, lookup, _) = lost else {
            panic!("the viewer is owed a lookup: {lost:?}");
        };
        let sent = [(); 3].map(|()| search.start_for(publisher.clone(), Attempt::EXACT_CLIENT));
        search.attempt_ended(lookup, None, waiters);
        for id in sent {
            search.attempt_ended(id, Some(CreationFailure::publisher_not_found()), waiters);
        }

        // Act / Assert: the lookup owed now asks it
        assert!(search.ask(&publisher, SessionPeer::Client));
    }

    #[test]
    fn every_relay_subscribe_that_waits_begins_a_search() {
        // Arrange: a silent publisher and one that refused the first relay
        let [silent, refusing] = [1, 2].map(|id| PublisherId::Session(SessionId::new(id)));
        let mut search = PublisherSearch::new(CreationState::Created);
        let (_wait, lookup) = search.arrive(SessionPeer::Relay, false);
        let overdue = search.start_for(silent, Attempt::EXACT_CLIENT);
        let refused = search.start_for(refusing.clone(), Attempt::EXACT_CLIENT);
        let waiters = Waiters {
            client: None,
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
        search.arrive(SessionPeer::Relay, false);

        // Assert
        assert!(search.ask(&refusing, SessionPeer::Relay));
    }

    #[test]
    fn a_clients_lookup_is_followed_by_the_relays_own() {
        // Arrange: a relay starts to wait while a client's lookup is under way
        let mut search = PublisherSearch::new(CreationState::Creating);
        let client_lookup = search.arrive(SessionPeer::Client, false).1.unwrap();
        search.arrive(SessionPeer::Relay, false);

        // Act
        let decision = search.attempt_ended(client_lookup, None, BOTH_WAIT);

        // Assert: one lookup each, and nobody has the track
        let Decision::LookUp(SessionPeer::Relay, relay_lookup, _) = decision else {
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
        let client_lookup = search.arrive(SessionPeer::Client, false).1.unwrap();
        search.arrive(SessionPeer::Relay, false);
        let Decision::LookUp(SessionPeer::Relay, relay_lookup, _) =
            search.attempt_ended(client_lookup, None, BOTH_WAIT)
        else {
            panic!("the relay should have its lookup");
        };

        // Act: the second viewer arrives, and the relay's lookup finds nobody
        search.arrive(SessionPeer::Client, true);
        let decision = search.attempt_ended(relay_lookup, None, BOTH_WAIT);

        // Assert
        assert!(
            matches!(decision, Decision::LookUp(SessionPeer::Client, ..)),
            "the second viewer was not looked up for: {decision:?}"
        );
    }

    #[test]
    fn viewers_and_relays_arriving_in_each_others_lookups_do_not_keep_them_going() {
        // Arrange
        let mut search = PublisherSearch::new(CreationState::Creating);
        let mut lookup = search.arrive(SessionPeer::Client, false).1.unwrap();
        search.arrive(SessionPeer::Relay, false);

        // Act: nobody has the track, and a SUBSCRIBE of the other kind arrives
        // in each lookup
        let mut arriving = [SessionPeer::Client, SessionPeer::Relay]
            .into_iter()
            .cycle();
        let mut lookups = 1;
        let decision = loop {
            match search.attempt_ended(lookup, None, BOTH_WAIT) {
                Decision::LookUp(_, next, _) if lookups < 10 => lookup = next,
                decision => break decision,
            }
            lookups += 1;
            search.arrive(arriving.next().unwrap(), true);
        };

        // Assert
        assert_eq!(decision, Decision::CreationFailed);
        assert_eq!(lookups, 3);
    }

    #[test]
    fn a_relay_is_not_refused_for_what_a_publisher_told_an_earlier_one() {
        // Arrange: a publisher refuses the first relay, which then cancels
        // while the lookup that follows is under way
        let mut search = PublisherSearch::new(CreationState::Created);
        let waiters = Waiters {
            has_producers: true,
            ..BOTH_WAIT
        };
        let lookup = search.arrive(SessionPeer::Relay, false).1.unwrap();
        let refused = search.start_for(
            PublisherId::Session(SessionId::new(1)),
            Attempt::EXACT_CLIENT,
        );
        search.attempt_ended(lookup, None, waiters);
        let refusal = CreationFailure {
            code: RequestErrorCode::Unauthorized,
            reason: String::new(),
        };
        let Decision::LookUp(_, lookup, _) = search.attempt_ended(refused, Some(refusal), waiters)
        else {
            panic!("the relay is owed a lookup");
        };

        // Act: the next relay arrives, and nobody has the track any more
        search.arrive(SessionPeer::Relay, false);
        search.attempt_ended(lookup, None, waiters);

        // Assert
        assert_eq!(
            search.client_producer_state(),
            CreationState::Failed(CreationFailure::publisher_not_found())
        );
    }

    #[test]
    fn a_viewer_that_comes_after_the_track_ended_asks_a_refusing_publisher_once() {
        // Arrange: an unanswered attempt keeps the track its publisher ended
        let refusing = PublisherId::Session(SessionId::new(1));
        let mut search = PublisherSearch::new(CreationState::Created);
        let waiters = Waiters {
            relay: None,
            ..BOTH_WAIT
        };
        search.start_for(
            PublisherId::Session(SessionId::new(2)),
            Attempt::EXACT_CLIENT,
        );
        search.last_producer_left(track_ended(), waiters);
        let silent = *search.attempts.keys().next().unwrap();
        search.attempt_overdue(silent, waiters);

        // Act: a viewer arrives, and the publisher its lookup asks refuses
        let lookup = search.arrive(SessionPeer::Client, false).1.unwrap();
        assert!(search.ask(&refusing, SessionPeer::Client));
        let refused = search.start_for(refusing.clone(), Attempt::EXACT_CLIENT);
        search.attempt_ended(lookup, None, waiters);
        let decision = search.attempt_ended(
            refused,
            Some(CreationFailure::publisher_not_found()),
            waiters,
        );

        // Assert: the lookup owed now does not ask it again
        assert!(matches!(decision, Decision::LookUp(..)), "{decision:?}");
        assert!(!search.ask(&refusing, SessionPeer::Client));
    }

    #[test]
    fn a_viewer_replacing_the_one_of_a_lost_publisher_asks_again_who_refused() {
        // Arrange: the lookup after the loss asked a publisher, and the only
        // viewer left
        let asked = PublisherId::Session(SessionId::new(1));
        let mut search = PublisherSearch::new(CreationState::Created);
        let waiters = Waiters {
            relay: None,
            ..BOTH_WAIT
        };
        let Decision::LookUp(_, lookup, _) =
            search.last_producer_left(PublishDoneReason::publisher_session_closed(), waiters)
        else {
            panic!("the viewer is owed a lookup");
        };
        assert!(search.ask(&asked, SessionPeer::Client));
        let refused = search.start_for(asked.clone(), Attempt::EXACT_CLIENT);
        search.attempt_ended(lookup, None, waiters);

        // Act: another viewer arrives, then the publisher refuses
        search.arrive(SessionPeer::Client, false);
        let decision = search.attempt_ended(
            refused,
            Some(CreationFailure::publisher_not_found()),
            waiters,
        );

        // Assert
        assert!(matches!(decision, Decision::LookUp(..)), "{decision:?}");
        assert!(search.ask(&asked, SessionPeer::Client));
    }

    fn track_ended() -> PublishDoneReason {
        PublishDoneReason {
            status_code: moqt::publish::PublishDoneCode::TrackEnded,
            error_reason: String::new(),
        }
    }

    const PUBLISHERS: u64 = 3;

    #[derive(Clone, Debug)]
    enum Operation {
        /// A publisher joins the track by itself (PUBLISH_NAMESPACE).
        Start(u64, Attempt),
        Arrive(SessionPeer),
        Leave(SessionPeer),
        /// A publisher lookup finds these publishers, and ends.
        Dispatch(Index, Vec<(bool, Attempt)>),
        End(Index, Option<RequestErrorCode>),
        EndAgain(Index),
        Overdue(Index),
        LastProducerLeft {
            publisher_lost: bool,
            viewers: bool,
        },
        ProducerJoined(SessionPeer),
    }

    fn peer() -> impl Strategy<Value = SessionPeer> {
        prop_oneof![Just(SessionPeer::Client), Just(SessionPeer::Relay)]
    }

    fn attempt() -> impl Strategy<Value = Attempt> {
        let match_kind = prop_oneof![Just(PublisherMatch::Exact), Just(PublisherMatch::Prefix)];
        (match_kind, peer()).prop_map(|(match_kind, peer)| Attempt { match_kind, peer })
    }

    fn operation() -> impl Strategy<Value = Operation> {
        let failure = prop_oneof![
            3 => Just(None),
            3 => Just(Some(RequestErrorCode::InternalError)),
            1 => Just(Some(RequestErrorCode::Timeout)),
            1 => Just(Some(RequestErrorCode::MalformedTrack)),
        ];
        prop_oneof![
            2 => (0..PUBLISHERS, attempt())
                .prop_map(|(publisher, attempt)| Operation::Start(publisher, attempt)),
            5 => peer().prop_map(Operation::Arrive),
            1 => peer().prop_map(Operation::Leave),
            6 => (any::<Index>(), vec((any::<bool>(), attempt()), PUBLISHERS as usize))
                .prop_map(|(pick, found)| Operation::Dispatch(pick, found)),
            8 => (any::<Index>(), failure).prop_map(|(pick, code)| Operation::End(pick, code)),
            1 => any::<Index>().prop_map(Operation::EndAgain),
            1 => peer().prop_map(Operation::ProducerJoined),
            3 => any::<Index>().prop_map(Operation::Overdue),
            1 => (any::<bool>(), any::<bool>()).prop_map(|(publisher_lost, viewers)| {
                Operation::LastProducerLeft { publisher_lost, viewers }
            }),
        ]
    }

    /// Whom a live attempt of the test asks.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Asked {
        Publisher(SessionPeer),
        Lookup(SessionPeer),
    }

    /// One round: the SUBSCRIBEs of one kind that wait, and what they were given.
    #[derive(Default)]
    struct Waiting {
        /// A lookup of the kind was under way or started since the last one
        /// arrived.
        covered: bool,
        /// One was under way at its arrival, or started, since the last end of
        /// a publisher attempt that could serve them.
        covered_every_end: bool,
        sent: HashMap<u64, Sent>,
    }

    /// The SUBSCRIBEs a round's lookups sent one publisher.
    #[derive(Default)]
    struct Sent {
        times: usize,
        /// Since the last one, a lookup started with no attempt to a publisher
        /// left.
        again: bool,
    }

    struct World {
        search: PublisherSearch,
        live: Vec<(AttemptId, Asked)>,
        ended: Vec<AttemptId>,
        has_producers: bool,
        has_client_producer: bool,
        publisher_lost: bool,
        viewers: Option<Waiting>,
        relays: Option<Waiting>,
    }

    impl World {
        fn new() -> Self {
            Self {
                search: PublisherSearch::new(CreationState::Creating),
                live: Vec::new(),
                ended: Vec::new(),
                has_producers: false,
                has_client_producer: false,
                publisher_lost: false,
                viewers: None,
                relays: None,
            }
        }

        fn waiters(&self) -> Waiters {
            Waiters {
                has_producers: self.has_producers,
                client: self.viewers.as_ref().map(|_| SessionId::new(1)),
                relay: self.relays.as_ref().map(|_| SessionId::new(2)),
                can_look_up: true,
            }
        }

        fn round(&mut self, peer: SessionPeer) -> &mut Option<Waiting> {
            match peer {
                SessionPeer::Client => &mut self.viewers,
                SessionPeer::Relay => &mut self.relays,
            }
        }

        fn lookup_started(&mut self, peer: SessionPeer, lookup: AttemptId) {
            let alone = !self
                .live
                .iter()
                .any(|(_, asked)| matches!(asked, Asked::Publisher(_)));
            self.live.push((lookup, Asked::Lookup(peer)));
            if let Some(waiting) = self.round(peer) {
                if alone {
                    waiting.sent.values_mut().for_each(|sent| sent.again = true);
                }
                waiting.covered = true;
                waiting.covered_every_end = true;
            }
        }

        fn arrive(&mut self, peer: SessionPeer) {
            let served = match peer {
                SessionPeer::Client => self.has_producers,
                SessionPeer::Relay => self.has_client_producer,
            };
            if served {
                return;
            }
            let under_way = self
                .live
                .iter()
                .any(|(_, asked)| *asked == Asked::Lookup(peer));
            let joins = self.round(peer).is_some();
            // A client's lookup asks the local publishers too.
            let shared = joins
                && peer == SessionPeer::Relay
                && self
                    .live
                    .iter()
                    .any(|(_, asked)| *asked == Asked::Lookup(SessionPeer::Client));
            let waiting = self.round(peer).get_or_insert_with(|| Waiting {
                covered_every_end: true,
                ..Waiting::default()
            });
            waiting.covered = under_way || (shared && waiting.covered);
            if let Some(lookup) = self.search.arrive(peer, joins).1 {
                self.lookup_started(peer, lookup);
            }
        }

        fn end(&mut self, index: usize, code: Option<RequestErrorCode>) -> Decision {
            let (id, asked) = self.live.remove(index);
            self.ended.push(id);
            if let Asked::Publisher(peer) = asked {
                if let Some(waiting) = &mut self.viewers {
                    waiting.covered_every_end = false;
                }
                if peer == SessionPeer::Client
                    && let Some(waiting) = &mut self.relays
                {
                    waiting.covered_every_end = false;
                }
            }
            let failure = code.map(|code| CreationFailure {
                code,
                reason: String::new(),
            });
            let waiters = self.waiters();
            self.search.attempt_ended(id, failure, waiters)
        }

        /// As `TrackCreationTask` does, for the lookup at `index` of `live`.
        fn dispatch(
            &mut self,
            index: usize,
            found: &[(bool, Attempt)],
        ) -> Result<Decision, TestCaseError> {
            let (_, asked) = self.live[index];
            let Asked::Lookup(peer) = asked else {
                return Ok(Decision::Keep);
            };
            let most = match peer {
                SessionPeer::Client if self.publisher_lost => MAX_LOOKUPS,
                _ => 1,
            };
            let asks: Vec<_> = (0..PUBLISHERS)
                .zip(found)
                .filter(|(publisher, (found, _))| {
                    *found
                        && self
                            .search
                            .ask(&PublisherId::Session(SessionId::new(*publisher)), peer)
                })
                .collect();
            for (publisher, (_, attempt)) in asks {
                let id = self
                    .search
                    .start_for(PublisherId::Session(SessionId::new(publisher)), *attempt);
                self.live.push((id, Asked::Publisher(attempt.peer)));
                if let Some(waiting) = self.round(peer) {
                    let sent = waiting.sent.entry(publisher).or_default();
                    prop_assert!(
                        sent.times == 0 || sent.again,
                        "a publisher was asked again while another was asked"
                    );
                    sent.times += 1;
                    sent.again = false;
                    prop_assert!(sent.times <= most, "a round asked a publisher too often");
                }
            }
            Ok(self.end(index, None))
        }

        fn apply(&mut self, operation: Operation) -> Result<Option<Decision>, TestCaseError> {
            let decision = match operation {
                Operation::Start(publisher, attempt) => {
                    let id = self
                        .search
                        .start_for(PublisherId::Session(SessionId::new(publisher)), attempt);
                    self.live.push((id, Asked::Publisher(attempt.peer)));
                    None
                }
                Operation::Arrive(peer) => {
                    self.arrive(peer);
                    None
                }
                Operation::Leave(peer) => {
                    *self.round(peer) = None;
                    None
                }
                Operation::Dispatch(pick, found) => {
                    let lookups: Vec<_> = (0..self.live.len())
                        .filter(|index| matches!(self.live[*index].1, Asked::Lookup(_)))
                        .collect();
                    match lookups.is_empty() {
                        true => None,
                        false => Some(self.dispatch(lookups[pick.index(lookups.len())], &found)?),
                    }
                }
                Operation::End(pick, code) if !self.live.is_empty() => {
                    Some(self.end(pick.index(self.live.len()), code))
                }
                // Only a SUBSCRIBE to a publisher becomes overdue.
                Operation::Overdue(pick) if !self.live.is_empty() => {
                    let (id, asked) = self.live[pick.index(self.live.len())];
                    let waiters = self.waiters();
                    matches!(asked, Asked::Publisher(_))
                        .then(|| self.search.attempt_overdue(id, waiters))
                }
                Operation::EndAgain(pick) if !self.ended.is_empty() => {
                    let id = self.ended[pick.index(self.ended.len())];
                    let failure = Some(CreationFailure::lookup_failed());
                    let waiters = self.waiters();
                    let decision = self.search.attempt_ended(id, failure, waiters);
                    prop_assert_eq!(&decision, &Decision::Keep);
                    prop_assert_eq!(self.search.attempt_overdue(id, waiters), Decision::Keep);
                    None
                }
                Operation::ProducerJoined(peer) => {
                    self.search.producer_joined(peer);
                    self.has_producers = true;
                    self.viewers = None;
                    if peer == SessionPeer::Client {
                        self.has_client_producer = true;
                        self.relays = None;
                    }
                    None
                }
                Operation::LastProducerLeft {
                    publisher_lost,
                    viewers,
                } if self.has_producers => {
                    self.has_producers = false;
                    self.has_client_producer = false;
                    self.publisher_lost = publisher_lost;
                    // The viewers of a lost publisher wait from now.
                    self.viewers = (publisher_lost && viewers).then(|| Waiting {
                        covered_every_end: true,
                        ..Waiting::default()
                    });
                    let end = if publisher_lost {
                        PublishDoneReason::publisher_session_closed()
                    } else {
                        track_ended()
                    };
                    let waiters = self.waiters();
                    Some(self.search.last_producer_left(end, waiters))
                }
                _ => None,
            };
            if let Some(Decision::LookUp(peer, lookup, _)) = &decision {
                self.lookup_started(*peer, *lookup);
            }
            Ok(decision)
        }

        /// Checks what holds after every step. Returns whether the track is gone.
        fn check(&mut self, decision: &Option<Decision>) -> Result<bool, TestCaseError> {
            prop_assert_eq!(self.search.attempts().count(), self.live.len());
            prop_assert!(
                self.search.client_producer_state() != CreationState::Creating
                    || self.search.has_attempt_for(SessionPeer::Relay),
                "a relay SUBSCRIBE waits for nothing"
            );
            let malformed = self
                .search
                .last_failure
                .as_ref()
                .is_some_and(|failure| failure.code == RequestErrorCode::MalformedTrack);
            let track_gone = matches!(
                decision,
                Some(Decision::CreationFailed | Decision::Ended(_))
            );
            let relays_refused = matches!(
                self.search.client_producer_state(),
                CreationState::Failed(_)
            );
            for (kind, refused, waiting) in [
                ("viewer", track_gone, &self.viewers),
                ("relay", relays_refused, &self.relays),
            ] {
                if let Some(waiting) = waiting
                    && refused
                    && !malformed
                {
                    prop_assert!(waiting.covered, "a {kind} was refused without a lookup");
                    prop_assert!(
                        waiting.covered_every_end,
                        "a {kind} was refused without a lookup after a publisher ended"
                    );
                }
            }
            if relays_refused {
                self.relays = None;
            }
            Ok(track_gone)
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]

        #[test]
        fn a_search_ends_each_attempt_once_and_refuses_only_after_a_lookup(
            operations in vec(operation(), 1..60),
        ) {
            // Arrange
            let mut world = World::new();

            for operation in operations {
                // Act
                let decision = world.apply(operation)?;

                // Assert
                if world.check(&decision)? {
                    break;
                }
            }
        }

        #[test]
        fn every_wait_ends_though_subscribes_keep_arriving(
            operations in vec(operation(), 1..60),
            arriving in vec(peer(), 1..4),
        ) {
            // Arrange
            let mut world = World::new();
            for operation in operations {
                let decision = world.apply(operation)?;
                if world.check(&decision)? {
                    return Ok(());
                }
            }
            let everyone: Vec<_> = (0..PUBLISHERS).map(|_| (true, Attempt::EXACT_CLIENT)).collect();

            // Act: every publisher refuses, and another SUBSCRIBE arrives at
            // each step
            let mut steps = 0;
            while !world.live.is_empty() {
                steps += 1;
                prop_assert!(steps <= 40, "lookups do not end");
                if world.viewers.is_some() || world.relays.is_some() {
                    world.arrive(arriving[steps % arriving.len()]);
                }
                let decision = match world.live[0].1 {
                    Asked::Lookup(_) => world.dispatch(0, &everyone)?,
                    Asked::Publisher(_) => world.end(0, Some(RequestErrorCode::InternalError)),
                };
                if let Decision::LookUp(peer, lookup, _) = &decision {
                    world.lookup_started(*peer, *lookup);
                }

                // Assert
                if world.check(&Some(decision))? {
                    return Ok(());
                }
            }

            // Assert: nobody is left waiting
            prop_assert!(world.viewers.is_none() || world.has_producers);
            prop_assert!(world.relays.is_none());
        }
    }
}
