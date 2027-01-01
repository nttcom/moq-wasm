mod pending_subscribes;
pub(crate) mod session_cleanup;
mod session_event_span;
mod session_worker;

use std::collections::HashMap;

use tokio::sync::mpsc;
use tokio::task::{Id, JoinError, JoinSet};

use self::{session_cleanup::abandon_session, session_worker::SessionWorker};
use crate::modules::{
    control_plane::relay_context::RelayContext, domain::session_id::SessionId,
    session::session_repository::SessionAdded,
};

pub(crate) struct SessionWorkers {
    join_handle: tokio::task::JoinHandle<()>,
}

fn handle_worker_exit(
    result: Result<(Id, SessionId), JoinError>,
    worker_sessions: &mut HashMap<Id, SessionId>,
    ctx: &RelayContext,
    workers: &mut JoinSet<SessionId>,
) {
    match result {
        Ok((task_id, session_id)) => {
            worker_sessions.remove(&task_id);
            tracing::debug!(session_id = session_id.as_u64(), "session worker exited");
        }
        Err(error) => {
            let Some(session_id) = worker_sessions.remove(&error.id()) else {
                tracing::error!(?error, "session cleanup task failed");
                return;
            };
            tracing::error!(
                session_id = session_id.as_u64(),
                ?error,
                "session worker panicked"
            );
            if error.is_panic() {
                workers.spawn(abandon_session(session_id, ctx.clone()));
            }
        }
    }
}

impl SessionWorkers {
    pub(crate) fn run(
        mut session_added_receiver: mpsc::UnboundedReceiver<SessionAdded>,
        ctx: RelayContext,
    ) -> Self {
        let join_handle = tokio::task::Builder::new()
            .name("Relay Session Workers")
            .spawn(async move {
                let mut workers: JoinSet<SessionId> = JoinSet::new();
                let mut worker_sessions: HashMap<Id, SessionId> = HashMap::new();
                loop {
                    tokio::select! {
                        result = workers.join_next_with_id(), if !workers.is_empty() => {
                            if let Some(result) = result {
                                handle_worker_exit(result, &mut worker_sessions, &ctx, &mut workers);
                            }
                        }
                        session_added = session_added_receiver.recv() => {
                            let Some(SessionAdded { session_id, mailbox_receiver }) = session_added else {
                                tracing::debug!("session registration channel closed; awaiting the workers");
                                break;
                            };
                            let task_id = workers
                                .spawn(SessionWorker::run(session_id, mailbox_receiver, ctx.clone()))
                                .id();
                            worker_sessions.insert(task_id, session_id);
                        }
                    }
                }
                while let Some(result) = workers.join_next_with_id().await {
                    handle_worker_exit(result, &mut worker_sessions, &ctx, &mut workers);
                }
            })
            .unwrap();
        Self { join_handle }
    }
}

impl Drop for SessionWorkers {
    fn drop(&mut self) {
        tracing::debug!("session workers dropped");
        self.join_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures::future::BoxFuture;

    use crate::config::DEFAULT_FETCH_FILL_TIMEOUT;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        domain::{
            request_key::UpstreamRequestKey, session_id::SessionId, session_peer::SessionPeer,
            track_key::TrackKey,
        },
        namespace_registry::namespace_state::NamespaceSubscription,
        session::{
            handler::publish_namespace::PublishNamespaceHandler,
            moqt_session_event::MoqtSessionEvent, session_queues::MAX_WAITING,
            session_repository::NewSession,
        },
        test_support::{
            directory_fixtures::{client_subscription, namespaces_and_tracks},
            mock_session::{
                FetchAnswer, MockFetchHandler, MockPublishHandler, MockPublishNamespaceHandler,
                MockSubscribeHandler, MockSubscribeNamespaceHandler, RecordedControlMessages,
                SentPublish, add_recorded_relay_session, mock_new_session,
                recorded_session_answering_fetch, recorded_session_answering_subscribe,
                recorded_session_delaying_publish_namespace,
                recorded_session_holding_publish_namespace, wait_until,
            },
            running_session_workers::RunningSessionWorkers,
            stub_route_registry::StubRouteRegistry,
        },
    };
    use moqt::{TerminationErrorCode, TrackNamespace, namespace::NamespaceInterest};

    mod remote_offers;

    const WAIT_TIMEOUT: Duration = Duration::from_secs(3);

    impl RunningSessionWorkers {
        async fn register_remote_relay(
            &self,
            relay_id: &str,
            session_id: SessionId,
        ) -> RecordedControlMessages {
            let recorded = self.register_session(session_id).await;
            self.inter_relay_connection_manager
                .record_dialed(relay_id, session_id);
            recorded
        }

        async fn register_session(&self, session_id: SessionId) -> RecordedControlMessages {
            let (new_session, recorded) =
                mock_new_session(session_id, VerifiedToken::full_access());
            self.repo.lock().await.add(new_session);
            recorded
        }

        async fn register_publisher(
            &self,
            session_id: SessionId,
            track_namespace: &str,
        ) -> RecordedControlMessages {
            let recorded = self.register_session(session_id).await;
            self.namespaces.state().publish(
                UpstreamRequestKey::new(session_id, 0),
                SessionPeer::Client,
                &ns(track_namespace),
            );
            recorded
        }

        async fn register_namespace_subscriber(
            &self,
            session_id: SessionId,
            track_namespace_prefix: &str,
        ) -> RecordedControlMessages {
            self.register_namespace_subscription(
                session_id,
                track_namespace_prefix,
                namespaces_and_tracks(SessionPeer::Client),
            )
            .await
        }

        async fn register_namespace_subscription(
            &self,
            session_id: SessionId,
            track_namespace_prefix: &str,
            subscription: NamespaceSubscription,
        ) -> RecordedControlMessages {
            let recorded = self.register_session(session_id).await;
            assert!(self.namespaces.state().subscribe(
                session_id,
                &ns(track_namespace_prefix),
                subscription
            ));
            recorded
        }

        async fn wait_until_handled(
            &self,
            session_id: SessionId,
            recorded: &RecordedControlMessages,
        ) {
            recorded.send_event(MoqtSessionEvent::Disconnected());
            self.session_leaves(session_id)
                .await
                .expect("the session should leave after its earlier events");
        }

        fn live_worker_count(&self) -> usize {
            Arc::strong_count(&self.cache_store) - self.cache_store_references_without_workers
        }

        async fn session_leaves(
            &self,
            session_id: SessionId,
        ) -> Result<(), tokio::time::error::Elapsed> {
            tokio::time::timeout(WAIT_TIMEOUT, async {
                while self.repo.lock().await.mailbox(session_id).is_some() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
        }

        async fn wait_for_live_workers(&self, expected: usize) {
            tokio::time::timeout(WAIT_TIMEOUT, async {
                while self.live_worker_count() != expected {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "expected {expected} live session workers, found {}",
                    self.live_worker_count()
                )
            });
        }
    }

    fn publish_namespace(track_namespace: &str) -> MoqtSessionEvent {
        MoqtSessionEvent::PublishNamespace(Box::new(MockPublishNamespaceHandler::new(
            track_namespace,
        )))
    }

    fn publish(track_namespace: &str, track_name: &str) -> MoqtSessionEvent {
        MoqtSessionEvent::Publish(Box::new(MockPublishHandler::new(
            track_namespace,
            track_name,
            0,
        )))
    }

    async fn wait_for_publishes(
        recorded: &RecordedControlMessages,
        count: usize,
    ) -> Result<Vec<SentPublish>, tokio::time::error::Elapsed> {
        tokio::time::timeout(WAIT_TIMEOUT, async {
            loop {
                let publishes = recorded.publishes();
                if publishes.len() >= count {
                    return publishes;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
    }

    #[tokio::test]
    async fn publish_reaches_the_track_subscribers_with_their_forward_state() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let paused = workers
            .register_namespace_subscription(
                SessionId::new(2),
                "ns",
                NamespaceSubscription {
                    forward: false,
                    ..client_subscription(NamespaceInterest::Tracks)
                },
            )
            .await;
        let draft14 = workers
            .register_namespace_subscriber(SessionId::new(3), "ns")
            .await;
        let publisher = workers.register_session(SessionId::new(1)).await;

        // Act
        publisher.send_event(publish("ns", "track"));

        // Assert: draft-18 §10.19 gives the PUBLISH the FORWARD of the SUBSCRIBE_TRACKS
        let paused = wait_for_publishes(&paused, 1).await.unwrap();
        let draft14 = wait_for_publishes(&draft14, 1).await.unwrap();
        assert!(!paused[0].forward);
        assert!(draft14[0].forward);
    }

    #[tokio::test]
    async fn publish_reaches_another_relay_in_the_forward_state_it_was_published_in() {
        // Arrange
        let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
            StubRouteRegistry::with_namespace_subscribers(vec!["relay-2"]),
        ));
        let remote_relay = workers
            .register_remote_relay("relay-2", SessionId::new(2))
            .await;
        let publisher = workers.register_session(SessionId::new(1)).await;

        // Act
        publisher.send_event(MoqtSessionEvent::Publish(Box::new(
            MockPublishHandler::new("ns", "on-demand", 0).on_demand(),
        )));
        publisher.send_event(publish("ns", "forwarded"));

        // Assert: the on-demand track arrives in Forward State 0, the other in Forward State 1
        let publishes = wait_for_publishes(&remote_relay, 2).await.unwrap();
        let forward_of = |track_name: &str| {
            publishes
                .iter()
                .find(|publish| publish.track_name == track_name)
                .map(|publish| publish.forward)
        };
        assert_eq!(forward_of("on-demand"), Some(false));
        assert_eq!(forward_of("forwarded"), Some(true));
    }

    #[tokio::test]
    async fn publish_skips_a_publisher_whose_subscription_leaves_out_its_own_tracks() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let publisher = workers
            .register_namespace_subscription(
                SessionId::new(1),
                "ns",
                client_subscription(NamespaceInterest::Tracks),
            )
            .await;
        let other = workers
            .register_namespace_subscriber(SessionId::new(2), "ns")
            .await;

        // Act
        publisher.send_event(publish("ns", "track"));
        wait_for_publishes(&other, 1).await.unwrap();
        workers
            .wait_until_handled(SessionId::new(1), &publisher)
            .await;

        // Assert: draft-18 §6.1 leaves out the tracks published by the subscriber
        assert!(publisher.publishes().is_empty());
    }

    #[tokio::test]
    async fn publish_is_echoed_to_a_publisher_whose_subscription_echoes_its_tracks() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let publisher = workers
            .register_namespace_subscriber(SessionId::new(1), "ns")
            .await;

        // Act
        publisher.send_event(publish("ns", "track"));

        // Assert: draft-14 §6.1 echoes PUBLISH back to the endpoint that sent it
        wait_for_publishes(&publisher, 1)
            .await
            .expect("the publisher should receive its own PUBLISH");
    }

    #[tokio::test]
    async fn publish_and_publish_namespace_go_only_to_the_subscriptions_asking_for_them() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let namespaces = workers
            .register_namespace_subscription(
                SessionId::new(2),
                "ns",
                client_subscription(NamespaceInterest::Namespaces),
            )
            .await;
        let tracks = workers
            .register_namespace_subscription(
                SessionId::new(3),
                "ns",
                client_subscription(NamespaceInterest::Tracks),
            )
            .await;
        let publisher = workers.register_session(SessionId::new(1)).await;

        // Act
        publisher.send_event(publish_namespace("ns/a"));
        publisher.send_event(publish("ns", "track"));
        let published = wait_for_publishes(&tracks, 1).await.unwrap();
        workers
            .wait_until_handled(SessionId::new(1), &publisher)
            .await;

        // Assert: draft-18 §6.1 answers SUBSCRIBE_NAMESPACE with namespaces and SUBSCRIBE_TRACKS with PUBLISH
        assert_eq!(namespaces.publish_namespaces(), ["ns/a"]);
        assert!(namespaces.publishes().is_empty());
        assert!(tracks.publish_namespaces().is_empty());
        assert_eq!(published.len(), 1);
    }

    async fn wait_for_publish_namespaces(
        recorded: &RecordedControlMessages,
        expected: &[&str],
    ) -> Result<(), tokio::time::error::Elapsed> {
        tokio::time::timeout(WAIT_TIMEOUT, async {
            while recorded.publish_namespaces() != expected {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
    }

    /// Session 1, the publisher of `ns`, accepts a FETCH and then sends no
    /// object.
    async fn stalled_fetch_publisher(workers: &RunningSessionWorkers) -> RecordedControlMessages {
        let (session, upstream) = recorded_session_answering_fetch(FetchAnswer::FetchOk);
        workers.repo.lock().await.add(NewSession {
            session_id: SessionId::new(1),
            session,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        });
        workers.namespaces.state().publish(
            UpstreamRequestKey::new(SessionId::new(1), 0),
            SessionPeer::Client,
            &ns("ns"),
        );
        upstream
    }

    #[tokio::test]
    async fn a_disconnected_session_leaves_the_repository_with_its_worker() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let session = workers.register_session(SessionId::new(5)).await;
        workers.wait_for_live_workers(1).await;

        // Act
        session.send_event(MoqtSessionEvent::Disconnected());
        workers.wait_for_live_workers(0).await;

        // Assert
        assert!(
            workers
                .repo
                .lock()
                .await
                .mailbox(SessionId::new(5))
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_failing_event_stream_cleans_the_session_up() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let session = workers.register_session(SessionId::new(5)).await;
        workers.wait_for_live_workers(1).await;

        // Act
        session.fail_event_stream();
        workers.wait_for_live_workers(0).await;

        // Assert
        assert!(
            workers
                .repo
                .lock()
                .await
                .mailbox(SessionId::new(5))
                .is_none()
        );
    }

    struct PanickingPublishNamespaceHandler;

    impl PublishNamespaceHandler for PanickingPublishNamespaceHandler {
        fn trace_context(&self) -> Option<&moqt::TraceContext> {
            None
        }

        fn request_id(&self) -> u64 {
            0
        }

        fn track_namespace(&self) -> &TrackNamespace {
            panic!("track_namespace panicked");
        }

        fn ok(&self) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
            Box::pin(async move { Ok(()) })
        }

        fn error(
            &self,
            _code: moqt::RequestErrorCode,
            _reason_phrase: String,
        ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
            Box::pin(async move { Ok(()) })
        }
    }

    #[tokio::test]
    async fn a_session_whose_worker_panics_is_closed_and_cleaned_up() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let recorded = workers.register_publisher(SessionId::new(1), "ns").await;
        workers.wait_for_live_workers(1).await;

        // Act
        recorded.send_event(MoqtSessionEvent::PublishNamespace(Box::new(
            PanickingPublishNamespaceHandler,
        )));

        // Assert
        workers
            .session_leaves(SessionId::new(1))
            .await
            .expect("the panicked session should be cleaned up");
        assert!(!workers.namespaces.state().has_publishers(&ns("ns")));
        assert_eq!(
            recorded.closes(),
            vec![(
                TerminationErrorCode::InternalError,
                "session worker failed".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn an_unanswered_upstream_fetch_does_not_hold_later_events_of_the_session() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        workers.register_publisher(SessionId::new(1), "ns").await;
        let subscriber = workers.register_session(SessionId::new(2)).await;
        workers.wait_for_live_workers(2).await;
        subscriber.send_event(MoqtSessionEvent::Fetch(Box::new(
            MockFetchHandler::default(),
        )));

        // Act
        subscriber.send_event(MoqtSessionEvent::Disconnected());

        // Assert
        workers.session_leaves(SessionId::new(2)).await.expect(
            "the event after the FETCH should be handled while the upstream FETCH is pending",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_fetch_cancel_cancels_the_sessions_running_fetch() {
        // Arrange: the publisher accepts the FETCH and then sends no object
        let workers = RunningSessionWorkers::start();
        let upstream = stalled_fetch_publisher(&workers).await;
        let subscriber = workers.register_session(SessionId::new(2)).await;
        subscriber.send_event(MoqtSessionEvent::Fetch(Box::new(
            MockFetchHandler::default(),
        )));
        upstream.wait_for_upstream_fetch().await;

        // Act
        subscriber.send_event(MoqtSessionEvent::FetchCancel { request_id: 0 });

        // Assert
        upstream.wait_for_upstream_cancel().await;
        assert_eq!(
            *upstream.fetch_cancelled_request_ids.lock().unwrap(),
            vec![0]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscriber_leaving_cancels_its_running_fetch() {
        // Arrange: the publisher accepts the FETCH and then sends no object
        let workers = RunningSessionWorkers::start();
        let upstream = stalled_fetch_publisher(&workers).await;
        let subscriber = workers.register_session(SessionId::new(2)).await;
        subscriber.send_event(MoqtSessionEvent::Fetch(Box::new(
            MockFetchHandler::default(),
        )));
        upstream.wait_for_upstream_fetch().await;

        // Act
        subscriber.send_event(MoqtSessionEvent::Disconnected());

        // Assert
        upstream.wait_for_upstream_cancel().await;
        assert_eq!(
            *upstream.fetch_cancelled_request_ids.lock().unwrap(),
            vec![0]
        );
        workers
            .session_leaves(SessionId::new(2))
            .await
            .expect("the session should leave");
    }

    #[tokio::test(start_paused = true)]
    async fn an_upstream_fetch_that_stalls_is_cancelled_at_the_relay_fill_limit() {
        // Arrange: the publisher accepts the FETCH and then sends no object
        let workers = RunningSessionWorkers::start();
        let upstream = stalled_fetch_publisher(&workers).await;
        let subscriber = workers.register_session(SessionId::new(2)).await;
        let is_cancelled = || {
            let cancelled = upstream.fetch_cancelled_request_ids.lock().unwrap();
            !cancelled.is_empty()
        };

        // Act
        subscriber.send_event(MoqtSessionEvent::Fetch(Box::new(
            MockFetchHandler::default(),
        )));
        tokio::time::sleep(DEFAULT_FETCH_FILL_TIMEOUT - Duration::from_secs(1)).await;
        let cancelled_before_the_limit = is_cancelled();
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Assert: draft-18 §10.2.5, the relay waits its own duration without a FILL_TIMEOUT
        assert!(!cancelled_before_the_limit);
        assert!(is_cancelled());
    }

    async fn register_publisher_answering_subscribe(
        workers: &RunningSessionWorkers,
        session_id: SessionId,
        track_namespace: &str,
    ) -> RecordedControlMessages {
        let (session, recorded) =
            recorded_session_answering_subscribe(|| moqt::object::ContentExists::False);
        workers.repo.lock().await.add(NewSession {
            session_id,
            session,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        });
        workers.namespaces.state().publish(
            UpstreamRequestKey::new(session_id, 0),
            SessionPeer::Client,
            &ns(track_namespace),
        );
        recorded
    }

    fn subscribe(
        track_namespace: &str,
    ) -> (
        MoqtSessionEvent,
        Arc<std::sync::Mutex<Vec<moqt::TrackProperties>>>,
    ) {
        let handler = MockSubscribeHandler {
            track_namespace: ns(track_namespace),
            ..MockSubscribeHandler::default()
        };
        let oks = handler.subscribe_oks.clone();
        (MoqtSessionEvent::Subscribe(Box::new(handler)), oks)
    }

    #[tokio::test]
    async fn a_subscriber_that_takes_no_announcement_does_not_hold_a_relay_s_next_request() {
        // Arrange: the client's PUBLISH_NAMESPACE never finishes
        let workers = RunningSessionWorkers::start();
        let (session, subscriber) =
            recorded_session_holding_publish_namespace(Arc::new(tokio::sync::Semaphore::new(0)));
        workers.repo.lock().await.add(NewSession {
            session_id: SessionId::new(2),
            session,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        });
        assert!(workers.namespaces.state().subscribe(
            SessionId::new(2),
            &ns("other"),
            client_subscription(NamespaceInterest::Namespaces)
        ));
        register_publisher_answering_subscribe(&workers, SessionId::new(3), "ns").await;
        let relay = add_recorded_relay_session(&workers.repo, SessionId::new(10)).await;

        // Act
        relay.send_event(publish_namespace("other/a"));
        let (event, oks) = subscribe("ns");
        relay.send_event(event);

        // Assert
        wait_until(|| !oks.lock().unwrap().is_empty())
            .await
            .expect("the SUBSCRIBE after the announcement should be answered");
        assert_eq!(subscriber.publish_namespaces(), ["other/a"]);
    }

    #[tokio::test]
    async fn a_publisher_that_takes_no_unsubscribe_does_not_hold_a_relay_s_next_request() {
        // Arrange: the publisher's UNSUBSCRIBE never finishes
        let workers = RunningSessionWorkers::start();
        let stuck = register_publisher_answering_subscribe(&workers, SessionId::new(3), "ns").await;
        let _gate = stuck.hold_unsubscribes();
        register_publisher_answering_subscribe(&workers, SessionId::new(4), "other").await;
        let relay = add_recorded_relay_session(&workers.repo, SessionId::new(10)).await;
        let (event, first_oks) = subscribe("ns");
        relay.send_event(event);
        wait_until(|| !first_oks.lock().unwrap().is_empty())
            .await
            .expect("the first SUBSCRIBE should be answered");

        // Act
        relay.send_event(MoqtSessionEvent::Unsubscribe { request_id: 100 });
        let (event, oks) = subscribe("other");
        relay.send_event(event);

        // Assert
        wait_until(|| !oks.lock().unwrap().is_empty())
            .await
            .expect("the SUBSCRIBE after the UNSUBSCRIBE should be answered");
        assert_eq!(stuck.unsubscribed_request_ids().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_track_is_offered_after_the_namespace_announced_before_it() {
        // Arrange: the subscriber's PUBLISH_NAMESPACE waits to be written
        let workers = RunningSessionWorkers::start();
        let unwritten = Arc::new(tokio::sync::Semaphore::new(0));
        let (session, subscriber) = recorded_session_delaying_publish_namespace(unwritten.clone());
        workers.repo.lock().await.add(NewSession {
            session_id: SessionId::new(2),
            session,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        });
        assert!(workers.namespaces.state().subscribe(
            SessionId::new(2),
            &ns("ns"),
            client_subscription(NamespaceInterest::NamespacesAndTracks)
        ));
        let publisher = workers.register_session(SessionId::new(1)).await;

        // Act
        publisher.send_event(publish_namespace("ns/a"));
        publisher.send_event(MoqtSessionEvent::Publish(Box::new(
            MockPublishHandler::new("ns/a", "track", 0),
        )));

        // Assert
        let offered = || !subscriber.publishes().is_empty();
        assert!(wait_until(offered).await.is_err());
        unwritten.add_permits(1);
        wait_until(offered)
            .await
            .expect("the track should be offered once the namespace is announced");
        assert_eq!(subscriber.publish_namespaces(), ["ns/a"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_prefix_over_more_namespaces_than_a_session_queue_holds_is_announced_in_full() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let count = MAX_WAITING + 100;
        for index in 0..count {
            workers.namespaces.state().publish(
                UpstreamRequestKey::new(SessionId::new(1), index as u64),
                SessionPeer::Client,
                &ns(&format!("ns/{index}")),
            );
        }
        let subscriber = workers.register_session(SessionId::new(2)).await;

        // Act
        subscriber.send_event(MoqtSessionEvent::SubscribeNamespace(Box::new(
            MockSubscribeNamespaceHandler::new("ns"),
        )));
        let settled = wait_until(|| {
            !subscriber.closes().is_empty() || subscriber.publish_namespaces().len() == count
        })
        .await;

        // Assert
        assert!(subscriber.closes().is_empty(), "{:?}", subscriber.closes());
        settled.expect("every namespace should be announced");
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_namespace_subscriber_hears_of_every_namespace_before_their_tracks() {
        // Arrange: tracks of two namespaces are published before the subscriber joins
        let workers = RunningSessionWorkers::start();
        let publisher = workers.register_session(SessionId::new(1)).await;
        for track_namespace in ["ns/a", "ns/b"] {
            publisher.send_event(publish_namespace(track_namespace));
            publisher.send_event(publish(track_namespace, "track"));
        }
        wait_until(|| {
            let directory = &workers.local_pub_sub_directory;
            directory.published_tracks_under(&ns("ns")).len() == 2
        })
        .await
        .expect("both tracks should be published");
        let unwritten = Arc::new(tokio::sync::Semaphore::new(0));
        let (session, subscriber) = recorded_session_delaying_publish_namespace(unwritten.clone());
        workers.repo.lock().await.add(NewSession {
            session_id: SessionId::new(2),
            session,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        });

        // Act: only the first PUBLISH_NAMESPACE is written
        subscriber.send_event(MoqtSessionEvent::SubscribeNamespace(Box::new(
            MockSubscribeNamespaceHandler::new("ns"),
        )));
        unwritten.add_permits(1);

        // Assert: no track is offered before the second one is written
        let offered = || !subscriber.publishes().is_empty();
        assert!(wait_until(offered).await.is_err());
        unwritten.add_permits(1);
        wait_for_publishes(&subscriber, 2)
            .await
            .expect("both tracks should be offered once their namespaces are announced");
        assert_eq!(subscriber.publish_namespaces(), ["ns/a", "ns/b"]);
    }

    #[tokio::test]
    async fn a_departed_publishers_largest_object_is_forgotten_beside_a_namespace_publisher() {
        // Arrange: session 1 publishes the track, session 2 only its namespace
        let workers = RunningSessionWorkers::start();
        let publisher = workers.register_session(SessionId::new(1)).await;
        workers.register_publisher(SessionId::new(2), "ns").await;
        publisher.send_event(publish("ns", "track"));
        wait_until(|| {
            let directory = &workers.local_pub_sub_directory;
            directory.published_tracks_under(&ns("ns")).len() == 1
        })
        .await
        .expect("the track should be published");
        let cache = workers
            .cache_store
            .get_or_create(&TrackKey::new(ns("ns"), "track"));
        cache.note_largest(moqt::object::Location {
            group_id: 10,
            object_id: 0,
        });

        // Act
        publisher.send_event(MoqtSessionEvent::Disconnected());
        workers
            .session_leaves(SessionId::new(1))
            .await
            .expect("the publisher should leave");

        // Assert: the namespace's publisher may start the track over at lower Locations
        wait_until(|| cache.largest_known().is_none())
            .await
            .expect("the departed publisher's Largest Object should be forgotten");
    }

    #[tokio::test]
    async fn an_unanswered_forwarded_publish_does_not_hold_later_events_of_the_publisher() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        workers
            .register_namespace_subscriber(SessionId::new(2), "ns")
            .await;
        let publisher = workers.register_session(SessionId::new(1)).await;
        workers.wait_for_live_workers(2).await;
        publisher.send_event(MoqtSessionEvent::Publish(Box::new(
            MockPublishHandler::new("ns", "track", 0),
        )));

        // Act
        publisher.send_event(MoqtSessionEvent::Disconnected());

        // Assert
        workers.session_leaves(SessionId::new(1)).await.expect(
            "the event after the PUBLISH should be handled while the forwarded PUBLISH is unanswered",
        );
    }

    #[tokio::test]
    async fn an_unanswered_publish_namespace_does_not_hold_later_events_of_the_publisher() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        workers
            .register_namespace_subscriber(SessionId::new(2), "ns")
            .await;
        let publisher = workers.register_session(SessionId::new(1)).await;
        workers.wait_for_live_workers(2).await;
        publisher.send_event(publish_namespace("ns/a"));

        // Act
        publisher.send_event(MoqtSessionEvent::Disconnected());

        // Assert
        workers.session_leaves(SessionId::new(1)).await.expect(
            "the event after PUBLISH_NAMESPACE should be handled while the subscriber has not answered",
        );
    }

    #[tokio::test]
    async fn publish_namespace_reaches_every_namespace_subscriber_while_none_answers() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let first_subscriber = workers
            .register_namespace_subscriber(SessionId::new(2), "ns")
            .await;
        let second_subscriber = workers
            .register_namespace_subscriber(SessionId::new(3), "ns")
            .await;
        let publisher = workers.register_session(SessionId::new(1)).await;

        // Act
        publisher.send_event(publish_namespace("ns/a"));

        // Assert
        wait_for_publish_namespaces(&first_subscriber, &["ns/a"])
            .await
            .expect("the first subscriber should receive PUBLISH_NAMESPACE");
        wait_for_publish_namespaces(&second_subscriber, &["ns/a"])
            .await
            .expect("the second subscriber should receive PUBLISH_NAMESPACE");
    }

    #[tokio::test]
    async fn publish_namespace_is_echoed_to_its_publisher_subscribed_to_the_prefix() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let publisher = workers
            .register_namespace_subscriber(SessionId::new(1), "anon")
            .await;

        // Act
        publisher.send_event(publish_namespace("anon/x/y"));

        // Assert: draft-14 §6.1 includes echoing PUBLISH_NAMESPACE back to the endpoint that sent it
        wait_for_publish_namespaces(&publisher, &["anon/x/y"])
            .await
            .expect("the publisher should receive its own PUBLISH_NAMESPACE");
    }
}
