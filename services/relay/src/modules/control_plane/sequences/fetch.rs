mod upstream_fetch_task;

use moqt::RequestErrorCode;
use upstream_fetch_task::{UpstreamFetchStart, UpstreamFetchTask};

use std::sync::Arc;

use moqt::fetch::{
    FetchParams, JoinPoint, JoinedSubscription, JoiningFetchError, JoiningFetchRefusal,
    JoiningStart, resolve_joining_fetch,
};

use crate::modules::{
    control_plane::{
        control_message_forwarder::ControlMessageForwarder, relay_context::RelayContext,
        sequences::malformed_track::refused_as_malformed,
    },
    data_plane::{
        cache::{
            store::TrackCacheStore,
            track_cache::{FetchRangeResolution, ReportedLargest, TrackCache},
        },
        egress::fetch_delivery::EgressFetchRequest,
        ingress::fetch_ingest::FillBudget,
    },
    directory::InMemoryLocalPubSubDirectory,
    domain::{session_id::SessionId, session_peer::SessionPeer, track_key::TrackKey},
    session::{handler::fetch::FetchHandler, running_fetches::RunningFetches},
};

pub(crate) struct Fetch;

struct CacheTarget {
    cache: Arc<TrackCache>,
    end_location: moqt::object::Location,
}

struct FetchTarget {
    track_key: TrackKey,
    start_location: moqt::object::Location,
    end_location: moqt::object::Location,
    reported_largest: ReportedLargest,
}

struct PreparedUpstreamFetch {
    handle: moqt::fetch::FetchHandle,
    upstream_publisher_session_id: SessionId,
}

#[derive(Debug)]
enum NoUpstreamFetch {
    Refused,
    /// draft-18 §2.4.2: the track is malformed whoever else publishes it, so
    /// no other publisher is tried. The FETCH is not answered yet.
    MalformedTrack {
        publisher_session_id: SessionId,
        failure: moqt::RequestFailure,
    },
}

#[derive(Debug)]
enum FetchError {
    TrackNotFound,
    Joining(JoiningFetchError),
    JoinedNotForwarding,
    JoiningRefused,
    InvalidRange,
    NoObjects,
    MalformedTrack,
}

impl FetchError {
    fn code(&self) -> Option<RequestErrorCode> {
        match self {
            Self::TrackNotFound => Some(RequestErrorCode::TrackDoesNotExist),
            Self::Joining(error) => error.request_error_code(),
            Self::JoinedNotForwarding => Some(RequestErrorCode::InvalidRange),
            Self::JoiningRefused => Some(RequestErrorCode::InternalError),
            Self::InvalidRange => Some(RequestErrorCode::InvalidRange),
            Self::NoObjects => Some(RequestErrorCode::NoObjects),
            Self::MalformedTrack => Some(RequestErrorCode::MalformedTrack),
        }
    }

    fn reason(&self) -> &'static str {
        match self {
            Self::TrackNotFound => "Track not found",
            Self::Joining(JoiningFetchError::UnknownSubscription) => "Unknown joining request id",
            Self::Joining(JoiningFetchError::NotLargestObject) => {
                "Joining FETCH of a subscription without the Largest Object filter"
            }
            Self::Joining(JoiningFetchError::NothingPublished) => "No objects published",
            Self::Joining(_) => "Invalid fetch range",
            Self::JoinedNotForwarding => "Joining FETCH of a subscription with Forward State 0",
            Self::JoiningRefused => "Joining FETCH refused",
            Self::InvalidRange => "Invalid fetch range",
            Self::NoObjects => "No objects in fetch range",
            Self::MalformedTrack => "Malformed track",
        }
    }
}

impl From<JoiningFetchRefusal> for FetchError {
    fn from(refusal: JoiningFetchRefusal) -> Self {
        match refusal {
            JoiningFetchRefusal::NotLargestObjectFilter => {
                Self::Joining(JoiningFetchError::NotLargestObject)
            }
            JoiningFetchRefusal::NotForwarding => Self::JoinedNotForwarding,
            _ => Self::JoiningRefused,
        }
    }
}

impl Fetch {
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        handler: Box<dyn FetchHandler>,
        running_fetches: &Arc<RunningFetches>,
    ) {
        let RelayContext {
            directory: table,
            cache_store,
            forwarder,
            ..
        } = ctx;
        let request_id = handler.request_id();
        let fill_budget = FillBudget::new(handler.fill_timeout(), ctx.fetch_fill_timeout);

        let (target, source) = match self.resolve_target_and_source(
            session_id,
            handler.as_ref(),
            table,
            cache_store,
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                let reason = err.reason().to_string();
                match err.code() {
                    Some(code) => {
                        let _ = handler.error(code, reason).await;
                    }
                    None => {
                        forwarder
                            .repository
                            .lock()
                            .await
                            .close_with_protocol_violation(session_id, &reason);
                    }
                }
                return;
            }
        };
        let source = match source {
            None if fill_budget.forbids_waiting() => Self::serve_at_hand(&target, cache_store),
            source => source,
        };

        match source {
            Some(CacheTarget {
                cache,
                end_location,
            }) => {
                let track_properties = table.track_state(&target.track_key).map_or_else(
                    || cache.track_properties(),
                    |upstream_track| upstream_track.track_properties(),
                );
                if !handler.understands(&track_properties) {
                    let _ = handler
                        .error(
                            RequestErrorCode::UnsupportedExtension,
                            "mandatory track property not understood".to_string(),
                        )
                        .await;
                    return;
                }
                if let Err(e) = handler.ok(false, end_location, track_properties).await {
                    tracing::error!(error = ?e, "Failed to send FETCH_OK");
                    return;
                }

                let fetch_request = EgressFetchRequest {
                    subscriber_session_id: session_id,
                    request_id,
                    cache,
                    start_location: target.start_location,
                    end_location,
                    group_order: handler.group_order(),
                    wait: fill_budget.delivery_wait(handler.marks_unknown_ranges()),
                };
                let running_fetch = running_fetches.register(request_id);
                super::start_fetch_delivery(forwarder, fetch_request, running_fetch).await;
            }
            None => {
                // Joining Fetches forward as Standalone: the target is already
                // resolved to the absolute range whose end is the equivalent
                // Standalone Fetch encoding (§9.16.2.1, largest + 1).
                let running_fetch = running_fetches.register(request_id);
                let _upstream_fetch = UpstreamFetchTask::run(UpstreamFetchStart {
                    session_id,
                    handler,
                    target,
                    ctx: ctx.clone(),
                    fill_budget,
                    running_fetch,
                });
            }
        }
    }

    /// draft-14 §8.4 lets the relay send an upstream FETCH to any matching
    /// publisher.
    async fn create_upstream_fetch(
        ctx: &RelayContext,
        requester: SessionPeer,
        handler: &dyn FetchHandler,
        target: &FetchTarget,
    ) -> Result<PreparedUpstreamFetch, NoUpstreamFetch> {
        let RelayContext {
            directory: table,
            forwarder,
            upstream_publisher_resolver,
            ..
        } = ctx;
        let mut tried = Vec::new();
        let mut last_error = None;
        for publisher_session_id in Self::subscribed_publishers(table, requester, target) {
            tried.push(publisher_session_id);
            match Self::fetch_from(forwarder, publisher_session_id, target).await {
                Ok(prepared) => return Ok(prepared),
                Err(failure) if refused_as_malformed(&failure) => {
                    return Err(NoUpstreamFetch::MalformedTrack {
                        publisher_session_id,
                        failure,
                    });
                }
                Err(failure) => last_error = Some(failure),
            }
        }
        for resolved in upstream_publisher_resolver
            .resolve(table, &ctx.namespaces, &target.track_key, requester)
            .await
        {
            let Some(publisher_session_id) = upstream_publisher_resolver
                .session_of(&resolved.publisher)
                .await
            else {
                continue;
            };
            if tried.contains(&publisher_session_id) {
                continue;
            }
            tried.push(publisher_session_id);
            match Self::fetch_from(forwarder, publisher_session_id, target).await {
                Ok(prepared) => return Ok(prepared),
                Err(failure) if refused_as_malformed(&failure) => {
                    return Err(NoUpstreamFetch::MalformedTrack {
                        publisher_session_id,
                        failure,
                    });
                }
                Err(failure) => last_error = Some(failure),
            }
        }

        let (error_code, reason) = match last_error {
            Some(failure) => (failure.code(), failure.reason()),
            None => {
                tracing::warn!(
                    track_namespace = %target.track_key.track_namespace,
                    track_name = %target.track_key.track_name,
                    "No upstream publisher found for fetch"
                );
                (
                    RequestErrorCode::TrackDoesNotExist,
                    FetchError::TrackNotFound.reason().to_string(),
                )
            }
        };
        let _ = handler.error(error_code, reason).await;
        Err(NoUpstreamFetch::Refused)
    }

    fn subscribed_publishers(
        table: &InMemoryLocalPubSubDirectory,
        requester: SessionPeer,
        target: &FetchTarget,
    ) -> Vec<SessionId> {
        table
            .track_state(&target.track_key)
            .map(|track| {
                track
                    .producers
                    .into_iter()
                    .rev()
                    .filter(|(_, producer)| {
                        requester == SessionPeer::Client || producer.peer == SessionPeer::Client
                    })
                    .map(|(publisher_session_id, _)| publisher_session_id)
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn fetch_from(
        forwarder: &ControlMessageForwarder,
        publisher_session_id: SessionId,
        target: &FetchTarget,
    ) -> Result<PreparedUpstreamFetch, moqt::RequestFailure> {
        let fetched = forwarder
            .fetch(
                publisher_session_id,
                target.track_key.track_namespace.clone(),
                target.track_key.track_name.clone(),
                target.start_location,
                target.end_location,
                moqt::fetch::FetchOption {
                    group_order: moqt::object::GroupOrder::Ascending,
                    ..moqt::fetch::FetchOption::default()
                },
            )
            .await;
        match fetched {
            Ok(handle) => {
                tracing::info!(
                    publisher_session_id,
                    track_namespace = %target.track_key.track_namespace,
                    track_name = %target.track_key.track_name,
                    upstream_request_id = handle.request_id,
                    "Upstream FETCH_OK received; starting cache fill"
                );
                Ok(PreparedUpstreamFetch {
                    handle,
                    upstream_publisher_session_id: publisher_session_id,
                })
            }
            Err(failure) => {
                tracing::warn!(
                    error = %failure,
                    publisher_session_id = publisher_session_id,
                    track_namespace = %target.track_key.track_namespace,
                    track_name = %target.track_key.track_name,
                    "Upstream FETCH failed"
                );
                Err(failure)
            }
        }
    }

    fn resolve_target_and_source(
        &self,
        session_id: SessionId,
        handler: &dyn FetchHandler,
        table: &InMemoryLocalPubSubDirectory,
        cache_store: &TrackCacheStore,
    ) -> Result<(FetchTarget, Option<CacheTarget>), FetchError> {
        let target = self.resolve_fetch_target(session_id, handler, table)?;
        if super::subscribe::is_latched_malformed(cache_store, &target.track_key) {
            return Err(FetchError::MalformedTrack);
        }
        let source = self.resolve_fetch_source(&target, cache_store)?;
        Ok((target, source))
    }

    fn resolve_fetch_target(
        &self,
        session_id: SessionId,
        handler: &dyn FetchHandler,
        table: &InMemoryLocalPubSubDirectory,
    ) -> Result<FetchTarget, FetchError> {
        match handler.fetch_params() {
            FetchParams::Standalone {
                track_namespace,
                track_name,
                start_location,
                end_location,
            } => {
                let track_key = TrackKey::new(track_namespace, track_name);
                let reported_largest = Self::reported_largest(table, &track_key, None);
                Ok(FetchTarget {
                    track_key,
                    start_location,
                    end_location,
                    reported_largest,
                })
            }
            FetchParams::RelativeJoining {
                joining_request_id,
                joining_start,
            } => self.resolve_joining_target(
                session_id,
                joining_request_id,
                JoiningStart::Relative(joining_start),
                handler,
                table,
            ),
            FetchParams::AbsoluteJoining {
                joining_request_id,
                joining_start,
            } => self.resolve_joining_target(
                session_id,
                joining_request_id,
                JoiningStart::Absolute(joining_start),
                handler,
                table,
            ),
        }
    }

    fn reported_largest(
        table: &InMemoryLocalPubSubDirectory,
        track_key: &TrackKey,
        to_joined: Option<moqt::object::Location>,
    ) -> ReportedLargest {
        ReportedLargest {
            by_publishers: table
                .track_state(track_key)
                .and_then(|track| track.largest_location()),
            to_joined,
        }
    }

    fn resolve_fetch_source(
        &self,
        target: &FetchTarget,
        cache_store: &TrackCacheStore,
    ) -> Result<Option<CacheTarget>, FetchError> {
        let start_location = target.start_location;
        let end_location = target.end_location;
        let Some(cache) = cache_store.get(&target.track_key) else {
            tracing::debug!(
                track_namespace = %target.track_key.track_namespace,
                track_name = %target.track_key.track_name,
                "No cached track for fetch"
            );
            return Ok(None);
        };
        let source = match cache.resolve_fetch_range(
            start_location,
            end_location,
            target.reported_largest,
        ) {
            FetchRangeResolution::Serve { end_location } => Some(CacheTarget {
                cache,
                end_location,
            }),
            FetchRangeResolution::InvalidRange => return Err(FetchError::InvalidRange),
            FetchRangeResolution::NoObjects => return Err(FetchError::NoObjects),
            FetchRangeResolution::NotCovered => {
                tracing::debug!(
                    track_namespace = %target.track_key.track_namespace,
                    track_name = %target.track_key.track_name,
                    start_group_id = start_location.group_id,
                    start_object_id = start_location.object_id,
                    end_group_id = end_location.group_id,
                    end_object_id = end_location.object_id,
                    "Cached track cannot serve full fetch range locally"
                );
                None
            }
        };
        Ok(source)
    }

    /// A FETCH with FILL_TIMEOUT 0 whose range the cache does not cover is
    /// served with the cached objects and the rest reported as unknown
    /// (draft-18 §10.2.5 MUST NOT wait). Only a cache holding an object at
    /// or after the start knows the FETCH_OK End Location; otherwise the
    /// upstream FETCH_OK gives it and no object is waited for.
    fn serve_at_hand(target: &FetchTarget, cache_store: &TrackCacheStore) -> Option<CacheTarget> {
        let cache = cache_store.get(&target.track_key)?;
        let end_location = cache.known_end_location(
            target.start_location,
            target.end_location,
            target.reported_largest,
        )?;
        Some(CacheTarget {
            cache,
            end_location,
        })
    }

    /// Checks a Joining FETCH in the order the drafts state: the joined
    /// subscription must exist (draft-14 §9.16.2, draft-18 §10.12.2), the
    /// session's draft must permit joining it, and the track must have
    /// objects (INVALID_RANGE).
    fn resolve_joining_target(
        &self,
        session_id: SessionId,
        joining_request_id: u64,
        joining_start: JoiningStart,
        handler: &dyn FetchHandler,
        table: &InMemoryLocalPubSubDirectory,
    ) -> Result<FetchTarget, FetchError> {
        let rejected = |error: JoiningFetchError| {
            if error == JoiningFetchError::NothingPublished {
                tracing::debug!(
                    session_id,
                    subscription_request_id = joining_request_id,
                    %error,
                    "Joining fetch rejected"
                );
            } else {
                tracing::warn!(
                    session_id,
                    subscription_request_id = joining_request_id,
                    %error,
                    "Joining fetch rejected"
                );
            }
            FetchError::Joining(error)
        };
        // draft-18 §10.12.2 has pending REQUEST_UPDATEs of the subscription
        // applied first: the session worker handles a session's events in
        // order, so every update received before this FETCH already is.
        let joinable = table
            .joinable_subscription(session_id, joining_request_id)
            .ok_or_else(|| rejected(JoiningFetchError::UnknownSubscription))?;
        let downstream_sub = joinable.subscription;
        handler.check_joining(JoinedSubscription {
            filter_type: downstream_sub.filter_type,
            forward: joinable.forward,
        })?;
        let (start_location, end_location) = resolve_joining_fetch(
            joining_start,
            JoinPoint::Largest(downstream_sub.joining_location),
        )
        .map_err(rejected)?;

        if !joinable.ended && table.track_state(&downstream_sub.track_key).is_none() {
            tracing::warn!("Joined subscription has no active upstream subscription");
            return Err(FetchError::TrackNotFound);
        }

        let reported_largest = Self::reported_largest(
            table,
            &downstream_sub.track_key,
            downstream_sub.joining_location,
        );
        Ok(FetchTarget {
            track_key: downstream_sub.track_key,
            start_location,
            end_location,
            reported_largest,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::modules::auth::test_support::RunningRelay;
    use crate::modules::cascading::route_registry::NoopRelayRouteRegistry;
    use crate::modules::control_plane::sequences::{
        downstream_publish::{DownstreamPublish, PublishOffer},
        malformed_track::MalformedTrackCleanup,
    };
    use crate::modules::data_plane::cache::track_cache::OpenSubgroupGuard;
    use crate::modules::directory::track::{DownstreamSubscription, ProducerState};
    use crate::modules::namespace_registry::NamespaceRegistry;
    use crate::modules::test_support::directory_fixtures::delivery_control;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::{
            test_support::{
                app_token, connect_client, connect_draft14_client, connect_draft18_client,
                spawn_draft18_relay, spawn_relay_and_connect_client, spawn_relay_offering,
            },
            verified_token::VerifiedToken,
        },
        directory::track::SubscriptionInitiator,
        domain::{
            runner_signals::DownstreamRunnerSignals, session_peer::SessionPeer,
            track_key::TrackName,
        },
        test_support::{
            directory_fixtures::{
                NAMESPACE_SUBSCRIBER_SESSION, PUBLISHER_SESSION, active_upstream,
                downstream_publish_context, producer, producer_with, register_downstream,
                table_with_upstream, track_key, upstream_carrying,
            },
            mock_session::{
                FetchAnswer, MockFetchHandler, MockUpstreamSession, PUBLISH_REQUEST_ID,
                RecordedControlMessages, mock_session_answering_fetch,
                recorded_session_answering_fetch, session_repository_with_sessions, wait_until,
            },
            relay_clients::{
                NAMESPACE, TRACK, TrackPublisher, fetch_current_group, next_event,
                publish_namespace, subscribe_track,
            },
            relay_harness::fixtures::{
                cached_object::{insert_aborted_group, insert_closed_group, open_group},
                location,
                subscription::{unknown_track_properties, upstream_subscription_with},
            },
            running_session_workers::RunningSessionWorkers,
            scripted_session::Sent,
            settle, within,
        },
    };
    use moqt::{
        publish::{GroupBoundary, OutgoingObject},
        subscribe::{FilterType, SubscribeOption},
    };

    const CATALOG: &[u8] = b"catalog";

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_of_an_ended_subscription_before_publish_done_is_not_unknown() {
        // Arrange: a subscriber is served by a publisher's PUBLISH
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(1).await;
        let subscriber = workers.connect(2).await;
        let track = TrackKey::new(ns("app/room"), "video");
        publisher.publish(&track);
        settle().await;
        let subscribe = subscriber.subscribe(&track);
        settle().await;

        // Act: the publisher leaves as the subscriber sends a Joining FETCH
        publisher.disconnect();
        let fetch = subscriber.joining_fetch(subscribe);
        settle().await;

        // Assert: before PUBLISH_DONE the subscription is still Established
        let sent = subscriber.sent();
        let done = sent
            .iter()
            .position(|sent| {
                *sent
                    == Sent::PublishDone {
                        request_id: subscribe,
                    }
            })
            .expect("the subscription ends");
        let refused_as_unknown = sent.iter().position(|sent| {
            *sent
                == Sent::FetchError {
                    request_id: fetch,
                    code: RequestErrorCode::InvalidJoiningRequestId,
                }
        });
        assert!(
            refused_as_unknown.is_none_or(|refused| refused > done),
            "{sent:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_after_publish_done_is_still_unknown() {
        // Arrange: a subscriber is served by a publisher that then leaves
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(1).await;
        let subscriber = workers.connect(2).await;
        let track = TrackKey::new(ns("app/room"), "video");
        publisher.publish(&track);
        settle().await;
        let subscribe = subscriber.subscribe(&track);
        settle().await;
        publisher.disconnect();
        settle().await;
        assert!(subscriber.sent().contains(&Sent::PublishDone {
            request_id: subscribe
        }));

        // Act
        let fetch = subscriber.joining_fetch(subscribe);
        settle().await;

        // Assert: once PUBLISH_DONE was sent the subscription is gone
        assert!(
            subscriber.sent().contains(&Sent::FetchError {
                request_id: fetch,
                code: RequestErrorCode::InvalidJoiningRequestId,
            }),
            "{:?}",
            subscriber.sent()
        );
    }

    fn table_with_ended_client_subscription(
        joining_location: Option<moqt::object::Location>,
    ) -> (Arc<InMemoryLocalPubSubDirectory>, DownstreamRunnerSignals) {
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key(), joining_location),
            delivery_control(true),
        )
        .unwrap();
        table.remove_session(PUBLISHER_SESSION);
        assert!(table.get_downstream_subscription(2, 100).is_none());
        (table, signals)
    }

    async fn handle_joining_fetch(
        table: Arc<InMemoryLocalPubSubDirectory>,
        cache_store: Arc<TrackCacheStore>,
        handler: MockFetchHandler,
    ) {
        let repository = session_repository_with_sessions(
            vec![(
                2,
                Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
            )],
            VerifiedToken::full_access(),
        )
        .await;
        Fetch
            .handle(
                &RelayContext {
                    directory: table,
                    cache_store,
                    ..RelayContext::for_test(repository)
                },
                2,
                Box::new(handler),
                &Arc::new(RunningFetches::default()),
            )
            .await;
    }

    #[tokio::test]
    async fn a_joining_fetch_of_an_ended_subscription_serves_the_cache_it_covers() {
        // Arrange: the subscription was accepted at (0, 0) and the cache holds it
        let (table, _signals) = table_with_ended_client_subscription(Some(location(0, 0)));
        let cache_store = Arc::new(TrackCacheStore::new());
        insert_closed_group(&cache_store.get_or_create(&track_key()), 0, &[0]);
        let handler = MockFetchHandler::fetching(relative_joining_fetch_params(100));
        let oks = handler.oks.clone();
        let errors = handler.errors.clone();

        // Act
        handle_joining_fetch(table, cache_store, handler).await;

        // Assert
        assert_eq!(*oks.lock().unwrap(), vec![location(0, 1)]);
        assert!(errors.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_joining_fetch_of_an_ended_subscription_without_coverage_is_track_not_found() {
        // Arrange: the cache does not cover the range and no publisher remains
        let (table, _signals) = table_with_ended_client_subscription(Some(location(0, 0)));
        let cache_store = Arc::new(TrackCacheStore::new());
        insert_closed_group(&cache_store.get_or_create(&track_key()), 1, &[0]);
        let handler = MockFetchHandler::fetching(relative_joining_fetch_params(100));
        let oks = handler.oks.clone();
        let errors = handler.errors.clone();

        // Act
        handle_joining_fetch(table, cache_store, handler).await;
        wait_until(|| !errors.lock().unwrap().is_empty())
            .await
            .expect("the FETCH should be answered");

        // Assert
        assert!(oks.lock().unwrap().is_empty());
        assert_eq!(
            *errors.lock().unwrap(),
            vec![RequestErrorCode::TrackDoesNotExist]
        );
    }

    #[tokio::test]
    async fn a_joining_fetch_of_a_malformed_track_before_publish_done_is_refused_as_malformed() {
        // Arrange: the track turned malformed, and PUBLISH_DONE was not sent yet
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let _signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key(), Some(location(0, 0))),
            delivery_control(true),
        )
        .unwrap();
        let cache_store = Arc::new(TrackCacheStore::new());
        cache_store.get_or_create(&track_key()).mark_malformed();
        let repository = session_repository_with_sessions(
            vec![(
                2,
                Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
            )],
            VerifiedToken::full_access(),
        )
        .await;
        let ctx = RelayContext {
            directory: table.clone(),
            cache_store: cache_store.clone(),
            ..RelayContext::for_test(repository)
        };
        MalformedTrackCleanup.handle(&ctx, &track_key()).await;

        // Act
        let handler = MockFetchHandler::fetching(relative_joining_fetch_params(100));
        let errors = handler.errors.clone();
        Fetch
            .handle(
                &ctx,
                2,
                Box::new(handler),
                &Arc::new(RunningFetches::default()),
            )
            .await;

        // Assert: draft-18 §2.4.2
        assert_eq!(
            *errors.lock().unwrap(),
            vec![RequestErrorCode::MalformedTrack]
        );
    }

    fn evict_every_object(relay: &RunningRelay) {
        let cache = relay
            .server
            .cache_store()
            .get(&TrackKey::new(ns(NAMESPACE), TRACK))
            .expect("the relay caches the track");
        cache.evict(Duration::ZERO);
        assert!(cache.is_empty(), "the relay kept a cached object");
    }

    fn payloads(objects: &[moqt::object::Object]) -> Vec<&[u8]> {
        objects.iter().map(|object| &object.payload[..]).collect()
    }

    fn standalone_fetch_params(
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
    ) -> FetchParams {
        FetchParams::Standalone {
            track_namespace: ns("ns"),
            track_name: TrackName::from("track"),
            start_location,
            end_location,
        }
    }

    #[tokio::test]
    async fn fetch_goes_first_to_publishers_that_answered_subscribe_newest_first() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("ns"), "track");
        for publisher_session_id in [1, 3] {
            table.register_upstream_subscription(
                track_key.clone(),
                publisher_session_id,
                producer(SubscriptionInitiator::Subscriber),
            );
        }
        let target = Fetch
            .resolve_fetch_target(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(
                    location(0, 0),
                    location(1, 0),
                )),
                &table,
            )
            .unwrap();

        // Act
        let publishers = Fetch::subscribed_publishers(&table, SessionPeer::Client, &target);

        // Assert
        assert_eq!(publishers, vec![3, 1]);
    }

    #[tokio::test]
    async fn fetch_goes_to_an_unsubscribed_publisher_after_the_subscribed_ones_refuse() {
        // Arrange
        const SUBSCRIBED_PUBLISHER: SessionId = 3;
        const OTHER_PUBLISHER: SessionId = 5;
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = Arc::new(NamespaceRegistry::default());
        for publisher_session_id in [SUBSCRIBED_PUBLISHER, OTHER_PUBLISHER] {
            namespaces
                .state()
                .publish(publisher_session_id, SessionPeer::Client, 0, &ns("ns"));
        }
        table.register_upstream_subscription(
            TrackKey::new(ns("ns"), "track"),
            SUBSCRIBED_PUBLISHER,
            producer(SubscriptionInitiator::Subscriber),
        );
        let repository = session_repository_with_sessions(
            vec![
                (
                    SUBSCRIBED_PUBLISHER,
                    mock_session_answering_fetch(FetchAnswer::Refuse(
                        RequestErrorCode::TrackDoesNotExist,
                    )),
                ),
                (
                    OTHER_PUBLISHER,
                    mock_session_answering_fetch(FetchAnswer::FetchOk),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let target = Fetch
            .resolve_fetch_target(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(
                    location(0, 0),
                    location(1, 0),
                )),
                &table,
            )
            .unwrap();

        // Act
        let prepared = Fetch::create_upstream_fetch(
            &RelayContext {
                directory: Arc::new(table),
                namespaces,
                ..RelayContext::for_test(repository)
            },
            SessionPeer::Client,
            &MockFetchHandler::default(),
            &target,
        )
        .await;

        // Assert
        assert_eq!(
            prepared.unwrap().upstream_publisher_session_id,
            OTHER_PUBLISHER
        );
    }

    #[tokio::test]
    async fn fetch_refused_by_the_newest_publisher_goes_to_the_next() {
        // Arrange
        const REFUSING_PUBLISHER: SessionId = 5;
        const ANSWERING_PUBLISHER: SessionId = 3;
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = Arc::new(NamespaceRegistry::default());
        for publisher_session_id in [ANSWERING_PUBLISHER, REFUSING_PUBLISHER] {
            namespaces
                .state()
                .publish(publisher_session_id, SessionPeer::Client, 0, &ns("ns"));
        }
        let repository = session_repository_with_sessions(
            vec![
                (
                    REFUSING_PUBLISHER,
                    mock_session_answering_fetch(FetchAnswer::Refuse(
                        RequestErrorCode::TrackDoesNotExist,
                    )),
                ),
                (
                    ANSWERING_PUBLISHER,
                    mock_session_answering_fetch(FetchAnswer::FetchOk),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let target = Fetch
            .resolve_fetch_target(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(
                    location(0, 0),
                    location(1, 0),
                )),
                &table,
            )
            .unwrap();

        // Act
        let prepared = Fetch::create_upstream_fetch(
            &RelayContext {
                directory: Arc::new(table),
                namespaces,
                ..RelayContext::for_test(repository)
            },
            SessionPeer::Client,
            &MockFetchHandler::default(),
            &target,
        )
        .await;

        // Assert
        assert_eq!(
            prepared.unwrap().upstream_publisher_session_id,
            ANSWERING_PUBLISHER
        );
    }

    struct HandledFetch {
        oks: Vec<moqt::object::Location>,
        delivered: bool,
        upstream: RecordedControlMessages,
    }

    async fn handle_fetch_with_fill_timeout(
        fill_timeout: Duration,
        cache_store: Arc<TrackCacheStore>,
        upstream: FetchAnswer,
    ) -> HandledFetch {
        let handler = MockFetchHandler {
            fill_timeout: Some(fill_timeout),
            ..MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), location(2, 0)))
        };
        handle_fetch(handler, cache_store, upstream).await
    }

    async fn handle_fetch(
        handler: MockFetchHandler,
        cache_store: Arc<TrackCacheStore>,
        upstream: FetchAnswer,
    ) -> HandledFetch {
        const PUBLISHER: SessionId = 5;
        const SUBSCRIBER: SessionId = 2;
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let namespaces = Arc::new(NamespaceRegistry::default());
        namespaces
            .state()
            .publish(PUBLISHER, SessionPeer::Client, 0, &ns("ns"));
        let (publisher, recorded) = recorded_session_answering_fetch(upstream);
        let subscriber_recorded = RecordedControlMessages::default();
        let repository = session_repository_with_sessions(
            vec![
                (PUBLISHER, publisher),
                (
                    SUBSCRIBER,
                    Box::new(MockUpstreamSession::new(subscriber_recorded.clone())),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let oks = handler.oks.clone();
        let running_fetches = Arc::new(RunningFetches::default());
        Fetch
            .handle(
                &RelayContext {
                    directory: table,
                    namespaces,
                    cache_store,
                    ..RelayContext::for_test(repository)
                },
                SUBSCRIBER,
                Box::new(handler),
                &running_fetches,
            )
            .await;
        let delivered = wait_until(|| !subscriber_recorded.fetch_senders_opened().is_empty())
            .await
            .is_ok();
        let oks = oks.lock().unwrap().clone();
        HandledFetch {
            oks,
            delivered,
            upstream: recorded,
        }
    }

    #[tokio::test]
    async fn a_zero_fill_timeout_serves_the_cache_without_an_upstream_fetch() {
        // Arrange: only group 2 is cached; the publisher never answers FETCH
        let cache_store = Arc::new(TrackCacheStore::new());
        insert_closed_group(
            &cache_store.get_or_create(&TrackKey::new(ns("ns"), "track")),
            2,
            &[0],
        );

        // Act
        let handled =
            handle_fetch_with_fill_timeout(Duration::ZERO, cache_store, FetchAnswer::Never).await;

        // Assert: draft-18 §10.2.5 MUST NOT wait for upstream delivery
        assert_eq!(handled.oks, vec![location(2, 0)]);
        assert!(handled.delivered);
        assert!(
            handled.upstream.fetch_fill_timeouts().is_empty(),
            "no upstream FETCH"
        );
    }

    #[tokio::test]
    async fn a_zero_fill_timeout_without_a_cache_waits_for_no_upstream_object() {
        // Act: the publisher answers FETCH_OK but never sends an object
        let handled = handle_fetch_with_fill_timeout(
            Duration::ZERO,
            Arc::new(TrackCacheStore::new()),
            FetchAnswer::FetchOk,
        )
        .await;

        // Assert: draft-18 §10.2.5, FETCH_OK alone tells the End Location
        assert_eq!(handled.oks, vec![location(2, 0)]);
        assert!(handled.delivered);
    }

    fn hold_group_0_open(cache: &TrackCache) -> OpenSubgroupGuard<'_> {
        cache.begin_live_ingest();
        let group0 = open_group(cache, 0, &[0, 1]);
        insert_closed_group(cache, 1, &[0]);
        group0
    }

    #[tokio::test]
    async fn a_zero_fill_timeout_serves_an_open_group_without_waiting_for_its_tail() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let _group0 = hold_group_0_open(&cache);

        // Act
        let handled =
            handle_fetch_with_fill_timeout(Duration::ZERO, cache_store, FetchAnswer::Never).await;

        // Assert: draft-18 §10.2.5 MUST NOT wait for upstream delivery
        assert_eq!(handled.oks, vec![location(1, 1)]);
        assert!(handled.delivered);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fill_timeout_bounds_the_wait_of_a_fetch_served_from_the_cache() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let _group0 = hold_group_0_open(&cache);

        // Act
        let handled = handle_fetch_with_fill_timeout(
            Duration::from_millis(500),
            cache_store,
            FetchAnswer::Never,
        )
        .await;

        // Assert: draft-18 §10.2.5, the budget counts from the FETCH's arrival
        assert_eq!(handled.oks, vec![location(1, 1)]);
        assert!(handled.delivered);
    }

    fn fetch_without_fill_timeout(marks_unknown_ranges: bool) -> MockFetchHandler {
        MockFetchHandler {
            marks_unknown_ranges,
            ..MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), location(2, 0)))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_draft18_fetch_without_fill_timeout_waits_for_the_cache_up_to_the_relay_limit() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let _group0 = hold_group_0_open(&cache);

        // Act
        let handled = handle_fetch(
            fetch_without_fill_timeout(true),
            cache_store,
            FetchAnswer::Never,
        )
        .await;

        // Assert: draft-18 §10.2.5, the relay waits an implementation specific duration, then reports unknown
        assert_eq!(handled.oks, vec![location(1, 1)]);
        assert!(handled.delivered);
    }

    #[tokio::test]
    async fn a_draft14_fetch_waits_for_the_cache_until_its_objects_arrive() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let _group0 = hold_group_0_open(&cache);

        // Act
        let handled = handle_fetch(
            fetch_without_fill_timeout(false),
            cache_store,
            FetchAnswer::Never,
        )
        .await;

        // Assert: draft-14 §9.16 cannot report objects unknown, so the delivery waits for them
        assert_eq!(handled.oks, vec![location(1, 1)]);
        assert!(handled.delivered);
    }

    #[tokio::test]
    async fn a_fetch_forwarded_upstream_carries_no_fill_timeout() {
        // Act: nothing is cached, so the FETCH goes upstream
        let handled = handle_fetch_with_fill_timeout(
            Duration::from_millis(500),
            Arc::new(TrackCacheStore::new()),
            FetchAnswer::FetchOk,
        )
        .await;

        // Assert: draft-18 §10.2.5, the FILL_TIMEOUT bounds this relay's wait;
        // an upstream relay waits as long as it decides itself
        assert_eq!(handled.upstream.fetch_fill_timeouts(), vec![None]);
    }

    #[test]
    fn fetch_source_is_upstream_when_track_entry_missing() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let start = location(0, 0);
        let end = location(0, 1);

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            None => {
                assert_eq!(target.track_key, TrackKey::new(ns("ns"), "track"));
                assert_eq!(target.start_location, start);
                assert_eq!(target.end_location, end);
            }
            Some(_) => panic!("expected upstream fetch"),
        }
    }

    #[test]
    fn fetch_source_is_upstream_when_cache_entry_is_empty() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let start = location(0, 0);
        let end = location(0, 1);

        // Act
        let (_, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        assert!(source.is_none());
    }

    #[test]
    fn fetch_source_is_upstream_across_a_skipped_object_id() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g0 = open_group(&cache, 0, &[0, 2]);
        let start = location(0, 0);
        let end = location(0, 3);

        // Act
        let (_, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        assert!(source.is_none());
    }

    #[test]
    fn fetch_source_is_upstream_when_request_starts_before_cache_coverage() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g1 = open_group(&cache, 1, &[0, 1]);
        let start = location(0, 0);
        let end = location(1, 2);

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            None => {
                assert_eq!(target.start_location, start);
                assert_eq!(target.end_location, end);
            }
            Some(_) => {
                panic!("leading cache gaps must be forwarded upstream")
            }
        }
    }

    #[test]
    fn fetch_source_clamps_standalone_end_when_request_exceeds_largest() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g0 = open_group(&cache, 0, &[0, 1, 2]);
        let start = location(0, 0);
        let requested_end = location(2, 0);

        // Act
        let (_, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(start, requested_end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            Some(resolved) => {
                assert_eq!(resolved.end_location, location(0, 3));
            }
            None => {
                panic!("covered fetch range should be served locally with clamped end")
            }
        }
    }

    #[test]
    fn fetch_source_rejects_standalone_start_after_largest_as_invalid_range() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g0 = open_group(&cache, 0, &[0]);
        cache.begin_live_ingest();

        // Act
        let result = Fetch.resolve_target_and_source(
            2,
            &MockFetchHandler::fetching(standalone_fetch_params(location(0, 1), location(0, 2))),
            &InMemoryLocalPubSubDirectory::new(),
            &cache_store,
        );

        // Assert
        assert!(matches!(result, Err(FetchError::InvalidRange)));
    }

    #[tokio::test]
    async fn a_fetch_of_the_upstream_largest_group_not_yet_cached_goes_upstream() {
        // Arrange: the upstream SUBSCRIBE_OK reported Largest {1, 3}; live
        // ingest runs, but the cache holds only group 0
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(ProducerState {
                subscription: upstream_subscription_with(0, |subscription| {
                    subscription.content_exists = moqt::object::ContentExists::True {
                        location: location(1, 3),
                    };
                }),
                ..active_upstream(SubscriptionInitiator::Subscriber)
            }),
        );
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&track_key());
        insert_closed_group(&cache, 0, &[0]);
        cache.begin_live_ingest();

        // Act
        let result = Fetch.resolve_target_and_source(
            2,
            &MockFetchHandler::fetching(standalone_fetch_params(location(1, 0), location(1, 4))),
            &table,
            &cache_store,
        );

        // Assert: the start is not after the Largest Object, so no INVALID_RANGE (draft-14 §9.16.3, draft-18 §10.12.3)
        assert!(matches!(result, Ok((_, None))));
    }

    #[test]
    fn fetch_source_rejects_standalone_covered_empty_range_as_no_objects() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g0 = open_group(&cache, 0, &[0]);
        insert_closed_group(&cache, 1, &[]);
        let _open_g2 = open_group(&cache, 2, &[0]);

        // Act
        let result = Fetch.resolve_target_and_source(
            2,
            &MockFetchHandler::fetching(standalone_fetch_params(location(1, 0), location(1, 0))),
            &InMemoryLocalPubSubDirectory::new(),
            &cache_store,
        );

        // Assert
        assert!(matches!(result, Err(FetchError::NoObjects)));
    }

    #[test]
    fn fetch_source_is_cache_when_standalone_cache_covers_range() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g1 = open_group(&cache, 1, &[2, 3]);
        let start = location(1, 2);
        let end = location(1, 4);

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            Some(resolved) => {
                assert_eq!(target.start_location, start);
                assert_eq!(resolved.end_location, end);
            }
            None => {
                panic!("expected cache fetch readiness")
            }
        }
    }

    async fn fetch_oks_from_cache(
        table: InMemoryLocalPubSubDirectory,
        cached: moqt::TrackProperties,
    ) -> Vec<moqt::TrackProperties> {
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let _open_g1 = open_group(&cache, 1, &[2, 3]);
        cache.publisher_started(1, cached);
        cache.publisher_stopped(1);
        let repository =
            session_repository_with_sessions(vec![], VerifiedToken::full_access()).await;
        let handler =
            MockFetchHandler::fetching(standalone_fetch_params(location(1, 2), location(1, 4)));
        let running_fetches = Arc::new(RunningFetches::default());
        Fetch
            .handle(
                &RelayContext {
                    directory: Arc::new(table),
                    cache_store,
                    ..RelayContext::for_test(repository)
                },
                2,
                Box::new(handler.clone()),
                &running_fetches,
            )
            .await;
        handler.fetch_oks.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_fetch_from_cache_the_fetcher_cannot_carry_is_refused_without_a_fetch_ok() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        insert_closed_group(&cache, 0, &[0]);
        let handler = MockFetchHandler {
            understands_track_properties: false,
            ..MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), location(1, 0)))
        };
        let errors = handler.errors.clone();

        // Act
        let handled = handle_fetch(handler, cache_store, FetchAnswer::Never).await;

        // Assert: draft-18 §2.5.1; it is refused like a SUBSCRIBE, not by a failed FETCH_OK
        assert!(handled.oks.is_empty(), "{:?}", handled.oks);
        assert_eq!(
            *errors.lock().unwrap(),
            vec![RequestErrorCode::UnsupportedExtension]
        );
        assert!(!handled.delivered);
    }

    #[tokio::test]
    async fn a_fetch_served_from_cache_after_the_publisher_left_carries_the_cached_properties() {
        // Act: the directory holds no upstream subscription any more
        let fetch_oks = fetch_oks_from_cache(
            InMemoryLocalPubSubDirectory::new(),
            unknown_track_properties(1),
        )
        .await;

        // Assert: draft-18 §2.5 caches the properties with the track
        assert_eq!(fetch_oks, vec![unknown_track_properties(1)]);
    }

    #[tokio::test]
    async fn a_fetch_served_from_cache_carries_the_newest_live_publishers_properties() {
        // Arrange: publisher 3 answered SUBSCRIBE, but the cache has served
        // only publisher 1's set
        let table = InMemoryLocalPubSubDirectory::new();
        for publisher_session_id in [1, 3] {
            table.register_upstream_subscription(
                TrackKey::new(ns("ns"), "track"),
                publisher_session_id,
                producer_with(upstream_carrying(unknown_track_properties(
                    publisher_session_id,
                ))),
            );
        }

        // Act
        let fetch_oks = fetch_oks_from_cache(table, unknown_track_properties(1)).await;

        // Assert: the set a SUBSCRIBE_OK for the track carries
        assert_eq!(fetch_oks, vec![unknown_track_properties(3)]);
    }

    fn relative_joining_fetch_params(joining_request_id: u64) -> FetchParams {
        FetchParams::RelativeJoining {
            joining_request_id,
            joining_start: 0,
        }
    }

    #[test]
    fn resolve_joining_target_unknown_request_id() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();

        // Act
        let result = Fetch.resolve_fetch_target(
            1,
            &MockFetchHandler::fetching(relative_joining_fetch_params(999)),
            &table,
        );

        // Assert
        assert!(matches!(
            result,
            Err(FetchError::Joining(JoiningFetchError::UnknownSubscription))
        ));
    }

    #[tokio::test]
    async fn resolve_joining_target_no_objects_published() {
        // Arrange
        let (table, key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(key, None),
            delivery_control(true),
        );

        // Act
        let result = Fetch.resolve_fetch_target(
            2,
            &MockFetchHandler::fetching(relative_joining_fetch_params(100)),
            &table,
        );

        // Assert
        assert!(matches!(
            result,
            Err(FetchError::Joining(JoiningFetchError::NothingPublished))
        ));
    }

    /// draft-18 §10.12.2, as the session's moqt handler applies it.
    fn draft18_joining_rule(subscription: JoinedSubscription) -> Result<(), JoiningFetchRefusal> {
        if subscription.forward {
            Ok(())
        } else {
            Err(JoiningFetchRefusal::NotForwarding)
        }
    }

    fn draft18_joining_fetch() -> MockFetchHandler {
        MockFetchHandler {
            joining_rule: draft18_joining_rule,
            ..MockFetchHandler::fetching(relative_joining_fetch_params(100))
        }
    }

    fn register_joined(
        table: &InMemoryLocalPubSubDirectory,
        subscription: DownstreamSubscription,
        forward: bool,
    ) {
        register_downstream(
            table,
            2,
            100,
            SessionPeer::Client,
            subscription,
            delivery_control(forward),
        );
    }

    #[tokio::test]
    async fn a_joining_fetch_of_a_subscription_at_forward_0_gets_invalid_range() {
        // Arrange
        let (table, key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_joined(
            &table,
            downstream_subscription(key, Some(location(3, 0))),
            false,
        );

        // Act
        let result = Fetch.resolve_fetch_target(2, &draft18_joining_fetch(), &table);

        // Assert: draft-18 §10.12.2
        let Err(error) = result else {
            panic!("the Joining FETCH should be refused");
        };
        assert!(
            matches!(error, FetchError::JoinedNotForwarding),
            "{error:?}"
        );
        assert_eq!(error.code(), Some(RequestErrorCode::InvalidRange));
    }

    #[tokio::test]
    async fn a_joining_fetch_the_draft_permits_joins_a_next_group_start_subscription() {
        // Arrange
        let (table, key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let subscription = DownstreamSubscription {
            filter_type: FilterType::NextGroupStart,
            ..downstream_subscription(key, Some(location(3, 0)))
        };
        register_joined(&table, subscription, true);

        // Act
        let target = Fetch
            .resolve_fetch_target(2, &draft18_joining_fetch(), &table)
            .unwrap();

        // Assert
        assert_eq!(target.end_location, location(3, 1));
    }

    #[tokio::test]
    async fn the_refusal_of_the_draft_comes_before_a_track_without_objects() {
        // Arrange
        let (table, key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_joined(&table, downstream_subscription(key, None), false);

        // Act
        let result = Fetch.resolve_fetch_target(2, &draft18_joining_fetch(), &table);

        // Assert
        assert!(
            matches!(result, Err(FetchError::JoinedNotForwarding)),
            "{:?}",
            result.err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn joining_fetch_of_a_next_group_start_subscription_closes_the_session() {
        // Arrange: a publisher serves one object through the relay
        let (relay, publisher) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let origin = moqt::publish::OriginalPublisher::default();
        origin
            .ensure_track(
                &ns("APP/ns"),
                &TrackName::from("track"),
                0,
                moqt::publish::Retention::NewestOnly,
            )
            .await
            .unwrap();
        origin
            .write(
                &ns("APP/ns"),
                &TrackName::from("track"),
                moqt::publish::OutgoingObject::plain(
                    moqt::publish::GroupBoundary::Next,
                    bytes::Bytes::from_static(b"o0"),
                ),
            )
            .await
            .unwrap();
        publisher
            .publisher()
            .publish_namespace(ns("APP/ns"))
            .await
            .unwrap();
        let serving = origin.clone();
        let publisher_events = tokio::spawn(async move {
            while let Ok(event) = publisher.receive_event().await {
                serving.handle(event).await;
            }
        });
        let subscriber = connect_client(&relay).await;
        let subscription = subscriber
            .subscriber()
            .subscribe(
                ns("APP/ns"),
                TrackName::from("track"),
                moqt::subscribe::SubscribeOption {
                    filter_type: moqt::subscribe::FilterType::NextGroupStart,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Act
        let _ = subscriber
            .subscriber()
            .fetch_relative_joining(&subscription, 0, moqt::fetch::FetchOption::default())
            .await;
        let event = tokio::time::timeout(Duration::from_secs(5), subscriber.receive_event())
            .await
            .expect("the relay kept the session open")
            .unwrap();

        // Assert: the peer of a closed session sees the close as a disconnection
        assert!(
            matches!(event, moqt::SessionEvent::Disconnected()),
            "{event:?}"
        );
        publisher_events.abort();
    }

    #[tokio::test]
    async fn resolve_joining_target_ends_after_stored_largest() {
        // Arrange
        let largest = location(10, 5);
        let (table, key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(key, Some(largest)),
            delivery_control(true),
        );

        // Act
        let target = Fetch
            .resolve_fetch_target(
                2,
                &MockFetchHandler::fetching(relative_joining_fetch_params(100)),
                &table,
            )
            .unwrap();

        // Assert
        assert_eq!(target.track_key, TrackKey::new(ns("ns"), "track"));
        assert_eq!(target.end_location, location(10, 6));
    }

    #[tokio::test]
    async fn fetch_source_is_upstream_when_relative_joining_cache_does_not_cover_range() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let (table, upstream_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(1, 1))),
            delivery_control(true),
        );
        let _open_g1 = open_group(&cache, 1, &[0, 1]);

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(FetchParams::RelativeJoining {
                    joining_request_id: 100,
                    joining_start: 1,
                }),
                &table,
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            None => {
                assert_eq!(target.track_key, TrackKey::new(ns("ns"), "track"));
                assert_eq!(target.start_location, location(0, 0));
                assert_eq!(target.end_location, location(1, 2));
            }
            Some(_) => {
                panic!("joining fetch with missing local coverage must be forwarded upstream")
            }
        }
    }

    #[tokio::test]
    async fn absolute_joining_forwards_resolved_range_upstream() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let (table, upstream_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(2, 3))),
            delivery_control(true),
        );

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(FetchParams::AbsoluteJoining {
                    joining_request_id: 100,
                    joining_start: 1,
                }),
                &table,
                &cache_store,
            )
            .unwrap();

        // Assert: start = {joining_start, 0}, end = largest + 1 (Standalone encoding, §9.16.2.1)
        match source {
            None => {
                assert_eq!(target.start_location, location(1, 0));
                assert_eq!(target.end_location, location(2, 4));
            }
            Some(_) => panic!("cold cache must forward upstream"),
        }
    }

    #[tokio::test]
    async fn relative_joining_start_saturates_at_group_zero() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let (table, upstream_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(1, 1))),
            delivery_control(true),
        );

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                2,
                &MockFetchHandler::fetching(FetchParams::RelativeJoining {
                    joining_request_id: 100,
                    joining_start: 5,
                }),
                &table,
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            None => {
                assert_eq!(target.start_location, location(0, 0));
                assert_eq!(target.end_location, location(1, 2));
            }
            Some(_) => panic!("cold cache must forward upstream"),
        }
    }

    #[tokio::test]
    async fn fetch_source_rejects_absolute_joining_start_after_largest_without_cache() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let (table, upstream_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(1, 1))),
            delivery_control(true),
        );

        // Act
        let result = Fetch.resolve_target_and_source(
            2,
            &MockFetchHandler::fetching(FetchParams::AbsoluteJoining {
                joining_request_id: 100,
                joining_start: 2,
            }),
            &table,
            &cache_store,
        );

        // Assert
        assert!(matches!(
            result,
            Err(FetchError::Joining(JoiningFetchError::StartAfterLargest))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_joining_fetch_of_a_publish_the_relay_started_is_served_from_the_cache() {
        // Arrange: a forwarded PUBLISH is registered and its group is cached
        let table = Arc::new(table_with_upstream(SubscriptionInitiator::Publisher).0);
        let ctx = downstream_publish_context(table, || Ok(true)).await;
        let cache = ctx.cache_store.get_or_create(&track_key());
        insert_closed_group(&cache, 4, &[0, 1]);
        let forwarding = ctx
            .table
            .begin_forwarded_publish(&track_key(), NAMESPACE_SUBSCRIBER_SESSION)
            .unwrap();
        DownstreamPublish
            .send(
                &ctx.relay_context(),
                NAMESPACE_SUBSCRIBER_SESSION,
                forwarding,
                PublishOffer::RemoteRelay { forward: true },
            )
            .await
            .unwrap();

        // Act: a Joining FETCH names the PUBLISH's Request ID
        let (target, source) = Fetch
            .resolve_target_and_source(
                NAMESPACE_SUBSCRIBER_SESSION,
                &MockFetchHandler::fetching(relative_joining_fetch_params(PUBLISH_REQUEST_ID)),
                &ctx.table,
                &ctx.cache_store,
            )
            .unwrap();

        // Assert: draft-18 §10.12.2, it resolves to the cached group of the relay's PUBLISH
        let Some(CacheTarget {
            cache: cached,
            end_location,
        }) = source
        else {
            panic!("the Joining FETCH should be served from the cache");
        };
        assert_eq!(target.start_location, location(4, 0));
        assert_eq!(end_location, location(4, 2));
        assert!(Arc::ptr_eq(&cached, &cache));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_reads_a_track_from_a_publish_the_relay_started() {
        // Arrange: a draft-18 publisher sends the track and its object; a viewer asks for tracks in the namespace
        let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
        let publisher_session = Arc::new(connect_draft18_client(&relay).await);
        let origin = moqt::publish::OriginalPublisher::default();
        origin
            .ensure_track(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                0,
                moqt::publish::Retention::NewestOnly,
            )
            .await
            .unwrap();
        publish_namespace(&publisher_session, NAMESPACE).await;
        within(origin.publish(&publisher_session, &ns(NAMESPACE), &TrackName::from(TRACK)))
            .await
            .unwrap();
        let events = tokio::spawn({
            let (session, origin) = (publisher_session.clone(), origin.clone());
            async move {
                while let Ok(event) = session.receive_event().await {
                    origin.handle(event).await;
                }
            }
        });
        origin
            .write_group(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                bytes::Bytes::from_static(CATALOG),
            )
            .await
            .unwrap();
        let viewer = connect_draft18_client(&relay).await;
        within(
            viewer
                .subscriber()
                .subscribe_namespace(ns(NAMESPACE), moqt::namespace::NamespaceInterest::Tracks),
        )
        .await
        .unwrap();
        let moqt::SessionEvent::Publish(handler) = next_event(&viewer).await else {
            panic!("expected PUBLISH from the relay");
        };
        let subscription = within(handler.ok(128, FilterType::LargestObject, true))
            .await
            .unwrap();

        // Act: the viewer fetches the current group of the relay's PUBLISH
        let objects = fetch_current_group(&viewer, &subscription).await;

        // Assert: the relay serves the track from its cache
        assert_eq!(payloads(&objects), vec![CATALOG]);
        events.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_joining_fetch_reads_an_object_the_relay_never_received_from_the_publisher() {
        // Arrange: the publisher writes its only object before the relay subscribes, like a catalog sent once
        let (relay, subscriber) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let publisher = TrackPublisher::run(&relay).await;
        publisher
            .origin
            .write_group(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                bytes::Bytes::from_static(CATALOG),
            )
            .await
            .unwrap();
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;

        // Act
        let objects = fetch_current_group(&subscriber, &subscription).await;

        // Assert
        assert_eq!(payloads(&objects), vec![CATALOG]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_joining_fetch_reads_the_newest_object_the_relay_evicted_from_the_publisher() {
        // Arrange: a first viewer brings the object into the relay cache, then the relay evicts it
        let (relay, first_viewer) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let publisher = TrackPublisher::run(&relay).await;
        publisher
            .origin
            .write_group(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                bytes::Bytes::from_static(CATALOG),
            )
            .await
            .unwrap();
        let first_subscription = subscribe_track(&first_viewer, SubscribeOption::default()).await;
        fetch_current_group(&first_viewer, &first_subscription).await;
        evict_every_object(&relay);
        let late_viewer = connect_client(&relay).await;
        let late_subscription = subscribe_track(&late_viewer, SubscribeOption::default()).await;

        // Act
        let objects = fetch_current_group(&late_viewer, &late_subscription).await;

        // Assert
        assert_eq!(payloads(&objects), vec![CATALOG]);
    }

    async fn write_object(publisher: &TrackPublisher, group: GroupBoundary, payload: &'static str) {
        let object = OutgoingObject::plain(group, bytes::Bytes::from_static(payload.as_bytes()));
        publisher
            .origin
            .write(&ns(NAMESPACE), &TrackName::from(TRACK), object)
            .await
            .unwrap();
    }

    fn spawn_relay_for_both_drafts() -> RunningRelay {
        spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft18, moqt::Version::Draft14],
        )
    }

    /// A viewer subscribed with the Largest Object filter.
    struct Viewer {
        session: moqt::Session,
        subscription: moqt::Subscription,
        live: moqt::TrackReader,
    }

    impl Viewer {
        async fn join(
            relay: &RunningRelay,
            connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
        ) -> Self {
            let session = connect(relay).await;
            let subscription = subscribe_track(&session, SubscribeOption::default()).await;
            let live = moqt::TrackReader::new(
                within(session.subscriber().accept_data_receiver(&subscription))
                    .await
                    .unwrap(),
            );
            Self {
                session,
                subscription,
                live,
            }
        }

        /// Waits until the relay has delivered, and so cached, the next object.
        async fn receive(&mut self, payload: &str) {
            let object = within(self.live.next_object()).await.unwrap().unwrap();
            assert_eq!(&object.payload[..], payload.as_bytes());
        }

        async fn current_group(&self) -> Vec<String> {
            fetch_current_group(&self.session, &self.subscription)
                .await
                .into_iter()
                .map(|object| String::from_utf8(object.payload.to_vec()).unwrap())
                .collect()
        }
    }

    const WHOLE_GROUP: [&str; 4] = ["group-a", "group-b", "group-c", "group-d"];

    /// The first viewer watches `group-a` and `group-b` and leaves, the relay
    /// unsubscribes, and the publisher writes `group-c` and `group-d`.
    async fn leave_in_the_middle_of_a_group(
        relay: &RunningRelay,
        connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
    ) -> TrackPublisher {
        let mut publisher = TrackPublisher::retaining_every_object(relay).await;
        let mut first = Viewer::join(relay, connect).await;
        write_object(&publisher, GroupBoundary::Next, "group-a").await;
        first.receive("group-a").await;
        write_object(&publisher, GroupBoundary::Within, "group-b").await;
        first.receive("group-b").await;
        drop(first);
        publisher.next_unsubscribe().await;
        write_object(&publisher, GroupBoundary::Within, "group-c").await;
        write_object(&publisher, GroupBoundary::Within, "group-d").await;
        publisher
    }

    async fn a_rejoined_viewer_fetches_the_whole_group(
        connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
    ) {
        // Arrange
        let relay = spawn_relay_for_both_drafts();
        let publisher = leave_in_the_middle_of_a_group(&relay, &connect).await;
        let second = Viewer::join(&relay, &connect).await;

        // Act
        let objects = second.current_group().await;

        // Assert
        assert_eq!(objects, WHOLE_GROUP);
        assert_eq!(publisher.fetches_received(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rejoined_draft14_viewer_fetches_the_objects_published_while_nobody_watched() {
        a_rejoined_viewer_fetches_the_whole_group(connect_draft14_client).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rejoined_draft18_viewer_fetches_the_objects_published_while_nobody_watched() {
        a_rejoined_viewer_fetches_the_whole_group(connect_draft18_client).await;
    }

    async fn a_rejoined_viewer_fetches_the_group_still_being_written(
        connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
    ) {
        // Arrange: the relay receives the group again from `group-e` on
        let relay = spawn_relay_for_both_drafts();
        let publisher = leave_in_the_middle_of_a_group(&relay, &connect).await;
        let mut second = Viewer::join(&relay, &connect).await;
        write_object(&publisher, GroupBoundary::Within, "group-e").await;
        second.receive("group-e").await;

        // Act
        let objects = second.current_group().await;

        // Assert: the joined Largest Object ends the range before `group-e`
        assert_eq!(objects, WHOLE_GROUP);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rejoined_draft14_viewer_fetches_the_group_still_being_written() {
        a_rejoined_viewer_fetches_the_group_still_being_written(connect_draft14_client).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rejoined_draft18_viewer_fetches_the_group_still_being_written() {
        a_rejoined_viewer_fetches_the_group_still_being_written(connect_draft18_client).await;
    }

    async fn a_viewer_fetches_past_the_prefix_an_earlier_fetch_cached(
        connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
    ) {
        // Arrange: a first viewer's Joining FETCH brings only `group-a` and
        // `group-b` into the cache, then the publisher writes on
        let relay = spawn_relay_for_both_drafts();
        let mut publisher = TrackPublisher::retaining_every_object(&relay).await;
        write_object(&publisher, GroupBoundary::Next, "group-a").await;
        write_object(&publisher, GroupBoundary::Within, "group-b").await;
        let first = Viewer::join(&relay, &connect).await;
        assert_eq!(first.current_group().await, ["group-a", "group-b"]);
        drop(first);
        publisher.next_unsubscribe().await;
        write_object(&publisher, GroupBoundary::Within, "group-c").await;
        write_object(&publisher, GroupBoundary::Within, "group-d").await;
        let second = Viewer::join(&relay, &connect).await;

        // Act
        let objects = second.current_group().await;

        // Assert
        assert_eq!(objects, WHOLE_GROUP);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_draft14_viewer_fetches_past_the_prefix_an_earlier_fetch_cached() {
        a_viewer_fetches_past_the_prefix_an_earlier_fetch_cached(connect_draft14_client).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_draft18_viewer_fetches_past_the_prefix_an_earlier_fetch_cached() {
        a_viewer_fetches_past_the_prefix_an_earlier_fetch_cached(connect_draft18_client).await;
    }

    async fn a_viewer_joining_a_live_track_is_served_from_the_cache(
        connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
    ) {
        // Arrange: the relay fetched `group-a`, written before it subscribed,
        // and received `group-b` live
        let relay = spawn_relay_for_both_drafts();
        let publisher = TrackPublisher::retaining_every_object(&relay).await;
        write_object(&publisher, GroupBoundary::Next, "group-a").await;
        let mut first = Viewer::join(&relay, &connect).await;
        assert_eq!(first.current_group().await, ["group-a"]);
        write_object(&publisher, GroupBoundary::Within, "group-b").await;
        first.receive("group-b").await;
        let late = Viewer::join(&relay, &connect).await;

        // Act
        let objects = late.current_group().await;

        // Assert: only the first viewer's FETCH went upstream
        assert_eq!(objects, ["group-a", "group-b"]);
        assert_eq!(publisher.fetches_received(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_draft14_viewer_joining_a_live_track_causes_no_upstream_fetch() {
        a_viewer_joining_a_live_track_is_served_from_the_cache(connect_draft14_client).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_draft18_viewer_joining_a_live_track_causes_no_upstream_fetch() {
        a_viewer_joining_a_live_track_is_served_from_the_cache(connect_draft18_client).await;
    }

    #[tokio::test]
    async fn a_joining_fetch_of_an_ended_subscription_is_not_cut_before_its_largest_object() {
        // Arrange: the subscription was accepted at (0, 3), the cache left the
        // group at (0, 1) and no publisher remains
        let (table, _signals) = table_with_ended_client_subscription(Some(location(0, 3)));
        let cache_store = Arc::new(TrackCacheStore::new());
        insert_aborted_group(&cache_store.get_or_create(&track_key()), 0, &[0, 1]);
        let handler = MockFetchHandler::fetching(relative_joining_fetch_params(100));
        let oks = handler.oks.clone();
        let errors = handler.errors.clone();

        // Act
        handle_joining_fetch(table, cache_store, handler).await;
        wait_until(|| !oks.lock().unwrap().is_empty() || !errors.lock().unwrap().is_empty())
            .await
            .expect("the FETCH should be answered");

        // Assert
        assert_eq!(*oks.lock().unwrap(), vec![]);
        assert_eq!(
            *errors.lock().unwrap(),
            vec![RequestErrorCode::TrackDoesNotExist]
        );
    }
}
