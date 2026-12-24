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

pub(crate) enum PendingProducersOutcome {
    Kept,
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

/// Names one attempt of one track entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AttemptId(u64);

impl AttemptId {
    /// Names no attempt: for a SUBSCRIBE about to be sent for a track entry
    /// that is gone.
    pub(crate) const NONE: Self = Self(u64::MAX);
}

/// Who a track could still get a producer from.
pub(crate) struct PublisherSearch {
    /// Upstream SUBSCRIBEs under way, and publisher lookups not yet dispatched.
    attempts: BTreeMap<AttemptId, Attempt>,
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
    /// Lookups started since a producer last joined.
    lookups: usize,
    /// The publishers sent a SUBSCRIBE since a producer last joined.
    tried: HashSet<PublisherId>,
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
            tried: HashSet::new(),
        }
    }

    pub(crate) fn is_creating(&self) -> bool {
        *self.creation.borrow() == CreationState::Creating
    }

    /// Creating a track that has not lost a producer.
    pub(crate) fn is_first_creation(&self) -> bool {
        self.is_creating() && self.last_producer_end.is_none()
    }

    pub(crate) fn creation(&self) -> watch::Receiver<CreationState> {
        self.creation.subscribe()
    }

    pub(crate) fn has_attempts(&self) -> bool {
        !self.attempts.is_empty()
    }

    fn has_client_attempt(&self) -> bool {
        self.attempts
            .values()
            .any(|attempt| attempt.peer == SessionPeer::Client)
    }

    fn has_exact_attempt(&self) -> bool {
        self.attempts
            .values()
            .any(|attempt| attempt.match_kind == PublisherMatch::Exact)
    }

    pub(crate) fn start(&mut self, attempt: Attempt) -> AttemptId {
        if attempt.peer == SessionPeer::Client && !self.has_client_attempt() {
            self.client_failure = None;
        }
        let id = AttemptId(self.next_attempt);
        self.next_attempt += 1;
        self.attempts.insert(id, attempt);
        id
    }

    /// Starts the attempt of a SUBSCRIBE to `publisher`.
    pub(crate) fn start_for(&mut self, publisher: PublisherId, attempt: Attempt) -> AttemptId {
        self.tried.insert(publisher);
        self.start(attempt)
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

    /// For a relay SUBSCRIBE on a track without a client producer. An
    /// `AttemptId` means no attempt can bring one, so the caller must start the
    /// publisher lookup it names.
    pub(crate) fn await_client_producer(
        &mut self,
    ) -> (watch::Receiver<CreationState>, Option<AttemptId>) {
        let lookup = (!self.has_client_attempt()).then(|| self.start(Attempt::EXACT_CLIENT));
        self.client_producer.send_replace(CreationState::Creating);
        (self.client_producer.subscribe(), lookup)
    }

    /// Whether an attempt keeps the track whose last producer ended with `end`.
    pub(crate) fn outlive_last_producer(&mut self, end: PublishDoneReason) -> bool {
        if !self.has_exact_attempt() {
            return false;
        }
        self.last_producer_end = Some(end);
        self.last_failure = None;
        self.creation.send_replace(CreationState::Creating);
        true
    }

    /// Keeps a track whose publisher was lost, with the attempt of the lookup
    /// the caller starts.
    pub(crate) fn begin_lookup(&mut self, end: &PublishDoneReason) -> Option<AttemptId> {
        if !end.is_publisher_lost() || !self.may_look_up() {
            return None;
        }
        self.lookups += 1;
        let lookup = self.start(Attempt::EXACT_CLIENT);
        self.last_producer_end = Some(end.clone());
        self.last_failure = None;
        self.creation.send_replace(CreationState::Creating);
        Some(lookup)
    }

    /// Keeps a failed creation, with the attempt of the lookup the caller
    /// starts.
    pub(crate) fn begin_retry(&mut self) -> Option<AttemptId> {
        if !self.may_look_up() {
            return None;
        }
        self.lookups += 1;
        Some(self.start(Attempt::EXACT_CLIENT))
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

    /// The lookup that retries a failed creation does not ask a publisher
    /// twice; one for a track that lost its producers asks every publisher.
    pub(crate) fn may_try(&self, publisher: &PublisherId) -> bool {
        self.lookups == 0 || self.last_producer_end.is_some() || !self.tried.contains(publisher)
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
        let _ = self.creation.send(CreationState::Failed(failure));
    }

    pub(crate) fn pending_producer_ended(
        &mut self,
        id: AttemptId,
        failure: Option<CreationFailure>,
        has_producers: bool,
    ) -> PendingProducersOutcome {
        let Some(attempt) = self.attempts.remove(&id) else {
            return PendingProducersOutcome::Kept;
        };
        if attempt.peer == SessionPeer::Client && failure.is_some() {
            self.client_failure = failure.clone();
        }
        if !self.has_client_attempt() {
            let failure = self
                .client_failure
                .clone()
                .unwrap_or_else(CreationFailure::publisher_not_found);
            settle(&self.client_producer, CreationState::Failed(failure));
        }
        if has_producers {
            return PendingProducersOutcome::Kept;
        }
        if failure.is_some() {
            self.last_failure = failure;
        }
        let waits_for_every_producer = self.last_producer_end.is_none() || self.lookups > 0;
        if self.has_exact_attempt() || (waits_for_every_producer && self.has_attempts()) {
            return PendingProducersOutcome::Kept;
        }
        match self.last_producer_end.take() {
            Some(end) => PendingProducersOutcome::Ended(end),
            None => PendingProducersOutcome::CreationFailed,
        }
    }

    #[cfg(test)]
    pub(crate) fn attempts(&self) -> impl Iterator<Item = &Attempt> {
        self.attempts.values()
    }

    #[cfg(test)]
    pub(crate) fn creation_state(&self) -> CreationState {
        self.creation.borrow().clone()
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
    use moqt::publish::PublishDoneCode;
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

    /// The counters and rules `PublisherSearch` replaced, which counted the
    /// attempts by kind and did not tell them apart.
    #[derive(Default)]
    struct Counters {
        total: usize,
        exact: usize,
        client: usize,
        client_failure: Option<CreationFailure>,
    }

    impl Counters {
        fn add(&mut self, attempt: Attempt) {
            self.total += 1;
            if attempt.match_kind == PublisherMatch::Exact {
                self.exact += 1;
            }
            if attempt.peer == SessionPeer::Client {
                if self.client == 0 {
                    self.client_failure = None;
                }
                self.client += 1;
            }
        }

        fn end(&mut self, attempt: Attempt, failure: Option<&CreationFailure>) {
            self.total = self.total.saturating_sub(1);
            if attempt.match_kind == PublisherMatch::Exact {
                self.exact = self.exact.saturating_sub(1);
            }
            if attempt.peer == SessionPeer::Client {
                self.client = self.client.saturating_sub(1);
                if failure.is_some() {
                    self.client_failure = failure.cloned();
                }
            }
        }
    }

    struct Model {
        creation: watch::Sender<CreationState>,
        client_producer: watch::Sender<CreationState>,
        pending_producers: Counters,
        last_failure: Option<CreationFailure>,
        last_producer_end: Option<PublishDoneReason>,
        lookups: usize,
        tried: HashSet<PublisherId>,
    }

    impl Model {
        fn new(state: CreationState) -> Self {
            Self {
                creation: watch::channel(state).0,
                client_producer: watch::channel(CreationState::Created).0,
                pending_producers: Counters::default(),
                last_failure: None,
                last_producer_end: None,
                lookups: 0,
                tried: HashSet::new(),
            }
        }

        fn producer_joined(&mut self, peer: SessionPeer) {
            self.lookups = 0;
            self.tried.clear();
            self.last_failure = None;
            settle(&self.creation, CreationState::Created);
            if peer == SessionPeer::Client {
                settle(&self.client_producer, CreationState::Created);
            }
        }

        fn await_client_producer(&mut self) -> bool {
            let start_lookup = self.pending_producers.client == 0;
            if start_lookup {
                self.pending_producers.add(Attempt::EXACT_CLIENT);
            }
            self.client_producer.send_replace(CreationState::Creating);
            start_lookup
        }

        fn outlive_last_producer(&mut self, end: PublishDoneReason) -> bool {
            if self.pending_producers.exact == 0 {
                return false;
            }
            self.last_producer_end = Some(end);
            self.last_failure = None;
            self.creation.send_replace(CreationState::Creating);
            true
        }

        fn begin_lookup(&mut self, end: &PublishDoneReason) -> bool {
            if !end.is_publisher_lost() || !self.may_look_up() {
                return false;
            }
            self.lookups += 1;
            self.pending_producers.add(Attempt::EXACT_CLIENT);
            self.last_producer_end = Some(end.clone());
            self.last_failure = None;
            self.creation.send_replace(CreationState::Creating);
            true
        }

        fn begin_retry(&mut self) -> bool {
            if !self.may_look_up() {
                return false;
            }
            self.lookups += 1;
            self.pending_producers.add(Attempt::EXACT_CLIENT);
            true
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

        fn may_try(&self, publisher: &PublisherId) -> bool {
            self.lookups == 0 || self.last_producer_end.is_some() || !self.tried.contains(publisher)
        }

        fn found_no_publisher(&mut self, has_producers: bool) {
            if !has_producers {
                self.lookups = MAX_LOOKUPS;
            }
        }

        fn fail_creation(&mut self) {
            let failure = self
                .last_failure
                .take()
                .unwrap_or_else(CreationFailure::publisher_not_found);
            let _ = self.creation.send(CreationState::Failed(failure));
        }

        fn pending_producer_ended(
            &mut self,
            failure: Option<CreationFailure>,
            attempt: Attempt,
            has_producers: bool,
        ) -> PendingProducersOutcome {
            self.pending_producers.end(attempt, failure.as_ref());
            if self.pending_producers.client == 0 {
                let failure = self
                    .pending_producers
                    .client_failure
                    .clone()
                    .unwrap_or_else(CreationFailure::publisher_not_found);
                settle(&self.client_producer, CreationState::Failed(failure));
            }
            if has_producers {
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
    }

    #[derive(Clone, Debug)]
    enum Operation {
        Start(Attempt),
        StartFor(usize, Attempt),
        AwaitClientProducer,
        End {
            pick: Index,
            failure: Option<CreationFailure>,
        },
        EndAgain {
            pick: Index,
            failure: Option<CreationFailure>,
        },
        ProducerJoined(SessionPeer),
        LastProducerLost {
            publisher_lost: bool,
        },
        BeginLookup {
            publisher_lost: bool,
        },
        BeginRetry,
        FoundNoPublisher,
        FailCreation,
    }

    fn publishers() -> [PublisherId; 3] {
        [
            PublisherId::Session(1),
            PublisherId::Session(2),
            PublisherId::Relay("relay".to_string()),
        ]
    }

    fn end_reason(publisher_lost: bool) -> PublishDoneReason {
        if publisher_lost {
            PublishDoneReason::publisher_session_closed()
        } else {
            PublishDoneReason {
                status_code: PublishDoneCode::TrackEnded,
                error_reason: "track ended".to_string(),
            }
        }
    }

    fn peer() -> impl Strategy<Value = SessionPeer> {
        prop_oneof![Just(SessionPeer::Client), Just(SessionPeer::Relay)]
    }

    fn attempt() -> impl Strategy<Value = Attempt> {
        let match_kind = prop_oneof![Just(PublisherMatch::Exact), Just(PublisherMatch::Prefix)];
        (match_kind, peer()).prop_map(|(match_kind, peer)| Attempt { match_kind, peer })
    }

    fn failure() -> impl Strategy<Value = Option<CreationFailure>> {
        let code = prop_oneof![
            Just(RequestErrorCode::InternalError),
            Just(RequestErrorCode::TrackDoesNotExist),
            Just(RequestErrorCode::Unauthorized),
            Just(RequestErrorCode::Timeout),
            Just(RequestErrorCode::MalformedTrack),
        ];
        proptest::option::of(
            (code, "[ab]").prop_map(|(code, reason)| CreationFailure { code, reason }),
        )
    }

    fn operation() -> impl Strategy<Value = Operation> {
        prop_oneof![
            2 => attempt().prop_map(Operation::Start),
            3 => (0..publishers().len(), attempt())
                .prop_map(|(publisher, attempt)| Operation::StartFor(publisher, attempt)),
            2 => Just(Operation::AwaitClientProducer),
            6 => (any::<Index>(), failure())
                .prop_map(|(pick, failure)| Operation::End { pick, failure }),
            1 => (any::<Index>(), failure())
                .prop_map(|(pick, failure)| Operation::EndAgain { pick, failure }),
            2 => peer().prop_map(Operation::ProducerJoined),
            2 => any::<bool>()
                .prop_map(|publisher_lost| Operation::LastProducerLost { publisher_lost }),
            2 => any::<bool>()
                .prop_map(|publisher_lost| Operation::BeginLookup { publisher_lost }),
            2 => Just(Operation::BeginRetry),
            1 => Just(Operation::FoundNoPublisher),
            1 => Just(Operation::FailCreation),
        ]
    }

    #[derive(Debug, PartialEq)]
    enum Outcome {
        None,
        Flag(bool),
        Kept,
        CreationFailed,
        Ended(PublishDoneReason),
    }

    impl From<PendingProducersOutcome> for Outcome {
        fn from(outcome: PendingProducersOutcome) -> Self {
            match outcome {
                PendingProducersOutcome::Kept => Self::Kept,
                PendingProducersOutcome::CreationFailed => Self::CreationFailed,
                PendingProducersOutcome::Ended(end) => Self::Ended(end),
            }
        }
    }

    struct Harness {
        search: PublisherSearch,
        model: Model,
        live: Vec<(AttemptId, Attempt)>,
        ended: Vec<AttemptId>,
        has_producers: bool,
    }

    impl Harness {
        fn apply(&mut self, operation: Operation) -> (Outcome, Outcome) {
            match operation {
                Operation::Start(attempt) => {
                    self.live.push((self.search.start(attempt), attempt));
                    self.model.pending_producers.add(attempt);
                }
                Operation::StartFor(publisher, attempt) => {
                    let publisher = publishers()[publisher].clone();
                    let id = self.search.start_for(publisher.clone(), attempt);
                    self.live.push((id, attempt));
                    self.model.pending_producers.add(attempt);
                    self.model.tried.insert(publisher);
                }
                Operation::AwaitClientProducer => {
                    let (_, lookup) = self.search.await_client_producer();
                    let started = Outcome::Flag(lookup.is_some());
                    self.live
                        .extend(lookup.map(|id| (id, Attempt::EXACT_CLIENT)));
                    return (started, Outcome::Flag(self.model.await_client_producer()));
                }
                Operation::End { pick, failure } => {
                    if self.live.is_empty() {
                        return (Outcome::None, Outcome::None);
                    }
                    let (id, attempt) = self.live.remove(pick.index(self.live.len()));
                    self.ended.push(id);
                    let has_producers = self.has_producers;
                    return (
                        self.search
                            .pending_producer_ended(id, failure.clone(), has_producers)
                            .into(),
                        self.model
                            .pending_producer_ended(failure, attempt, has_producers)
                            .into(),
                    );
                }
                Operation::EndAgain { pick, failure } => {
                    let id = match self.ended.len() {
                        0 => AttemptId::NONE,
                        ended => self.ended[pick.index(ended)],
                    };
                    let outcome =
                        self.search
                            .pending_producer_ended(id, failure, self.has_producers);
                    return (outcome.into(), Outcome::Kept);
                }
                Operation::ProducerJoined(peer) => {
                    self.has_producers = true;
                    self.search.producer_joined(peer);
                    self.model.producer_joined(peer);
                }
                Operation::LastProducerLost { publisher_lost } => {
                    self.has_producers = false;
                    let end = end_reason(publisher_lost);
                    return (
                        Outcome::Flag(self.search.outlive_last_producer(end.clone())),
                        Outcome::Flag(self.model.outlive_last_producer(end)),
                    );
                }
                Operation::BeginLookup { publisher_lost } => {
                    let end = end_reason(publisher_lost);
                    let lookup = self.search.begin_lookup(&end);
                    let started = Outcome::Flag(lookup.is_some());
                    self.live
                        .extend(lookup.map(|id| (id, Attempt::EXACT_CLIENT)));
                    return (started, Outcome::Flag(self.model.begin_lookup(&end)));
                }
                Operation::BeginRetry => {
                    let lookup = self.search.begin_retry();
                    let started = Outcome::Flag(lookup.is_some());
                    self.live
                        .extend(lookup.map(|id| (id, Attempt::EXACT_CLIENT)));
                    return (started, Outcome::Flag(self.model.begin_retry()));
                }
                Operation::FoundNoPublisher => {
                    self.search.found_no_publisher(self.has_producers);
                    self.model.found_no_publisher(self.has_producers);
                }
                Operation::FailCreation => {
                    self.search.fail_creation();
                    self.model.fail_creation();
                }
            }
            (Outcome::None, Outcome::None)
        }

        fn check(&self) -> Result<(), TestCaseError> {
            let (search, model) = (&self.search, &self.model);
            prop_assert_eq!(&*search.creation.borrow(), &*model.creation.borrow());
            prop_assert_eq!(
                &*search.client_producer.borrow(),
                &*model.client_producer.borrow()
            );
            let creating = *model.creation.borrow() == CreationState::Creating;
            prop_assert_eq!(search.is_creating(), creating);
            prop_assert_eq!(
                search.is_first_creation(),
                creating && model.last_producer_end.is_none()
            );
            prop_assert_eq!(search.has_attempts(), model.pending_producers.total > 0);
            prop_assert_eq!(
                search.has_exact_attempt(),
                model.pending_producers.exact > 0
            );
            prop_assert_eq!(
                search.has_client_attempt(),
                model.pending_producers.client > 0
            );
            prop_assert_eq!(search.may_look_up(), model.may_look_up());
            for publisher in publishers() {
                prop_assert_eq!(search.may_try(&publisher), model.may_try(&publisher));
            }
            Ok(())
        }
    }

    proptest! {
        #[test]
        fn the_search_behaves_as_the_counters_it_replaced(
            creating in any::<bool>(),
            watched in any::<bool>(),
            operations in vec(operation(), 1..60),
        ) {
            // Arrange: `fail_creation` changes the state only while one watches
            let state = if creating {
                CreationState::Creating
            } else {
                CreationState::Created
            };
            let mut harness = Harness {
                search: PublisherSearch::new(state.clone()),
                model: Model::new(state),
                live: Vec::new(),
                ended: Vec::new(),
                has_producers: false,
            };
            let _watchers = watched.then(|| {
                (harness.search.creation(), harness.model.creation.subscribe())
            });

            for operation in operations {
                // Act
                let (outcome, expected) = harness.apply(operation);

                // Assert
                prop_assert_eq!(outcome, expected);
                harness.check()?;
            }
        }
    }
}
