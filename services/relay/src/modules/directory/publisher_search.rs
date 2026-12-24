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
}
