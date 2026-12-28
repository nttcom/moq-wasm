use std::time::Duration;

use moqt::RequestErrorCode;
use tokio::task::JoinHandle;
use tracing::{Instrument, Span};

#[cfg(test)]
use crate::modules::test_support::track_steps::TrackStep;
use crate::modules::{
    control_plane::{
        control_message_forwarder::ControlMessageForwarder,
        relay_context::RelayContext,
        sequences::{
            IngestRequest,
            malformed_track::{MalformedTrackCleanup, refused_as_malformed},
            release_upstream, session_peer, start_ingest,
        },
        upstream_publisher_resolver::ResolvedPublisher,
    },
    directory::{
        InMemoryLocalPubSubDirectory, ProducerJoin, TrackEntry,
        publisher_search::{AttemptId, CreationFailure},
        track::{Producer, ProducerState, SubscriptionInitiator},
    },
    domain::{
        publish_done_reason::PublishDoneReason, request_key::UpstreamRequestKey,
        session_id::SessionId, session_peer::SessionPeer,
    },
    session::subscription::UpstreamSubscription,
};

/// Sends the track's upstream SUBSCRIBE to every publisher (draft-14 §8.4).
/// `new_group_request` is the NEW_GROUP_REQUEST of the SUBSCRIBE that creates
/// the track, which the upstream SUBSCRIBEs carry too (draft-18 §10.2.13).
pub(crate) fn subscribe_publishers(
    ctx: &RelayContext,
    entry: &TrackEntry,
    subscriber_session_id: SessionId,
    publishers: Vec<ResolvedPublisher>,
    new_group_request: Option<u64>,
) {
    let attempts = ctx.directory.start_attempts(
        entry,
        publishers
            .iter()
            .map(|resolved| (resolved.publisher.id(), resolved.attempt())),
    );
    if attempts.is_empty() && !publishers.is_empty() {
        tracing::debug!(
            track_namespace = %entry.track_key.track_namespace,
            track_name = %entry.track_key.track_name,
            "upstream SUBSCRIBEs skipped: the track is gone"
        );
    }
    for (resolved, attempt) in publishers.into_iter().zip(attempts) {
        let _task = PendingProducerTask::run(
            ctx.clone(),
            entry.clone(),
            subscriber_session_id,
            resolved,
            attempt,
            new_group_request,
        );
    }
}

pub(crate) fn subscribe_initiated(
    subscription: &UpstreamSubscription,
    publisher_peer: SessionPeer,
) -> ProducerState {
    ProducerState {
        subscription: subscription.clone(),
        initiator: SubscriptionInitiator::Subscriber,
        peer: publisher_peer,
        on_demand: false,
    }
}

/// How long an upstream SUBSCRIBE may be unanswered before publishers not
/// asked yet are looked up: well below moqt's 10 s response timeout, so that
/// another publisher can still answer whoever waits.
pub(crate) const PATIENCE: Duration = Duration::from_secs(2);

pub(crate) const PUBLISH_HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);

/// A refusal as malformed latches the track (draft-18 §2.4.2).
pub(crate) struct PendingProducerTask {
    _join_handle: JoinHandle<()>,
}

enum Outcome {
    Ended(Option<CreationFailure>),
    /// The publisher's PUBLISH of the track took the SUBSCRIBE's place
    /// (draft-18 §5.1), and the pending producer was left to that PUBLISH.
    HandedToPublish,
}

impl PendingProducerTask {
    pub(crate) fn run(
        ctx: RelayContext,
        entry: TrackEntry,
        subscriber_session_id: SessionId,
        resolved: ResolvedPublisher,
        attempt: AttemptId,
        new_group_request: Option<u64>,
    ) -> Self {
        let join_handle = tokio::spawn(
            async move {
                let track_key = &entry.track_key;
                let Outcome::Ended(failure) = Self::subscribe_once(
                    &ctx,
                    &entry,
                    subscriber_session_id,
                    &resolved,
                    attempt,
                    new_group_request,
                )
                .await
                else {
                    return;
                };
                let malformed = failure
                    .as_ref()
                    .is_some_and(|failure| failure.code == RequestErrorCode::MalformedTrack);
                if ctx
                    .directory
                    .pending_producer_ended(&entry, failure, attempt)
                {
                    ctx.directory.publisher_left(&ctx.cache_store, track_key);
                }
                if malformed {
                    MalformedTrackCleanup.handle(&ctx, track_key).await;
                }
            }
            .instrument(Span::current()),
        );
        Self {
            _join_handle: join_handle,
        }
    }

    async fn subscribe_once(
        ctx: &RelayContext,
        entry: &TrackEntry,
        subscriber_session_id: SessionId,
        resolved: &ResolvedPublisher,
        attempt: AttemptId,
        new_group_request: Option<u64>,
    ) -> Outcome {
        let track_key = &entry.track_key;
        #[cfg(test)]
        ctx.directory
            .steps
            .before(TrackStep::TaskBegin(
                resolved.publisher.clone(),
                entry.clone(),
                attempt,
            ))
            .await;
        let Some(publisher_session_id) = ctx
            .upstream_publisher_resolver
            .session_of(&resolved.publisher)
            .await
        else {
            return Outcome::Ended(Some(CreationFailure {
                code: RequestErrorCode::InternalError,
                reason: "no upstream publisher could be reached".to_string(),
            }));
        };
        if !ctx
            .directory
            .begin_upstream_subscribe(entry, publisher_session_id, attempt)
        {
            tracing::debug!(
                publisher_session_id = %publisher_session_id,
                track_namespace = %track_key.track_namespace,
                track_name = %track_key.track_name,
                "upstream SUBSCRIBE skipped: the track is gone or the publisher is already subscribed"
            );
            return Outcome::Ended(None);
        }
        let request = UpstreamRequest {
            ctx,
            entry,
            subscriber_session_id,
            publisher_session_id,
            new_group_request,
        };
        let answer = request.answer_or_hand_off();
        tokio::pin!(answer);
        tokio::select! {
            outcome = &mut answer => outcome,
            () = tokio::time::sleep(PATIENCE) => {
                if ctx.directory.attempt_overdue(entry, attempt) {
                    ctx.directory.publisher_left(&ctx.cache_store, track_key);
                }
                answer.await
            }
        }
    }
}

/// The upstream SUBSCRIBE of a pending producer to one publisher session.
struct UpstreamRequest<'a> {
    ctx: &'a RelayContext,
    entry: &'a TrackEntry,
    subscriber_session_id: SessionId,
    publisher_session_id: SessionId,
    new_group_request: Option<u64>,
}

impl UpstreamRequest<'_> {
    async fn answer_or_hand_off(&self) -> Outcome {
        let Self {
            ctx,
            entry,
            publisher_session_id,
            ..
        } = *self;
        let track_key = &entry.track_key;
        #[cfg(test)]
        ctx.directory.steps.before(TrackStep::TaskAnswer).await;
        let outcome = self.answer().await;
        if let Outcome::Ended(_) = outcome {
            ctx.directory
                .end_upstream_subscribe(entry, publisher_session_id);
            return outcome;
        }
        let Some(wait) = ctx.directory.take_by_publish(entry, publisher_session_id) else {
            return Outcome::Ended(None);
        };
        let publisher_left = !ctx
            .forwarder
            .repository
            .lock()
            .await
            .has_session(publisher_session_id);
        if publisher_left
            && ctx
                .directory
                .give_up_publish_wait(entry, publisher_session_id, wait)
        {
            return Outcome::Ended(None);
        }
        tokio::time::sleep(PUBLISH_HANDOFF_TIMEOUT).await;
        if ctx
            .directory
            .give_up_publish_wait(entry, publisher_session_id, wait)
        {
            tracing::warn!(
                publisher_session_id = %publisher_session_id,
                track_namespace = %track_key.track_namespace,
                track_name = %track_key.track_name,
                "no PUBLISH took the place of the upstream SUBSCRIBE in time"
            );
            return Outcome::Ended(Some(moqt::RequestFailure::Timeout.into()));
        }
        Outcome::HandedToPublish
    }

    async fn answer(&self) -> Outcome {
        let Self {
            ctx,
            entry,
            subscriber_session_id,
            publisher_session_id,
            new_group_request,
        } = *self;
        let track_key = &entry.track_key;
        let publisher_peer = session_peer(publisher_session_id, &ctx.forwarder).await;
        // An UNSUBSCRIBE of the track still waiting for the publisher goes
        // first: moqt refuses a second subscription of it.
        ctx.forwarder.queues.flushed(publisher_session_id).await;
        let subscription = match ctx
            .forwarder
            .subscribe(
                publisher_session_id,
                track_key.track_namespace.clone(),
                track_key.track_name.clone(),
                new_group_request,
            )
            .await
        {
            Ok(subscription) => subscription,
            Err(error) if gives_way_to_publish(&error) => {
                tracing::debug!(
                    %error,
                    publisher_session_id = %publisher_session_id,
                    track_namespace = %track_key.track_namespace,
                    track_name = %track_key.track_name,
                    "upstream SUBSCRIBE gave way to the publisher's PUBLISH of the track"
                );
                return Outcome::HandedToPublish;
            }
            Err(error) => {
                let malformed = refused_as_malformed(&error);
                tracing::warn!(
                    %error,
                    malformed_track = malformed,
                    publisher_session_id = %publisher_session_id,
                    track_namespace = %track_key.track_namespace,
                    track_name = %track_key.track_name,
                    "upstream SUBSCRIBE failed"
                );
                if malformed {
                    ctx.cache_store.get_or_create(track_key).mark_malformed();
                }
                return Outcome::Ended(Some(error.into()));
            }
        };
        tracing::info!(
            publisher_session_id = %publisher_session_id,
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name,
            track_alias = subscription.track_alias(),
            subscription_expires = subscription
                .expires()
                .map_or(0, |expires| expires.as_millis() as u64),
            "upstream SUBSCRIBE_OK received"
        );
        if let Some(new_group_request) = new_group_request {
            let largest_group = subscription
                .content_exists()
                .largest()
                .map(|location| location.group_id);
            ctx.directory
                .record_new_group_request(entry, new_group_request, largest_group);
        }

        let upstream_request_id = subscription.request_id();
        let join =
            if ctx
                .directory
                .track_takes_publisher(entry, publisher_session_id, publisher_peer)
            {
                #[cfg(test)]
                ctx.directory.steps.before(TrackStep::TaskIngest).await;
                let Some(ingest) = start_ingest(
                    &ctx.forwarder,
                    &ctx.cache_store,
                    IngestRequest {
                        subscriber_session_id,
                        publisher_session_id,
                        track_key: track_key.clone(),
                        subscription: subscription.clone(),
                    },
                )
                .await
                else {
                    return Outcome::Ended(Some(CreationFailure::publisher_not_found()));
                };
                ctx.directory.add_upstream_subscription_to_track(
                    entry,
                    publisher_session_id,
                    Producer::new(subscribe_initiated(&subscription, publisher_peer), ingest),
                )
            } else {
                ProducerJoin::NotTaken
            };
        match join {
            ProducerJoin::Added => {}
            ProducerJoin::NotTaken => {
                release_upstream(&ctx.forwarder, publisher_session_id, &subscription).await;
                return Outcome::Ended(None);
            }
        }
        #[cfg(test)]
        ctx.directory.steps.before(TrackStep::TaskCheckGone).await;
        if end_if_publisher_gone(
            &ctx.directory,
            &ctx.forwarder,
            UpstreamRequestKey::new(publisher_session_id, upstream_request_id),
        )
        .await
        {
            return Outcome::Ended(Some(CreationFailure::publisher_not_found()));
        }
        tracing::info!(
            publisher_session_id = %publisher_session_id,
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name,
            "upstream publisher joined the track"
        );
        Outcome::Ended(None)
    }
}

/// Whether the upstream SUBSCRIBE ended for the publisher's PUBLISH of the
/// track (draft-18 §5.1): moqt withdrew it as the PUBLISH crossed it, or
/// refused it unsent as the PUBLISH holds the track on the connection, or the
/// publisher refused it with DUPLICATE_SUBSCRIPTION as its PUBLISH is
/// Pending. That PUBLISH reaches the publisher's worker; after the refusal,
/// only from a publisher that keeps §5.1.
fn gives_way_to_publish(error: &moqt::RequestFailure) -> bool {
    matches!(
        error,
        moqt::RequestFailure::Withdrawn
            | moqt::RequestFailure::DuplicateSubscription
            | moqt::RequestFailure::Rejected {
                code: RequestErrorCode::DuplicateSubscription,
                ..
            }
    )
}

async fn end_if_publisher_gone(
    table: &InMemoryLocalPubSubDirectory,
    forwarder: &ControlMessageForwarder,
    key: UpstreamRequestKey,
) -> bool {
    let publisher_session_gone = !forwarder
        .repository
        .lock()
        .await
        .has_session(key.session_id);
    if publisher_session_gone {
        tracing::debug!(
            publisher_session_id = %key.session_id,
            request_id = %key.request_id,
            "publisher session closed before its upstream subscription was registered"
        );
        table.end_upstream_subscription(key, PublishDoneReason::publisher_session_closed());
    }
    publisher_session_gone
}

#[cfg(test)]
mod tests {
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use std::{sync::OnceLock, time::Duration};

    use moqt::object::ContentExists;

    use std::sync::Arc;

    use super::*;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        control_plane::upstream_publisher_resolver::UpstreamPublisher,
        directory::{
            TrackLookup,
            publisher_search::{Attempt, CreationState},
        },
        domain::publisher_match::PublisherMatch,
        session::{Session, session_repository::SessionRepository},
        test_support::{
            directory_fixtures::{
                PREFIX_CLIENT, PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, delivery_control,
                register_downstream, start_attempt, table_with_upstream, track_key,
            },
            mock_session::{
                RecordedControlMessages, mock_session_answering_subscribe,
                mock_session_failing_subscribe, recorded_session_answering_subscribe,
                recorded_session_answering_subscribe_after,
                recorded_session_refusing_subscribe_after, session_repository_with_session,
                wait_until,
            },
        },
    };

    const SUBSCRIBER_SESSION: SessionId = SessionId::new(2);
    const LATE_PUBLISHER_SESSION: SessionId = SessionId::new(3);
    const LATE_UPSTREAM_REQUEST_ID: u64 = 1;

    fn deps(
        table: Arc<InMemoryLocalPubSubDirectory>,
        repository: Arc<tokio::sync::Mutex<SessionRepository>>,
    ) -> RelayContext {
        RelayContext {
            directory: table,
            ..RelayContext::for_test(repository)
        }
    }

    async fn answer_from(
        table: Arc<InMemoryLocalPubSubDirectory>,
        publisher_session_id: SessionId,
        session: Box<dyn Session>,
    ) {
        let repository = session_repository_with_session(
            publisher_session_id,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        answer_through(table, repository, publisher_session_id).await;
    }

    async fn answer_through(
        table: Arc<InMemoryLocalPubSubDirectory>,
        repository: Arc<tokio::sync::Mutex<SessionRepository>>,
        publisher_session_id: SessionId,
    ) {
        let entry = table
            .track_entry(&track_key())
            .expect("a track entry to answer for");
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        let task = PendingProducerTask::run(
            deps(table, repository),
            entry,
            SUBSCRIBER_SESSION,
            ResolvedPublisher::new(
                UpstreamPublisher::Session(publisher_session_id),
                PublisherMatch::Exact,
            ),
            attempt,
            None,
        );
        tokio::time::timeout(Duration::from_secs(1), task._join_handle)
            .await
            .expect("the SUBSCRIBE should be answered")
            .unwrap();
    }

    async fn answer_recorded(
        table: Arc<InMemoryLocalPubSubDirectory>,
        publisher_session_id: SessionId,
    ) -> RecordedControlMessages {
        let (session, recorded) = recorded_session_answering_subscribe(|| ContentExists::False);
        answer_from(table, publisher_session_id, session).await;
        recorded
    }

    #[tokio::test]
    async fn the_first_answer_creates_the_track() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, _reservation, _) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };

        // Act
        let recorded = answer_recorded(table.clone(), LATE_PUBLISHER_SESSION).await;

        // Assert
        assert_eq!(*creation.borrow(), CreationState::Created);
        assert!(table.has_upstream_subscription(
            &track_key(),
            UpstreamRequestKey::new(LATE_PUBLISHER_SESSION, LATE_UPSTREAM_REQUEST_ID)
        ));
        recorded.wait_ingest_started(LATE_UPSTREAM_REQUEST_ID).await;
    }

    #[tokio::test]
    async fn a_publisher_answering_after_the_track_ended_is_unsubscribed() {
        // Arrange: the track ends as the publisher sends SUBSCRIBE_OK
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(_creation, _reservation, _) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        let ending_table = table.clone();
        let (session, recorded) = recorded_session_answering_subscribe(move || {
            ending_table.remove_upstream_track(&track_key());
            ContentExists::False
        });

        // Act
        answer_from(table.clone(), LATE_PUBLISHER_SESSION, session).await;

        // Assert
        assert_eq!(
            recorded.unsubscribed_request_ids(),
            vec![LATE_UPSTREAM_REQUEST_ID]
        );
        assert!(recorded.data_receivers().is_empty());
        assert!(table.upstream_tracks.is_empty());
    }

    #[tokio::test]
    async fn a_publisher_already_feeding_the_track_is_not_subscribed_again() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);

        // Act
        let recorded = answer_recorded(table.clone(), PUBLISHER_SESSION).await;

        // Assert
        assert!(recorded.subscribed_track_names().is_empty());
        assert!(table.has_upstream_subscription(
            &track_key(),
            UpstreamRequestKey::new(PUBLISHER_SESSION, UPSTREAM_REQUEST_ID)
        ));
    }

    #[tokio::test]
    async fn a_publisher_with_a_subscribe_in_flight_is_not_subscribed_again() {
        // Arrange: the first SUBSCRIBE waits for its answer
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, reservation, _) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        let gate = Arc::new(tokio::sync::Notify::new());
        let (session, recorded) = recorded_session_answering_subscribe_after(gate.clone());
        let repository = session_repository_with_session(
            LATE_PUBLISHER_SESSION,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let deps = deps(table.clone(), repository);
        let [first_attempt, second_attempt] =
            [(); 2].map(|()| start_attempt(&table, reservation.entry(), Attempt::EXACT_CLIENT));
        let first = PendingProducerTask::run(
            deps.clone(),
            reservation.entry().clone(),
            SUBSCRIBER_SESSION,
            ResolvedPublisher::new(
                UpstreamPublisher::Session(LATE_PUBLISHER_SESSION),
                PublisherMatch::Exact,
            ),
            first_attempt,
            None,
        );
        wait_until(|| recorded.subscribed_track_names().len() == 1)
            .await
            .expect("the first SUBSCRIBE should be sent");

        // Act
        let second = PendingProducerTask::run(
            deps,
            reservation.entry().clone(),
            SUBSCRIBER_SESSION,
            ResolvedPublisher::new(
                UpstreamPublisher::Session(LATE_PUBLISHER_SESSION),
                PublisherMatch::Exact,
            ),
            second_attempt,
            None,
        );
        tokio::time::timeout(Duration::from_secs(1), second._join_handle)
            .await
            .expect("the second task should end without waiting for the first")
            .unwrap();
        gate.notify_one();
        first._join_handle.await.unwrap();

        // Assert
        assert_eq!(recorded.subscribed_track_names().len(), 1);
        assert!(recorded.unsubscribed_request_ids().is_empty());
        assert_eq!(*creation.borrow(), CreationState::Created);
        assert!(table.has_upstream_subscription(
            &track_key(),
            UpstreamRequestKey::new(LATE_PUBLISHER_SESSION, LATE_UPSTREAM_REQUEST_ID)
        ));
    }

    #[tokio::test]
    async fn a_subscribe_answered_after_its_track_was_created_again_leaves_the_new_track_alone() {
        // Arrange: the new entry's own SUBSCRIBE to the same publisher is in flight too
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(_old_creation, old_reservation, _) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        let gate = Arc::new(tokio::sync::Notify::new());
        let (session, recorded) = recorded_session_refusing_subscribe_after(
            gate.clone(),
            RequestErrorCode::InternalError,
        );
        let repository = session_repository_with_session(
            LATE_PUBLISHER_SESSION,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let old_attempt = start_attempt(&table, old_reservation.entry(), Attempt::EXACT_CLIENT);
        let old = PendingProducerTask::run(
            deps(table.clone(), repository),
            old_reservation.entry().clone(),
            SUBSCRIBER_SESSION,
            ResolvedPublisher::new(
                UpstreamPublisher::Session(LATE_PUBLISHER_SESSION),
                PublisherMatch::Exact,
            ),
            old_attempt,
            None,
        );
        wait_until(|| recorded.subscribed_track_names().len() == 1)
            .await
            .expect("the old SUBSCRIBE should be sent");
        table.remove_upstream_track(&track_key());
        let TrackLookup::Started(new_creation, new_reservation, new_lookup) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("a SUBSCRIBE after the removal starts a new creation");
        };
        let new_entry = new_reservation.entry().clone();
        assert!(table.begin_upstream_subscribe(&new_entry, LATE_PUBLISHER_SESSION, new_lookup));

        // Act
        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(1), old._join_handle)
            .await
            .expect("the old SUBSCRIBE should be answered")
            .unwrap();

        // Assert: the new entry keeps its claim on the publisher
        assert_eq!(*new_creation.borrow(), CreationState::Creating);
        assert!(!table.begin_upstream_subscribe(&new_entry, LATE_PUBLISHER_SESSION, new_lookup));
        // Assert: its creator is its only pending producer, so ending it fails the creation
        table.pending_producer_ended(&new_entry, None, new_lookup);
        assert!(matches!(*new_creation.borrow(), CreationState::Failed(_)));
    }

    #[tokio::test]
    async fn a_prefix_subscribe_answered_after_its_track_was_created_again_leaves_the_new_track_alone()
     {
        // Arrange: the old entry is gone while its prefix SUBSCRIBE is in flight
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(_old_creation, old_reservation, _) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        let gate = Arc::new(tokio::sync::Notify::new());
        let (session, recorded) = recorded_session_answering_subscribe_after(gate.clone());
        let repository = session_repository_with_session(
            LATE_PUBLISHER_SESSION,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let old_attempt = start_attempt(&table, old_reservation.entry(), PREFIX_CLIENT);
        let old = PendingProducerTask::run(
            deps(table.clone(), repository),
            old_reservation.entry().clone(),
            SUBSCRIBER_SESSION,
            ResolvedPublisher::new(
                UpstreamPublisher::Session(LATE_PUBLISHER_SESSION),
                PublisherMatch::Prefix,
            ),
            old_attempt,
            None,
        );
        wait_until(|| recorded.subscribed_track_names().len() == 1)
            .await
            .expect("the old SUBSCRIBE should be sent");
        table.remove_upstream_track(&track_key());
        let TrackLookup::Started(new_creation, new_reservation, new_lookup) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("a SUBSCRIBE after the removal starts a new creation");
        };
        let new_entry = new_reservation.entry().clone();

        // Act: the old SUBSCRIBE is answered with SUBSCRIBE_OK
        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(1), old._join_handle)
            .await
            .expect("the old SUBSCRIBE should be answered")
            .unwrap();

        // Assert: the old upstream subscription is unsubscribed and attaches to neither entry
        assert_eq!(
            recorded.unsubscribed_request_ids(),
            vec![LATE_UPSTREAM_REQUEST_ID]
        );
        assert!(recorded.data_receivers().is_empty());
        assert!(!table.has_upstream_subscription(
            &track_key(),
            UpstreamRequestKey::new(LATE_PUBLISHER_SESSION, LATE_UPSTREAM_REQUEST_ID)
        ));
        assert_eq!(*new_creation.borrow(), CreationState::Creating);
        assert!(table.begin_upstream_subscribe(&new_entry, LATE_PUBLISHER_SESSION, new_lookup));
    }

    #[tokio::test]
    async fn a_publisher_answering_while_the_track_lives_joins_it() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            SUBSCRIBER_SESSION,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        )
        .unwrap();
        let table = Arc::new(table);

        // Act
        let recorded = answer_recorded(table.clone(), LATE_PUBLISHER_SESSION).await;

        // Assert
        assert!(recorded.unsubscribed_request_ids().is_empty());
        recorded.wait_ingest_started(LATE_UPSTREAM_REQUEST_ID).await;
        assert!(recorded.ingests_stopped().is_empty());
        assert!(table.has_upstream_subscription(
            &track_key(),
            UpstreamRequestKey::new(LATE_PUBLISHER_SESSION, LATE_UPSTREAM_REQUEST_ID)
        ));
    }

    #[tokio::test]
    async fn a_subscribe_withdrawn_for_the_publish_of_a_session_that_left_ends_its_pending_producer()
     {
        // Arrange: the session leaves the repository as moqt withdraws the
        // SUBSCRIBE for its PUBLISH of the track (draft-18 §5.1), so its
        // cleanup found no wait for that PUBLISH to end
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, reservation, lookup) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        let cell = Arc::new(OnceLock::<Arc<tokio::sync::Mutex<SessionRepository>>>::new());
        let closing_cell = cell.clone();
        let closing_session = mock_session_failing_subscribe(move || {
            closing_cell
                .get()
                .unwrap()
                .try_lock()
                .unwrap()
                .remove(LATE_PUBLISHER_SESSION);
            moqt::RequestFailure::Withdrawn
        });
        let repository = session_repository_with_session(
            LATE_PUBLISHER_SESSION,
            closing_session,
            VerifiedToken::full_access(),
        )
        .await;
        let _ = cell.set(repository.clone());

        // Act: the SUBSCRIBE that created the track ends its own pending producer
        answer_through(table.clone(), repository, LATE_PUBLISHER_SESSION).await;
        table.pending_producer_ended(reservation.entry(), None, lookup);

        // Assert: no PUBLISH is coming, so the creation fails
        assert!(matches!(*creation.borrow(), CreationState::Failed(_)));
    }

    #[tokio::test]
    async fn a_publisher_answering_after_every_subscriber_left_is_unsubscribed() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Publisher);
        let table = Arc::new(table);

        // Act
        let recorded = answer_recorded(table.clone(), LATE_PUBLISHER_SESSION).await;

        // Assert
        assert_eq!(
            recorded.unsubscribed_request_ids(),
            vec![LATE_UPSTREAM_REQUEST_ID]
        );
        assert!(recorded.data_receivers().is_empty());
        assert!(!table.has_upstream_subscription(
            &track_key(),
            UpstreamRequestKey::new(LATE_PUBLISHER_SESSION, LATE_UPSTREAM_REQUEST_ID)
        ));
    }

    #[tokio::test]
    async fn a_publisher_whose_session_ended_while_answering_is_not_kept_on_the_track() {
        // Arrange: the session leaves the repository as it sends SUBSCRIBE_OK
        let (table, _) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            SUBSCRIBER_SESSION,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        )
        .unwrap();
        let table = Arc::new(table);
        let cell = Arc::new(OnceLock::<Arc<tokio::sync::Mutex<SessionRepository>>>::new());
        let closing_cell = cell.clone();
        let closing_session = mock_session_answering_subscribe(move || {
            closing_cell
                .get()
                .unwrap()
                .try_lock()
                .unwrap()
                .remove(LATE_PUBLISHER_SESSION);
            ContentExists::False
        });
        let repository = session_repository_with_session(
            LATE_PUBLISHER_SESSION,
            closing_session,
            VerifiedToken::full_access(),
        )
        .await;
        let _ = cell.set(repository.clone());
        let entry = table.track_entry(&track_key()).unwrap();
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);

        // Act
        let task = PendingProducerTask::run(
            deps(table.clone(), repository),
            entry,
            SUBSCRIBER_SESSION,
            ResolvedPublisher::new(
                UpstreamPublisher::Session(LATE_PUBLISHER_SESSION),
                PublisherMatch::Exact,
            ),
            attempt,
            None,
        );
        tokio::time::timeout(Duration::from_secs(1), task._join_handle)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert!(!table.has_upstream_subscription(
            &track_key(),
            UpstreamRequestKey::new(LATE_PUBLISHER_SESSION, LATE_UPSTREAM_REQUEST_ID)
        ));
    }
}
