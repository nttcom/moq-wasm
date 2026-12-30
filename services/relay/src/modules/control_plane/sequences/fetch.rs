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
            track_cache::{FetchContext, FetchRangeResolution, TrackCache},
        },
        egress::fetch_delivery::{
            EgressFetchRequest, FetchDeliveryTask, FetchWait, marks_every_gap,
        },
        ingress::fetch_ingest::{FetchIngest, FillBudget},
    },
    directory::InMemoryLocalPubSubDirectory,
    domain::{
        location_cursor::LocationCursor, request_key::DownstreamRequestKey, session_id::SessionId,
        session_peer::SessionPeer, track_key::TrackKey,
    },
    session::{
        handler::fetch::FetchHandler,
        running_fetches::{RunningFetch, RunningFetches},
    },
};

pub(crate) struct Fetch;

struct CacheTarget {
    cache: Arc<TrackCache>,
    end_location: moqt::object::Location,
}

enum FetchSource {
    Cache(CacheTarget),
    /// Ask a publisher.
    Upstream,
}

struct FetchTarget {
    track_key: TrackKey,
    start_location: moqt::object::Location,
    end_location: moqt::object::Location,
    context: FetchContext,
}

impl FetchTarget {
    /// The end of the part of the range the relay knows to hold objects, or
    /// `None` when it knows of no object at or past the start.
    fn known_end(&self, cache_store: &TrackCacheStore) -> Option<LocationCursor> {
        let largest = super::subscribe::largest_known(cache_store, &self.track_key)
            .max(self.context.known_largest)?;
        Some(LocationCursor::after(largest).min(LocationCursor::fetch_end(self.end_location)))
    }
}

/// A FETCH answered from the cache.
struct CachedFetch {
    session_id: SessionId,
    track_key: TrackKey,
    start_location: moqt::object::Location,
    source: CacheTarget,
    fill_budget: FillBudget,
    running_fetch: RunningFetch,
}

impl CachedFetch {
    async fn serve(self, ctx: &RelayContext, handler: &dyn FetchHandler) {
        let CacheTarget {
            cache,
            end_location,
        } = self.source;
        let track_properties = ctx.directory.track_state(&self.track_key).map_or_else(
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
        let wait = if handler.marks_unknown_ranges() && self.fill_budget.is_spent() {
            FetchWait::Never
        } else {
            self.fill_budget
                .delivery_wait(handler.marks_unknown_ranges())
        };
        if wait == FetchWait::Never
            && handler.marks_unknown_ranges()
            && !marks_every_gap(
                &cache,
                self.start_location,
                end_location,
                handler.group_order(),
            )
        {
            refuse_unfilled(handler).await;
            return;
        }
        if let Err(e) = handler.ok(false, end_location, track_properties).await {
            tracing::error!(error = ?e, "Failed to send FETCH_OK");
            return;
        }

        let fetch_request = EgressFetchRequest {
            key: DownstreamRequestKey::new(self.session_id, handler.request_id()),
            cache,
            start_location: self.start_location,
            end_location,
            group_order: handler.group_order(),
            wait,
        };
        let key = fetch_request.key;
        let delivery =
            FetchDeliveryTask::run(&ctx.forwarder.repository, fetch_request, self.running_fetch)
                .await;
        if delivery.is_none() {
            tracing::error!(
                subscriber_session_id = key.session_id.as_u64(),
                request_id = key.request_id,
                "subscriber session not found; fetch not delivered"
            );
        }
    }
}

/// The FETCH_ERROR when the fill budget leaves nothing to answer with.
async fn refuse_unfilled(handler: &dyn FetchHandler) {
    let _ = handler
        .error(
            RequestErrorCode::Timeout,
            "objects are not at hand within the fill timeout".to_string(),
        )
        .await;
}

struct PreparedUpstreamFetch {
    handle: moqt::fetch::FetchHandle,
    upstream_publisher_session_id: SessionId,
}

#[derive(Debug)]
enum NoUpstreamFetch {
    /// No publisher gave the range.
    Refused(Refusals),
    /// draft-18 §2.4.2: the track is malformed whoever else publishes it, so
    /// no other publisher is tried. The FETCH is not answered yet.
    MalformedTrack {
        publisher_session_id: SessionId,
        failure: moqt::RequestFailure,
    },
}

/// Why one publisher's answer does not serve a FETCH.
enum Unserved {
    /// It has nothing of the range to add to the cache.
    NothingToGive(moqt::RequestFailure),
    /// Its FETCH_OK ends before an object the relay knows to exist.
    CutShort,
    Failed(moqt::RequestFailure),
}

/// What the publishers asked so far answered.
#[derive(Debug, Default)]
struct Refusals {
    /// The last answer, `None` when there was no publisher to ask.
    failure: Option<moqt::RequestFailure>,
    /// Some publisher failed to answer, so it may have something to give (see
    /// `has_nothing_to_give`).
    failed: bool,
    /// Some FETCH_OK ended before an object the relay knows to exist.
    cut_short: bool,
}

impl Refusals {
    /// Asks one publisher and notes why its answer does not serve the FETCH.
    async fn ask(
        &mut self,
        forwarder: &ControlMessageForwarder,
        publisher_session_id: SessionId,
        target: &FetchTarget,
        known_end: Option<LocationCursor>,
    ) -> Result<Option<PreparedUpstreamFetch>, NoUpstreamFetch> {
        match Fetch::ask(forwarder, publisher_session_id, target, known_end).await {
            Ok(prepared) => Ok(Some(prepared)),
            Err(unserved) => self.note(publisher_session_id, unserved).map(|()| None),
        }
    }

    /// `Err` when the track is malformed and no other publisher is tried.
    fn note(
        &mut self,
        publisher_session_id: SessionId,
        unserved: Unserved,
    ) -> Result<(), NoUpstreamFetch> {
        match unserved {
            Unserved::NothingToGive(failure) => self.failure = Some(failure),
            Unserved::CutShort => self.cut_short = true,
            Unserved::Failed(failure) if refused_as_malformed(&failure) => {
                return Err(NoUpstreamFetch::MalformedTrack {
                    publisher_session_id,
                    failure,
                });
            }
            Unserved::Failed(failure) => {
                self.failed = true;
                self.failure = Some(failure);
            }
        }
        Ok(())
    }

    /// The FETCH_ERROR when the cache cannot serve the range either.
    fn error(self) -> (RequestErrorCode, String) {
        if self.cut_short {
            return (
                RequestErrorCode::InternalError,
                "No publisher has the whole range".to_string(),
            );
        }
        self.failure.map_or_else(
            || {
                (
                    RequestErrorCode::TrackDoesNotExist,
                    FetchError::TrackNotFound.reason().to_string(),
                )
            },
            |failure| (failure.code(), failure.reason()),
        )
    }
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

/// Whether an upstream FETCH_ERROR says that the publisher has nothing of the
/// range to add to the cache, rather than that it failed to answer: it lost the
/// track or its objects, or serves no FETCH.
fn has_nothing_to_give(code: RequestErrorCode) -> bool {
    matches!(
        code,
        RequestErrorCode::TrackDoesNotExist
            | RequestErrorCode::NoObjects
            | RequestErrorCode::InvalidRange
            | RequestErrorCode::NotSupported
    )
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
            FetchSource::Upstream if fill_budget.forbids_waiting() => {
                Self::serve_at_hand(&target, cache_store)
                    .map_or(FetchSource::Upstream, FetchSource::Cache)
            }
            source => source,
        };

        let running_fetch = running_fetches.register(request_id);
        match source {
            FetchSource::Cache(source) => {
                let cached = CachedFetch {
                    session_id,
                    start_location: target.start_location,
                    track_key: target.track_key,
                    source,
                    fill_budget,
                    running_fetch,
                };
                cached.serve(ctx, handler.as_ref()).await;
            }
            // Joining Fetches go upstream as Standalone: the target is
            // already resolved to the absolute range whose end is the
            // equivalent Standalone Fetch encoding (§9.16.2.1, largest + 1).
            FetchSource::Upstream => {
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
        target: &FetchTarget,
    ) -> Result<PreparedUpstreamFetch, NoUpstreamFetch> {
        let RelayContext {
            directory: table,
            forwarder,
            upstream_publisher_resolver,
            ..
        } = ctx;
        let mut tried = Vec::new();
        let mut refusals = Refusals::default();
        let known_end = target.known_end(&ctx.cache_store);
        for publisher_session_id in Self::subscribed_publishers(table, requester, target) {
            tried.push(publisher_session_id);
            if let Some(prepared) = refusals
                .ask(forwarder, publisher_session_id, target, known_end)
                .await?
            {
                return Ok(prepared);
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
            if let Some(prepared) = refusals
                .ask(forwarder, publisher_session_id, target, known_end)
                .await?
            {
                return Ok(prepared);
            }
        }

        if refusals.failure.is_none() && !refusals.cut_short {
            tracing::warn!(
                track_namespace = %target.track_key.track_namespace,
                track_name = %target.track_key.track_name,
                "No upstream publisher found for fetch"
            );
        }
        Err(NoUpstreamFetch::Refused(refusals))
    }

    /// One publisher's attempt at the FETCH. A FETCH_OK that ends before
    /// `known_end` is cancelled: draft-14 §9.16.3 lets no response end before
    /// an object known to exist.
    async fn ask(
        forwarder: &ControlMessageForwarder,
        publisher_session_id: SessionId,
        target: &FetchTarget,
        known_end: Option<LocationCursor>,
    ) -> Result<PreparedUpstreamFetch, Unserved> {
        let prepared = Self::fetch_from(forwarder, publisher_session_id, target)
            .await
            .map_err(|failure| {
                if has_nothing_to_give(failure.code()) {
                    Unserved::NothingToGive(failure)
                } else {
                    Unserved::Failed(failure)
                }
            })?;
        if known_end.is_some_and(|known_end| {
            LocationCursor::fetch_end(prepared.handle.end_location) < known_end
        }) {
            Self::cancel(forwarder, &prepared).await;
            return Err(Unserved::CutShort);
        }
        Ok(prepared)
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
                    .filter(|(_, producer)| producer.peer.serves(requester))
                    .map(|(publisher_session_id, _)| publisher_session_id)
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn cancel(forwarder: &ControlMessageForwarder, prepared: &PreparedUpstreamFetch) {
        tracing::debug!(
            publisher_session_id = prepared.upstream_publisher_session_id.as_u64(),
            end_location = ?prepared.handle.end_location,
            "upstream FETCH_OK ends before an object the relay knows of"
        );
        FetchIngest::cancel_upstream_fetch(
            forwarder.repository.clone(),
            prepared.upstream_publisher_session_id,
            &prepared.handle,
        )
        .await;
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
                    publisher_session_id = publisher_session_id.as_u64(),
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
                    publisher_session_id = publisher_session_id.as_u64(),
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
    ) -> Result<(FetchTarget, FetchSource), FetchError> {
        let target = self.resolve_fetch_target(session_id, handler, table, cache_store)?;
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
        cache_store: &TrackCacheStore,
    ) -> Result<FetchTarget, FetchError> {
        match handler.fetch_params() {
            FetchParams::Standalone {
                track_namespace,
                track_name,
                start_location,
                end_location,
            } => {
                let track_key = TrackKey::new(track_namespace, track_name);
                let context = Self::fetch_context(table, cache_store, &track_key, None);
                Ok(FetchTarget {
                    track_key,
                    start_location,
                    end_location,
                    context,
                })
            }
            FetchParams::RelativeJoining {
                joining_request_id,
                joining_start,
            } => self.resolve_joining_target(
                DownstreamRequestKey::new(session_id, joining_request_id),
                JoiningStart::Relative(joining_start),
                handler,
                table,
                cache_store,
            ),
            FetchParams::AbsoluteJoining {
                joining_request_id,
                joining_start,
            } => self.resolve_joining_target(
                DownstreamRequestKey::new(session_id, joining_request_id),
                JoiningStart::Absolute(joining_start),
                handler,
                table,
                cache_store,
            ),
        }
    }

    /// What is known as the FETCH arrives. `told` is the Largest Object the
    /// joined subscription of a Joining FETCH was told.
    fn fetch_context(
        table: &InMemoryLocalPubSubDirectory,
        cache_store: &TrackCacheStore,
        track_key: &TrackKey,
        told: Option<moqt::object::Location>,
    ) -> FetchContext {
        FetchContext {
            // Kept: the track may lose its publishers, and so its Largest
            // Object, while they are asked.
            known_largest: told.max(super::subscribe::largest_known(cache_store, track_key)),
            may_be_behind: Self::may_be_behind(table, track_key),
        }
    }

    fn may_be_behind(table: &InMemoryLocalPubSubDirectory, track_key: &TrackKey) -> bool {
        !table
            .track_state(track_key)
            .is_some_and(|track| track.receives_the_track)
    }

    fn resolve_fetch_source(
        &self,
        target: &FetchTarget,
        cache_store: &TrackCacheStore,
    ) -> Result<FetchSource, FetchError> {
        let start_location = target.start_location;
        let end_location = target.end_location;
        let Some(cache) = cache_store.get(&target.track_key) else {
            tracing::debug!(
                track_namespace = %target.track_key.track_namespace,
                track_name = %target.track_key.track_name,
                "No cached track for fetch"
            );
            return Ok(FetchSource::Upstream);
        };
        match cache.resolve_fetch_range(start_location, end_location, target.context) {
            FetchRangeResolution::Serve { end_location } => {
                return Ok(FetchSource::Cache(CacheTarget {
                    cache,
                    end_location,
                }));
            }
            FetchRangeResolution::InvalidRange => return Err(FetchError::InvalidRange),
            FetchRangeResolution::NoObjects => return Err(FetchError::NoObjects),
            FetchRangeResolution::NotCovered => {}
        };
        tracing::debug!(
            track_namespace = %target.track_key.track_namespace,
            track_name = %target.track_key.track_name,
            start_group_id = start_location.group_id,
            start_object_id = start_location.object_id,
            end_group_id = end_location.group_id,
            end_object_id = end_location.object_id,
            "Cached track cannot serve full fetch range locally"
        );
        Ok(FetchSource::Upstream)
    }

    /// What the cache serves once no publisher gave the range, as it holds it
    /// now. A publisher that failed to answer may hold more of a track the
    /// relay did not receive when the FETCH arrived, so then only a range held
    /// whole is served.
    fn serve_unfetched(
        target: &FetchTarget,
        refusals: &Refusals,
        ctx: &RelayContext,
    ) -> Option<CacheTarget> {
        let cache = ctx.cache_store.get(&target.track_key)?;
        let context = FetchContext {
            may_be_behind: refusals.failed && target.context.may_be_behind,
            ..target.context
        };
        let (start, end) = (target.start_location, target.end_location);
        // What was published while paused is never sent live, so a gap it
        // left would be waited for in vain.
        let resolution = if Self::may_be_behind(&ctx.directory, &target.track_key) {
            cache.resolve_fetch_range(start, end, context)
        } else {
            cache.resolve_unfetched_range(start, end, context)
        };
        match resolution {
            FetchRangeResolution::Serve { end_location } => Some(CacheTarget {
                cache,
                end_location,
            }),
            _ => None,
        }
    }

    /// A FETCH with FILL_TIMEOUT 0 whose range the cache does not cover is
    /// served with the cached objects and the rest reported as unknown
    /// (draft-18 §10.2.5 MUST NOT wait). Only a cache holding an object at
    /// or after the start knows the FETCH_OK End Location; otherwise the
    /// upstream FETCH_OK gives it and no object is waited for.
    fn serve_at_hand(target: &FetchTarget, cache_store: &TrackCacheStore) -> Option<CacheTarget> {
        let cache = cache_store.get(&target.track_key)?;
        let end_location =
            cache.known_end_location(target.start_location, target.end_location, target.context)?;
        Some(CacheTarget {
            cache,
            end_location,
        })
    }

    /// What the cache serves when the fill budget runs out before a publisher
    /// answered. That publisher may hold more of a track the relay did not
    /// receive when the FETCH arrived, and an End Location short of the
    /// request would tell the rest as non-existent.
    fn serve_unanswered(
        target: &FetchTarget,
        cache_store: &TrackCacheStore,
    ) -> Option<CacheTarget> {
        Self::serve_at_hand(target, cache_store).filter(|source| {
            !target.context.may_be_behind || source.end_location == target.end_location
        })
    }

    /// Checks a Joining FETCH in the order the drafts state: the joined
    /// subscription must exist (draft-14 §9.16.2, draft-18 §10.12.2), the
    /// session's draft must permit joining it, and the track must have
    /// objects (INVALID_RANGE).
    fn resolve_joining_target(
        &self,
        key: DownstreamRequestKey,
        joining_start: JoiningStart,
        handler: &dyn FetchHandler,
        table: &InMemoryLocalPubSubDirectory,
        cache_store: &TrackCacheStore,
    ) -> Result<FetchTarget, FetchError> {
        let rejected = |error: JoiningFetchError| {
            if error == JoiningFetchError::NothingPublished {
                tracing::debug!(
                    session_id = key.session_id.as_u64(),
                    subscription_request_id = key.request_id,
                    %error,
                    "Joining fetch rejected"
                );
            } else {
                tracing::warn!(
                    session_id = key.session_id.as_u64(),
                    subscription_request_id = key.request_id,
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
            .joinable_subscription(key)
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

        let context = Self::fetch_context(
            table,
            cache_store,
            &downstream_sub.track_key,
            downstream_sub.joining_location,
        );
        Ok(FetchTarget {
            track_key: downstream_sub.track_key,
            start_location,
            end_location,
            context,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::modules::auth::test_support::RunningRelay;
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
                app_token, connect_client, connect_draft18_client, spawn_draft18_relay,
                spawn_relay_and_connect_client,
            },
            verified_token::VerifiedToken,
        },
        directory::track::SubscriptionInitiator,
        domain::{
            request_key::UpstreamRequestKey, runner_signals::DownstreamRunnerSignals,
            session_peer::SessionPeer, track_key::TrackName,
        },
        test_support::{
            directory_fixtures::{
                NAMESPACE_SUBSCRIBER_SESSION, PUBLISHER_SESSION, active_upstream,
                downstream_publish_context, producer, producer_caching, producer_with,
                register_downstream, standalone_fetch_params, table_with_upstream, track_key,
                upstream_carrying,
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
            relay_harness::FetchSent,
            relay_harness::fixtures::{
                cached_object::{
                    insert_aborted_group, insert_closed_group, open_group, status_object,
                    stream_key, stream_object,
                },
                location,
                subscription::{unknown_track_properties, upstream_subscription_with},
            },
            running_session_workers::RunningSessionWorkers,
            scripted_session::Sent,
            settle, within,
        },
    };
    use moqt::subscribe::{FilterType, SubscribeOption};

    const CATALOG: &[u8] = b"catalog";

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_of_an_ended_subscription_before_publish_done_is_not_unknown() {
        // Arrange: a subscriber is served by a publisher's PUBLISH
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(SessionId::new(1)).await;
        let subscriber = workers.connect(SessionId::new(2)).await;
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
        let publisher = workers.connect(SessionId::new(1)).await;
        let subscriber = workers.connect(SessionId::new(2)).await;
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key(), joining_location),
            delivery_control(true),
        )
        .unwrap();
        table.remove_session(PUBLISHER_SESSION);
        assert!(
            table
                .get_downstream_subscription(DownstreamRequestKey::new(SessionId::new(2), 100))
                .is_none()
        );
        (table, signals)
    }

    async fn handle_joining_fetch(
        table: Arc<InMemoryLocalPubSubDirectory>,
        cache_store: Arc<TrackCacheStore>,
        handler: MockFetchHandler,
    ) {
        let repository = session_repository_with_sessions(
            vec![(
                SessionId::new(2),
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
                SessionId::new(2),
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
            SessionId::new(2),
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
                SessionId::new(2),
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
                SessionId::new(2),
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

    #[tokio::test]
    async fn fetch_goes_first_to_publishers_that_answered_subscribe_newest_first() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("ns"), "track");
        for publisher_session_id in [1, 3].map(SessionId::new) {
            table.register_upstream_subscription(
                track_key.clone(),
                publisher_session_id,
                producer(SubscriptionInitiator::Subscriber),
            );
        }
        let target = Fetch
            .resolve_fetch_target(
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(
                    location(0, 0),
                    location(1, 0),
                )),
                &table,
                &TrackCacheStore::new(),
            )
            .unwrap();

        // Act
        let publishers = Fetch::subscribed_publishers(&table, SessionPeer::Client, &target);

        // Assert
        assert_eq!(publishers, [3, 1].map(SessionId::new));
    }

    #[tokio::test]
    async fn fetch_goes_to_an_unsubscribed_publisher_after_the_subscribed_ones_refuse() {
        // Arrange
        const SUBSCRIBED_PUBLISHER: SessionId = SessionId::new(3);
        const OTHER_PUBLISHER: SessionId = SessionId::new(5);
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = Arc::new(NamespaceRegistry::default());
        for publisher_session_id in [SUBSCRIBED_PUBLISHER, OTHER_PUBLISHER] {
            namespaces.state().publish(
                UpstreamRequestKey::new(publisher_session_id, 0),
                SessionPeer::Client,
                &ns("ns"),
            );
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(
                    location(0, 0),
                    location(1, 0),
                )),
                &table,
                &TrackCacheStore::new(),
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
        const REFUSING_PUBLISHER: SessionId = SessionId::new(5);
        const ANSWERING_PUBLISHER: SessionId = SessionId::new(3);
        let table = InMemoryLocalPubSubDirectory::new();
        let namespaces = Arc::new(NamespaceRegistry::default());
        for publisher_session_id in [ANSWERING_PUBLISHER, REFUSING_PUBLISHER] {
            namespaces.state().publish(
                UpstreamRequestKey::new(publisher_session_id, 0),
                SessionPeer::Client,
                &ns("ns"),
            );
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(
                    location(0, 0),
                    location(1, 0),
                )),
                &table,
                &TrackCacheStore::new(),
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
        errors: Vec<RequestErrorCode>,
        delivered: bool,
        subscriber: RecordedControlMessages,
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
        // The publisher sends the track, so the relay cuts the range itself
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            TrackKey::new(ns("ns"), "track"),
            FETCH_PUBLISHER,
            producer(SubscriptionInitiator::Subscriber),
        );
        handle_fetch_with(table, handler, cache_store, upstream).await
    }

    const FETCH_PUBLISHER: SessionId = SessionId::new(5);

    async fn handle_fetch_with(
        table: InMemoryLocalPubSubDirectory,
        handler: MockFetchHandler,
        cache_store: Arc<TrackCacheStore>,
        upstream: FetchAnswer,
    ) -> HandledFetch {
        const SUBSCRIBER: SessionId = SessionId::new(2);
        let namespaces = Arc::new(NamespaceRegistry::default());
        namespaces.state().publish(
            UpstreamRequestKey::new(FETCH_PUBLISHER, 0),
            SessionPeer::Client,
            &ns("ns"),
        );
        let (publisher, recorded) = recorded_session_answering_fetch(upstream);
        let subscriber_recorded = RecordedControlMessages::default();
        let repository = session_repository_with_sessions(
            vec![
                (FETCH_PUBLISHER, publisher),
                (
                    SUBSCRIBER,
                    Box::new(MockUpstreamSession::new(subscriber_recorded.clone())),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let oks = handler.oks.clone();
        let errors = handler.errors.clone();
        let running_fetches = Arc::new(RunningFetches::default());
        Fetch
            .handle(
                &RelayContext {
                    directory: Arc::new(table),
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
        let errors = errors.lock().unwrap().clone();
        HandledFetch {
            oks,
            errors,
            delivered,
            subscriber: subscriber_recorded,
            upstream: recorded,
        }
    }

    /// A draft-18 FETCH of {0,0} to {2,0} with a 50 ms FILL_TIMEOUT, to a
    /// publisher that never answers the upstream FETCH.
    async fn handle_unanswered_upstream_fetch(cache_store: Arc<TrackCacheStore>) -> HandledFetch {
        handle_fetch(brief_draft18_fetch(), cache_store, FetchAnswer::Never).await
    }

    fn brief_draft18_fetch() -> MockFetchHandler {
        MockFetchHandler {
            fill_timeout: Some(Duration::from_millis(50)),
            marks_unknown_ranges: true,
            ..MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), location(2, 0)))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_upstream_fetch_is_served_from_the_cache_at_the_fill_timeout() {
        // Arrange: a publisher reported {2,0}; only group 0 is cached
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        insert_closed_group(&cache, 0, &[0]);
        cache.note_largest(location(2, 0));

        // Act
        let handled = handle_unanswered_upstream_fetch(cache_store).await;

        // Assert: draft-18 §10.2.5, the budget covers the wait for FETCH_OK,
        // and what the cache lacks is marked unknown, not skipped
        assert_eq!(handled.upstream.fetch_fill_timeouts().len(), 1);
        assert_eq!(handled.oks, vec![location(2, 1)]);
        assert!(handled.errors.is_empty(), "{:?}", handled.errors);
        let response = handled.subscriber.fetch_response().await;
        assert!(
            matches!(
                response.as_slice(),
                [FetchSent::Object(object), FetchSent::UnknownRange(last), FetchSent::Closed]
                    if object.location == location(0, 0) && *last == location(2, 0)
            ),
            "{response:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_upstream_fetch_of_a_track_not_received_times_out() {
        // Arrange: the relay does not receive the track, so the publisher may
        // hold objects past the cached {0,0}
        let cache_store = Arc::new(TrackCacheStore::new());
        insert_closed_group(
            &cache_store.get_or_create(&TrackKey::new(ns("ns"), "track")),
            0,
            &[0],
        );

        // Act
        let handled = handle_fetch_with(
            InMemoryLocalPubSubDirectory::new(),
            brief_draft18_fetch(),
            cache_store,
            FetchAnswer::Never,
        )
        .await;

        // Assert
        assert_eq!(handled.upstream.fetch_fill_timeouts().len(), 1);
        assert!(handled.oks.is_empty(), "{:?}", handled.oks);
        assert_eq!(handled.errors, vec![RequestErrorCode::Timeout]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_upstream_fetch_times_out_when_nothing_is_cached() {
        // Act
        let handled = handle_unanswered_upstream_fetch(Arc::new(TrackCacheStore::new())).await;

        // Assert
        assert_eq!(handled.upstream.fetch_fill_timeouts().len(), 1);
        assert!(handled.oks.is_empty());
        assert_eq!(handled.errors, vec![RequestErrorCode::Timeout]);
        assert!(!handled.delivered);
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_fill_budget_refuses_a_gap_that_only_a_reset_could_report() {
        // Arrange: {0,1} is missing between objects of its group
        let cache_store = Arc::new(TrackCacheStore::new());
        insert_closed_group(
            &cache_store.get_or_create(&TrackKey::new(ns("ns"), "track")),
            0,
            &[0, 2],
        );

        // Act
        let handled = handle_unanswered_upstream_fetch(cache_store).await;

        // Assert
        assert_eq!(handled.upstream.fetch_fill_timeouts().len(), 1);
        assert!(handled.oks.is_empty(), "{:?}", handled.oks);
        assert_eq!(handled.errors, vec![RequestErrorCode::Timeout]);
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

    #[tokio::test]
    async fn a_zero_fill_timeout_refuses_a_gap_that_only_a_reset_could_report() {
        // Arrange: draft-18; {0,1} is missing between objects of its group
        let cache_store = Arc::new(TrackCacheStore::new());
        insert_closed_group(
            &cache_store.get_or_create(&TrackKey::new(ns("ns"), "track")),
            0,
            &[0, 2],
        );
        let handler = MockFetchHandler {
            fill_timeout: Some(Duration::ZERO),
            marks_unknown_ranges: true,
            ..MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), location(0, 3)))
        };
        let errors = handler.errors.clone();

        // Act
        Fetch
            .handle(
                &RelayContext {
                    cache_store,
                    ..RelayContext::for_test(
                        session_repository_with_sessions(vec![], VerifiedToken::full_access())
                            .await,
                    )
                },
                SessionId::new(2),
                Box::new(handler),
                &Arc::new(RunningFetches::default()),
            )
            .await;

        // Assert
        assert_eq!(*errors.lock().unwrap(), vec![RequestErrorCode::Timeout]);
    }

    #[tokio::test]
    async fn a_zero_fill_timeout_serves_a_gap_that_a_marker_can_report() {
        // Arrange: draft-18; group 1 is missing, and group 1 of the second
        // track begins with a status object, which the response does not carry
        let mut handled = Vec::new();
        for status_in_group_1 in [false, true] {
            let cache_store = Arc::new(TrackCacheStore::new());
            let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
            insert_closed_group(&cache, 0, &[0]);
            if status_in_group_1 {
                let group = cache.open_subgroup(stream_key(1));
                let _ = group.insert(status_object(
                    1,
                    0,
                    moqt::object::ObjectStatus::DoesNotExist,
                ));
                let _ = group.insert(stream_object(1, 2));
                group.finish();
            } else {
                insert_closed_group(&cache, 2, &[0]);
            }
            let handler = MockFetchHandler {
                fill_timeout: Some(Duration::ZERO),
                marks_unknown_ranges: true,
                ..MockFetchHandler::fetching(standalone_fetch_params(
                    location(0, 0),
                    location(2, 3),
                ))
            };

            // Act
            handled.push(handle_fetch(handler, cache_store, FetchAnswer::Never).await);
        }

        // Assert
        assert_eq!(handled[0].oks, vec![location(2, 1)]);
        assert_eq!(handled[1].oks, vec![location(1, 3)]);
    }

    #[test]
    fn the_known_end_covers_what_the_joined_subscription_was_told() {
        // Arrange: the cache forgot what the subscription was told
        let target = FetchTarget {
            track_key: TrackKey::new(ns("ns"), "track"),
            start_location: location(0, 0),
            end_location: location(1, 0),
            context: FetchContext {
                known_largest: Some(location(0, 5)),
                may_be_behind: false,
            },
        };

        // Act
        let known_end = target.known_end(&TrackCacheStore::new());

        // Assert
        assert_eq!(known_end, Some(LocationCursor::after(location(0, 5))));
    }

    #[tokio::test]
    async fn a_zero_fill_timeout_asks_upstream_when_nothing_of_the_range_is_cached() {
        // Arrange: a publisher reported {2,0}; only group 0 is cached
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        insert_closed_group(&cache, 0, &[0]);
        cache.note_largest(location(2, 0));
        let handler = MockFetchHandler {
            fill_timeout: Some(Duration::ZERO),
            ..MockFetchHandler::fetching(standalone_fetch_params(location(1, 0), location(2, 1)))
        };

        // Act
        let handled = handle_fetch(handler, cache_store, FetchAnswer::FetchOk).await;

        // Assert
        assert_eq!(handled.upstream.fetch_fill_timeouts().len(), 1);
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            FetchSource::Upstream => {
                assert_eq!(target.track_key, TrackKey::new(ns("ns"), "track"));
                assert_eq!(target.start_location, start);
                assert_eq!(target.end_location, end);
            }
            FetchSource::Cache(_) => panic!("expected upstream fetch"),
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        assert!(matches!(source, FetchSource::Upstream));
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        assert!(matches!(source, FetchSource::Upstream));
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            FetchSource::Upstream => {
                assert_eq!(target.start_location, start);
                assert_eq!(target.end_location, end);
            }
            FetchSource::Cache(_) => {
                panic!("leading cache gaps must be forwarded upstream")
            }
        }
    }

    #[tokio::test]
    async fn fetch_source_clamps_standalone_end_when_request_exceeds_largest() {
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(start, requested_end)),
                &table_with_upstream(SubscriptionInitiator::Subscriber).0,
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            FetchSource::Cache(resolved) => {
                assert_eq!(resolved.end_location, location(0, 3));
            }
            FetchSource::Upstream => {
                panic!("covered fetch range should be served locally with clamped end")
            }
        }
    }

    #[tokio::test]
    async fn fetch_source_rejects_standalone_start_after_largest_as_invalid_range() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g0 = open_group(&cache, 0, &[0]);
        cache.begin_live_ingest();

        // Act
        let result = Fetch.resolve_target_and_source(
            SessionId::new(2),
            &MockFetchHandler::fetching(standalone_fetch_params(location(0, 1), location(0, 2))),
            &table_with_upstream(SubscriptionInitiator::Subscriber).0,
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
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&track_key());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_caching(
                ProducerState {
                    subscription: upstream_subscription_with(0, |subscription| {
                        subscription.content_exists = moqt::object::ContentExists::True {
                            location: location(1, 3),
                        };
                    }),
                    ..active_upstream(SubscriptionInitiator::Subscriber)
                },
                cache.clone(),
            ),
        );
        insert_closed_group(&cache, 0, &[0]);
        cache.begin_live_ingest();

        // Act
        let result = Fetch.resolve_target_and_source(
            SessionId::new(2),
            &MockFetchHandler::fetching(standalone_fetch_params(location(1, 0), location(1, 4))),
            &table,
            &cache_store,
        );

        // Assert: the start is not after the Largest Object, so no INVALID_RANGE (draft-14 §9.16.3, draft-18 §10.12.3)
        assert!(matches!(result, Ok((_, FetchSource::Upstream))));
    }

    #[test]
    fn fetch_source_rejects_standalone_covered_empty_range_as_no_objects() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "track");
        let cache = cache_store.get_or_create(&track_key);
        let _open_g0 = open_group(&cache, 0, &[0]);
        cache.insert_fetch_known_range(location(1, 0), location(1, 0));
        let _open_g2 = open_group(&cache, 2, &[0]);

        // Act
        let result = Fetch.resolve_target_and_source(
            SessionId::new(2),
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
                SessionId::new(2),
                &MockFetchHandler::fetching(standalone_fetch_params(start, end)),
                &InMemoryLocalPubSubDirectory::new(),
                &cache_store,
            )
            .unwrap();

        // Assert
        match source {
            FetchSource::Cache(resolved) => {
                assert_eq!(target.start_location, start);
                assert_eq!(resolved.end_location, end);
            }
            FetchSource::Upstream => {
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
        cache.publisher_started(SessionId::new(1), cached);
        cache.publisher_stopped(SessionId::new(1));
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
                SessionId::new(2),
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
        for publisher in [1, 3] {
            table.register_upstream_subscription(
                TrackKey::new(ns("ns"), "track"),
                SessionId::new(publisher),
                producer_with(upstream_carrying(unknown_track_properties(publisher))),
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
            SessionId::new(1),
            &MockFetchHandler::fetching(relative_joining_fetch_params(999)),
            &table,
            &TrackCacheStore::new(),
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(key, None),
            delivery_control(true),
        );

        // Act
        let result = Fetch.resolve_fetch_target(
            SessionId::new(2),
            &MockFetchHandler::fetching(relative_joining_fetch_params(100)),
            &table,
            &TrackCacheStore::new(),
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
            SessionId::new(2),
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
        let result = Fetch.resolve_fetch_target(
            SessionId::new(2),
            &draft18_joining_fetch(),
            &table,
            &TrackCacheStore::new(),
        );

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
            .resolve_fetch_target(
                SessionId::new(2),
                &draft18_joining_fetch(),
                &table,
                &TrackCacheStore::new(),
            )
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
        let result = Fetch.resolve_fetch_target(
            SessionId::new(2),
            &draft18_joining_fetch(),
            &table,
            &TrackCacheStore::new(),
        );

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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(key, Some(largest)),
            delivery_control(true),
        );

        // Act
        let target = Fetch
            .resolve_fetch_target(
                SessionId::new(2),
                &MockFetchHandler::fetching(relative_joining_fetch_params(100)),
                &table,
                &TrackCacheStore::new(),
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(1, 1))),
            delivery_control(true),
        );
        let _open_g1 = open_group(&cache, 1, &[0, 1]);

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                SessionId::new(2),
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
            FetchSource::Upstream => {
                assert_eq!(target.track_key, TrackKey::new(ns("ns"), "track"));
                assert_eq!(target.start_location, location(0, 0));
                assert_eq!(target.end_location, location(1, 2));
            }
            FetchSource::Cache(_) => {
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(2, 3))),
            delivery_control(true),
        );

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                SessionId::new(2),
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
            FetchSource::Upstream => {
                assert_eq!(target.start_location, location(1, 0));
                assert_eq!(target.end_location, location(2, 4));
            }
            FetchSource::Cache(_) => panic!("cold cache must forward upstream"),
        }
    }

    #[tokio::test]
    async fn relative_joining_start_saturates_at_group_zero() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let (table, upstream_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(1, 1))),
            delivery_control(true),
        );

        // Act
        let (target, source) = Fetch
            .resolve_target_and_source(
                SessionId::new(2),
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
            FetchSource::Upstream => {
                assert_eq!(target.start_location, location(0, 0));
                assert_eq!(target.end_location, location(1, 2));
            }
            FetchSource::Cache(_) => panic!("cold cache must forward upstream"),
        }
    }

    #[tokio::test]
    async fn fetch_source_rejects_absolute_joining_start_after_largest_without_cache() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let (table, upstream_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(1, 1))),
            delivery_control(true),
        );

        // Act
        let result = Fetch.resolve_target_and_source(
            SessionId::new(2),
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
        let FetchSource::Cache(CacheTarget {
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
