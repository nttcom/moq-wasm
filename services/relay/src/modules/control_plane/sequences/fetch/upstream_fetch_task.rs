use moqt::RequestErrorCode;
use tokio::task::JoinHandle;
use tracing::Instrument;

use super::{CacheTarget, CachedFetch, Fetch, FetchError, FetchTarget, NoUpstreamFetch};
use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{record_upstream_relay, session_peer},
    },
    data_plane::{
        egress::fetch_delivery::{EgressFetchRequest, FetchWait},
        ingress::fetch_ingest::{FetchIngest, FetchIngestStart, FillBudget},
    },
    domain::session_id::SessionId,
    session::{
        handler::fetch::FetchHandler, running_fetches::RunningFetch, session_event::SessionEvent,
    },
};

pub(super) struct UpstreamFetchStart {
    pub(super) session_id: SessionId,
    pub(super) handler: Box<dyn FetchHandler>,
    pub(super) target: FetchTarget,
    pub(super) fallback: Option<CacheTarget>,
    pub(super) ctx: RelayContext,
    pub(super) fill_budget: FillBudget,
    pub(super) running_fetch: RunningFetch,
}

pub(super) struct UpstreamFetchTask {
    _join_handle: JoinHandle<()>,
}

impl UpstreamFetchTask {
    pub(super) fn run(start: UpstreamFetchStart) -> Self {
        let join_handle = tokio::spawn(Self::forward(start).instrument(tracing::Span::current()));
        Self {
            _join_handle: join_handle,
        }
    }

    async fn forward(start: UpstreamFetchStart) {
        let cancellation = start.running_fetch.cancellation();
        let requester = session_peer(start.session_id, &start.ctx.forwarder).await;
        let prepared = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                tracing::debug!(
                    request_id = start.handler.request_id(),
                    "FETCH cancelled while awaiting the upstream FETCH_OK"
                );
                return;
            }
            prepared = Fetch::create_upstream_fetch(
                &start.ctx,
                requester,
                &start.target,
            ) => match prepared {
                Ok(prepared) => prepared,
                Err(NoUpstreamFetch::MalformedTrack {
                    publisher_session_id,
                    failure,
                }) => {
                    tracing::warn!(
                        publisher_session_id,
                        track_namespace = %start.target.track_key.track_namespace,
                        track_name = %start.target.track_key.track_name,
                        "upstream FETCH refused the track as malformed; latching it"
                    );
                    // draft-18 §2.4.2: the latch ends every downstream
                    // subscription and FETCH of the track with MALFORMED_TRACK.
                    start
                        .ctx
                        .cache_store
                        .get_or_create(&start.target.track_key)
                        .mark_malformed();
                    start.ctx.directory.note_publisher_appeared(
                        &start.target.track_key.track_namespace,
                        Some(&start.target.track_key.track_name),
                    );
                    // The publisher's own worker, so that UNSUBSCRIBE follows
                    // the PUBLISH_OK of a PUBLISH it still handles.
                    start.ctx.forwarder.repository.lock().await.send_event(
                        publisher_session_id,
                        SessionEvent::MalformedTrackDetected(start.target.track_key),
                    );
                    let _ = start.handler.error(failure.code(), failure.reason()).await;
                    return;
                }
                Err(NoUpstreamFetch::Refused {
                    failure,
                    nothing_to_give,
                    cut_short,
                }) => {
                    match start.fallback {
                        Some(source) if nothing_to_give => {
                            let cached = CachedFetch {
                                session_id: start.session_id,
                                track_key: start.target.track_key,
                                start_location: start.target.start_location,
                                source,
                                fill_budget: start.fill_budget,
                                running_fetch: start.running_fetch,
                            };
                            cached.serve(&start.ctx, start.handler.as_ref()).await;
                        }
                        _ if cut_short => {
                            let _ = start
                                .handler
                                .error(
                                    RequestErrorCode::InternalError,
                                    "No publisher has the whole range".to_string(),
                                )
                                .await;
                        }
                        _ => {
                            let (code, reason) = failure.map_or_else(
                                || {
                                    (
                                        RequestErrorCode::TrackDoesNotExist,
                                        FetchError::TrackNotFound.reason().to_string(),
                                    )
                                },
                                |failure| (failure.code(), failure.reason()),
                            );
                            let _ = start.handler.error(code, reason).await;
                        }
                    }
                    return;
                }
            },
        };

        record_upstream_relay(
            &start.ctx.forwarder,
            prepared.upstream_publisher_session_id,
            prepared.handle.request_id,
        )
        .await;
        if cancellation.is_cancelled() {
            FetchIngest::cancel_upstream_fetch(
                start.ctx.forwarder.repository,
                prepared.upstream_publisher_session_id,
                &prepared.handle,
            )
            .await;
            return;
        }
        if let Err(e) = start
            .handler
            .ok(
                prepared.handle.end_of_track,
                prepared.handle.end_location,
                prepared.handle.track_properties.clone(),
            )
            .await
        {
            tracing::error!(error = ?e, "Failed to send FETCH_OK to downstream");
            FetchIngest::cancel_upstream_fetch(
                start.ctx.forwarder.repository,
                prepared.upstream_publisher_session_id,
                &prepared.handle,
            )
            .await;
            return;
        }

        let egress_start = EgressFetchRequest {
            subscriber_session_id: start.session_id,
            request_id: start.handler.request_id(),
            cache: start.ctx.cache_store.get_or_create(&start.target.track_key),
            start_location: start.target.start_location,
            end_location: prepared.handle.end_location,
            group_order: start.handler.group_order(),
            wait: FetchWait::Unlimited,
        };
        let _fetch_ingest = FetchIngest::run(
            start.ctx.forwarder.repository.clone(),
            FetchIngestStart {
                track_key: start.target.track_key,
                upstream_publisher_session_id: prepared.upstream_publisher_session_id,
                fetch_handle: prepared.handle,
                egress_start,
                fill_budget: start.fill_budget,
                running_fetch: start.running_fetch.clone(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::*;
    use crate::modules::test_support::ns;
    use crate::{
        config::DEFAULT_FETCH_FILL_TIMEOUT,
        modules::{
            auth::verified_token::VerifiedToken,
            data_plane::cache::store::TrackCacheStore,
            directory::InMemoryLocalPubSubDirectory,
            domain::{session_peer::SessionPeer, track_key::TrackKey},
            namespace_registry::NamespaceRegistry,
            session::{running_fetches::RunningFetches, session_repository::SessionRepository},
            test_support::{
                mock_session::{
                    FetchAnswer, MockFetchHandler, mock_session_answering_fetch,
                    recorded_session_answering_fetch, session_repository_with_sessions,
                    session_repository_with_sessions_and_mailboxes,
                },
                relay_harness::fixtures::location,
            },
        },
    };

    async fn forward_fetch(
        namespaces: Arc<NamespaceRegistry>,
        repository: Arc<tokio::sync::Mutex<SessionRepository>>,
        handler: MockFetchHandler,
        cache_store: Arc<TrackCacheStore>,
        directory: Arc<InMemoryLocalPubSubDirectory>,
    ) {
        let task = UpstreamFetchTask::run(UpstreamFetchStart {
            session_id: 2,
            handler: Box::new(handler),
            target: FetchTarget {
                track_key: TrackKey::new(ns("ns"), "track"),
                start_location: location(0, 0),
                end_location: location(1, 0),
                reported_largest: Default::default(),
            },
            fallback: None,
            ctx: RelayContext {
                namespaces,
                cache_store,
                directory,
                ..RelayContext::for_test(repository)
            },
            fill_budget: FillBudget::new(None, DEFAULT_FETCH_FILL_TIMEOUT),
            running_fetch: Arc::new(RunningFetches::default()).register(0),
        });
        tokio::time::timeout(Duration::from_secs(1), task._join_handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn an_upstream_fetch_refused_as_malformed_latches_the_track_and_answers_malformed_track()
    {
        // Arrange: the newest publisher refuses the FETCH as malformed; an
        // older one would answer it
        const MALFORMED_PUBLISHER: SessionId = 5;
        const ANSWERING_PUBLISHER: SessionId = 3;
        let namespaces = Arc::new(NamespaceRegistry::default());
        for publisher_session_id in [ANSWERING_PUBLISHER, MALFORMED_PUBLISHER] {
            namespaces
                .state()
                .publish(publisher_session_id, SessionPeer::Client, 0, &ns("ns"));
        }
        let (repository, mut mailbox_receivers) = session_repository_with_sessions_and_mailboxes(
            vec![
                (
                    MALFORMED_PUBLISHER,
                    mock_session_answering_fetch(FetchAnswer::Refuse(
                        RequestErrorCode::MalformedTrack,
                    )),
                ),
                (
                    ANSWERING_PUBLISHER,
                    mock_session_answering_fetch(FetchAnswer::FetchOk),
                ),
            ],
            VerifiedToken::full_access(),
        );
        let handler = MockFetchHandler::default();
        let answered_errors = handler.errors.clone();
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache_store = Arc::new(TrackCacheStore::new());
        let directory = Arc::new(InMemoryLocalPubSubDirectory::new());
        let held_subscribe =
            directory.register_rendezvous_waiter(9, 0, track_key.clone(), SessionPeer::Client);

        // Act
        forward_fetch(
            namespaces,
            repository,
            handler,
            cache_store.clone(),
            directory.clone(),
        )
        .await;

        // Assert: draft-18 §2.4.2, §12.7; a held SUBSCRIBE of the track wakes,
        // and the publisher's worker ends the upstream subscriptions
        assert_eq!(
            *answered_errors.lock().unwrap(),
            vec![RequestErrorCode::MalformedTrack]
        );
        assert!(
            cache_store
                .get(&track_key)
                .is_some_and(|cache| cache.is_malformed())
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), held_subscribe.wake().notified())
                .await
                .is_ok()
        );
        assert!(matches!(
            mailbox_receivers[0].try_recv(),
            Ok(SessionEvent::MalformedTrackDetected(reported)) if reported == track_key
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_while_awaiting_the_upstream_fetch_ok_stops_without_an_answer() {
        // Arrange: the publisher never answers the upstream FETCH
        const PUBLISHER: SessionId = 5;
        let namespaces = Arc::new(NamespaceRegistry::default());
        namespaces
            .state()
            .publish(PUBLISHER, SessionPeer::Client, 0, &ns("ns"));
        let (publisher, upstream) = recorded_session_answering_fetch(FetchAnswer::Never);
        let repository = session_repository_with_sessions(
            vec![(PUBLISHER, publisher)],
            VerifiedToken::full_access(),
        )
        .await;
        let handler = MockFetchHandler::default();
        let oks = handler.oks.clone();
        let errors = handler.errors.clone();
        let running_fetches = Arc::new(RunningFetches::default());
        let task = UpstreamFetchTask::run(UpstreamFetchStart {
            session_id: 2,
            handler: Box::new(handler),
            target: FetchTarget {
                track_key: TrackKey::new(ns("ns"), "track"),
                start_location: location(0, 0),
                end_location: location(1, 0),
                reported_largest: Default::default(),
            },
            fallback: None,
            ctx: RelayContext {
                namespaces,
                cache_store: Arc::new(TrackCacheStore::new()),
                ..RelayContext::for_test(repository)
            },
            fill_budget: FillBudget::new(None, DEFAULT_FETCH_FILL_TIMEOUT),
            running_fetch: running_fetches.register(0),
        });
        while upstream.fetch_fill_timeouts().is_empty() {
            tokio::task::yield_now().await;
        }

        // Act
        assert!(running_fetches.cancel(0));
        tokio::time::timeout(Duration::from_secs(1), task._join_handle)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert!(oks.lock().unwrap().is_empty());
        assert!(errors.lock().unwrap().is_empty());
        assert!(
            !running_fetches.cancel(0),
            "the finished FETCH should no longer be registered"
        );
    }

    #[tokio::test]
    async fn a_cancel_right_after_the_upstream_fetch_ok_cancels_the_upstream_fetch() {
        // Arrange: the publisher's FETCH_OK arrives while another task holds
        // the session repository
        const PUBLISHER: SessionId = 5;
        let namespaces = Arc::new(NamespaceRegistry::default());
        namespaces
            .state()
            .publish(PUBLISHER, SessionPeer::Client, 0, &ns("ns"));
        let fetch_ok = Arc::new(tokio::sync::Notify::new());
        let (publisher, upstream) =
            recorded_session_answering_fetch(FetchAnswer::FetchOkAfter(fetch_ok.clone()));
        let repository = session_repository_with_sessions(
            vec![(PUBLISHER, publisher)],
            VerifiedToken::full_access(),
        )
        .await;
        let handler = MockFetchHandler::default();
        let oks = handler.oks.clone();
        let running_fetches = Arc::new(RunningFetches::default());
        let task = UpstreamFetchTask::run(UpstreamFetchStart {
            session_id: 2,
            handler: Box::new(handler),
            target: FetchTarget {
                track_key: TrackKey::new(ns("ns"), "track"),
                start_location: location(0, 0),
                end_location: location(1, 0),
                reported_largest: Default::default(),
            },
            fallback: None,
            ctx: RelayContext {
                namespaces,
                cache_store: Arc::new(TrackCacheStore::new()),
                ..RelayContext::for_test(repository.clone())
            },
            fill_budget: FillBudget::new(None, DEFAULT_FETCH_FILL_TIMEOUT),
            running_fetch: running_fetches.register(0),
        });
        while upstream.fetch_fill_timeouts().is_empty() {
            tokio::task::yield_now().await;
        }

        // Act
        let other_task = repository.lock().await;
        fetch_ok.notify_one();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(running_fetches.cancel(0));
        drop(other_task);
        tokio::time::timeout(Duration::from_secs(1), task._join_handle)
            .await
            .unwrap()
            .unwrap();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }

        // Assert
        assert!(oks.lock().unwrap().is_empty());
        assert_eq!(
            *upstream.fetch_cancelled_request_ids.lock().unwrap(),
            vec![0]
        );
    }

    #[tokio::test]
    async fn an_upstream_fetch_is_cancelled_when_its_fetch_ok_cannot_be_sent_downstream() {
        // Arrange: the fetcher's draft cannot carry the track's properties
        const PUBLISHER: SessionId = 5;
        let namespaces = Arc::new(NamespaceRegistry::default());
        namespaces
            .state()
            .publish(PUBLISHER, SessionPeer::Client, 0, &ns("ns"));
        let (publisher, upstream) = recorded_session_answering_fetch(FetchAnswer::FetchOk);
        let repository = session_repository_with_sessions(
            vec![(PUBLISHER, publisher)],
            VerifiedToken::full_access(),
        )
        .await;
        let handler = MockFetchHandler {
            understands_track_properties: false,
            ..MockFetchHandler::default()
        };

        // Act
        forward_fetch(
            namespaces,
            repository,
            handler,
            Arc::new(TrackCacheStore::new()),
            Arc::new(InMemoryLocalPubSubDirectory::new()),
        )
        .await;

        // Assert: draft-14 §9.19; the publisher stops sending a response nobody reads
        assert_eq!(
            *upstream.fetch_cancelled_request_ids.lock().unwrap(),
            vec![0]
        );
    }
}
