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

    /// draft-18 §10.6: the relay could not establish an upstream subscription
    /// in time.
    fn unanswered() -> Self {
        Self {
            code: RequestErrorCode::Timeout,
            reason: "Upstream SUBSCRIBE was not answered in time.".to_string(),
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

/// Publisher lookups in a row that bring no producer before a track ends.
const MAX_LOOKUPS: usize = 3;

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

struct Pending {
    attempt: Attempt,
    /// `None` for a publisher lookup.
    publisher: Option<PublisherId>,
    /// Unanswered for so long that nothing waits for it any more. It still
    /// brings its producer when the answer comes.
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
    /// Lookups for a client started since a producer last joined. Once there
    /// is one, a track that lost its producers waits for prefix matches too.
    lookups: usize,
    /// Lookups for waiting relays started since a producer last joined.
    relay_lookups: usize,
    /// The publishers sent a SUBSCRIBE since a producer last joined.
    tried: HashSet<PublisherId>,
    /// The publishers whose SUBSCRIBE timed out since a producer last joined.
    timed_out: HashSet<PublisherId>,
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
            lookups: 0,
            relay_lookups: 0,
            tried: HashSet::new(),
            timed_out: HashSet::new(),
        }
    }

    /// Creating a track that has not lost a producer.
    pub(crate) fn is_first_creation(&self) -> bool {
        *self.creation.borrow() == CreationState::Creating && self.last_producer_end.is_none()
    }

    pub(crate) fn creation(&self) -> watch::Receiver<CreationState> {
        self.creation.subscribe()
    }

    /// The attempts something may still wait for: those not overdue.
    fn fresh(&self) -> impl Iterator<Item = &Attempt> {
        self.attempts
            .values()
            .filter(|pending| !pending.overdue)
            .map(|pending| &pending.attempt)
    }

    pub(crate) fn has_fresh_attempts(&self) -> bool {
        self.fresh().next().is_some()
    }

    fn has_fresh_client_attempt(&self) -> bool {
        self.fresh()
            .any(|attempt| attempt.peer == SessionPeer::Client)
    }

    /// Whether the track waits for `attempt`: one that lost its producers
    /// waits for exact matches only, until it looks up publishers again.
    fn counts(&self, attempt: &Attempt) -> bool {
        self.last_producer_end.is_none()
            || self.lookups > 0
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

    pub(crate) fn start(&mut self, attempt: Attempt) -> AttemptId {
        self.insert(attempt, None)
    }

    /// Starts the attempt of a SUBSCRIBE to `publisher`.
    pub(crate) fn start_for(&mut self, publisher: PublisherId, attempt: Attempt) -> AttemptId {
        self.tried.insert(publisher.clone());
        self.insert(attempt, Some(publisher))
    }

    fn insert(&mut self, attempt: Attempt, publisher: Option<PublisherId>) -> AttemptId {
        if attempt.peer == SessionPeer::Client
            && !self.has_fresh_client_attempt()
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
                publisher,
                overdue: false,
            },
        );
        id
    }

    pub(crate) fn producer_joined(&mut self, peer: SessionPeer) {
        self.lookups = 0;
        self.relay_lookups = 0;
        self.tried.clear();
        self.timed_out.clear();
        self.last_failure = None;
        settle(&self.creation, CreationState::Created);
        if peer == SessionPeer::Client {
            settle(&self.client_producer, CreationState::Created);
        }
    }

    /// For a relay SUBSCRIBE on a track without a client producer. An
    /// `AttemptId` means no attempt can bring one in time, so the caller must
    /// start the publisher lookup it names.
    pub(crate) fn await_client_producer(
        &mut self,
    ) -> (watch::Receiver<CreationState>, Option<AttemptId>) {
        let lookup = (!self.has_fresh_client_attempt()).then(|| self.start(Attempt::EXACT_CLIENT));
        self.client_producer.send_replace(CreationState::Creating);
        (self.client_producer.subscribe(), lookup)
    }

    /// For a client SUBSCRIBE on a track without a producer. An `AttemptId`
    /// means only overdue attempts are left to wait for, so the caller must
    /// start the publisher lookup it names.
    pub(crate) fn look_up_for_arriving_client(&mut self) -> Option<AttemptId> {
        (!self.has_fresh_counted_attempt()).then(|| {
            self.lookups += 1;
            self.start(Attempt::EXACT_CLIENT)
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
        let decision = self.decide(waiters, false);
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
    }

    fn may_look_up(&self) -> bool {
        self.lookups + self.relay_lookups < MAX_LOOKUPS
            && !self
                .last_failure
                .as_ref()
                .is_some_and(|failure| failure.code == RequestErrorCode::MalformedTrack)
    }

    /// Never a publisher that is overdue or timed out. Beyond that, the lookup
    /// that retries a failed creation does not ask a publisher twice; one for a
    /// track that lost its producers asks every publisher.
    pub(crate) fn may_try(&self, publisher: &PublisherId) -> bool {
        !self.timed_out.contains(publisher)
            && !self
                .attempts
                .values()
                .any(|pending| pending.overdue && pending.publisher.as_ref() == Some(publisher))
            && (self.lookups + self.relay_lookups == 0
                || self.last_producer_end.is_some()
                || !self.tried.contains(publisher))
    }

    /// Looking again at once would find nobody either.
    pub(crate) fn found_no_publisher(&mut self, has_producers: bool) {
        if !has_producers {
            self.lookups = MAX_LOOKUPS;
        }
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
                self.timed_out.extend(ended.publisher.clone());
            }
        }
        if !waiters.has_producers && failure.is_some() {
            self.last_failure = failure;
        }
        self.decide(waiters, ended.publisher.is_none())
    }

    pub(crate) fn attempt_overdue(&mut self, id: AttemptId, waiters: Waiters) -> Decision {
        match self.attempts.get_mut(&id) {
            Some(pending) if !pending.overdue => pending.overdue = true,
            _ => return Decision::Keep,
        }
        self.decide(waiters, false)
    }

    /// Before anyone is refused or ended, publishers not asked yet are looked
    /// up: for a client SUBSCRIBE or consumer that nothing fresh can feed, else
    /// for the relays waiting for a client producer. `after_lookup` says the
    /// attempt that ended was a lookup, which then found the relays nothing.
    fn decide(&mut self, waiters: Waiters, after_lookup: bool) -> Decision {
        let mut lookup = None;
        if waiters.can_look_up && self.may_look_up() {
            if !waiters.has_producers
                && waiters.client
                && !self.has_fresh_counted_attempt()
                && self
                    .last_producer_end
                    .as_ref()
                    .is_none_or(PublishDoneReason::is_publisher_lost)
            {
                self.lookups += 1;
                lookup = Some((SessionPeer::Client, self.start(Attempt::EXACT_CLIENT)));
            } else if waiters.relay
                && !after_lookup
                && *self.client_producer.borrow() == CreationState::Creating
                && !self.has_fresh_client_attempt()
            {
                self.relay_lookups += 1;
                lookup = Some((SessionPeer::Relay, self.start(Attempt::EXACT_CLIENT)));
            }
        }
        if !self.has_fresh_client_attempt() {
            let unanswered = self
                .attempts
                .values()
                .any(|pending| pending.attempt.peer == SessionPeer::Client);
            let failure = if unanswered {
                CreationFailure::unanswered()
            } else {
                self.client_failure
                    .clone()
                    .unwrap_or_else(CreationFailure::publisher_not_found)
            };
            settle(&self.client_producer, CreationState::Failed(failure));
        }
        if let Some((peer, attempt)) = lookup {
            return Decision::LookUp(peer, attempt);
        }
        if waiters.has_producers
            || self.has_fresh_counted_attempt()
            || (waiters.client && self.has_counted_attempt())
        {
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
            let mut lookups_of_its_own = 0;

            for (operation, waiters) in operations {
                // Act
                let decision = match operation {
                    Operation::Start(attempt) => {
                        live.push(search.start(attempt));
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
                        lookups_of_its_own = 0;
                        None
                    }
                    Operation::LastProducerLeft => {
                        let end = PublishDoneReason::publisher_session_closed();
                        Some(search.last_producer_left(end, waiters))
                    }
                };
                if let Some(Decision::LookUp(_, lookup)) = decision {
                    lookups_of_its_own += 1;
                    live.push(lookup);
                }

                // Assert
                prop_assert_eq!(search.attempts().count(), live.len());
                prop_assert!(lookups_of_its_own <= MAX_LOOKUPS);
                prop_assert!(
                    search.client_producer_state() != CreationState::Creating
                        || search.has_fresh_client_attempt(),
                    "a relay SUBSCRIBE waits for nothing"
                );
            }
        }
    }
}
