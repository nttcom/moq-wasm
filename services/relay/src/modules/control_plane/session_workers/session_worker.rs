use moqt::RequestErrorCode;
use std::sync::Arc;
use std::time::Duration;

use moqt::object::ContentExists;
use tokio::sync::mpsc;
use tracing::{Instrument, Span};

use super::{
    pending_subscribes::{FollowUp, HeldRequest, Pending, PendingSubscribes},
    session_cleanup::cleanup_session,
    session_event_span::session_event_span,
};
use crate::logging::{link_span, relay_hostname};
use crate::modules::{
    auth::{
        anonymous_root::{scope_anonymous_root_prefix, scope_anonymous_root_subscription},
        request_gate::{authorize_request, reject_unauthorized},
        token_refresh::refresh_token,
        verified_token::VerifiedToken,
    },
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            drain_release::ReleaseUnwatchedPublishes,
            fetch::Fetch,
            go_away::GoAway,
            malformed_track::MalformedTrackCleanup,
            new_group_request::NewGroupRequest,
            publish::Publish,
            publish_namespace::PublishNamespace,
            publish_namespace_cancel::PublishNamespaceCancel,
            publish_namespace_done::PublishNamespaceDone,
            session_peer,
            subscribe::{Subscribe, SubscribeStep, WaitEnd},
            subscribe_namespace::SubscribeNameSpace,
            subscribe_update::{SubscribeUpdate, UpdateVerdict},
            track_status::TrackStatus,
            unsubscribe::Unsubscribe,
            unsubscribe_namespace::UnsubscribeNamespace,
            upstream_forward::UpstreamForward,
            upstream_publish_done::UpstreamPublishDone,
        },
    },
    data_plane::ingress::ingest_task::UpstreamEnd,
    domain::{
        publish_done_reason::PublishDoneReason,
        request_key::{DownstreamRequestKey, UpstreamRequestKey},
        session_id::SessionId,
        track_key::TrackKey,
    },
    session::{
        Session,
        handler::{
            fetch::FetchHandler, subscribe_update::SubscribeUpdateHandler,
            track_status::TrackStatusHandler,
        },
        moqt_session_event::MoqtSessionEvent,
        running_fetches::RunningFetches,
        session_event::SessionEvent,
    },
};

enum SubscriptionRequest {
    FollowUp(FollowUp),
    Unsubscribe { request_id: u64, span: Span },
}

impl SubscriptionRequest {
    fn subscription_request_id(&self) -> Option<u64> {
        match self {
            Self::FollowUp(follow_up) => follow_up.subscribe_request_id(),
            Self::Unsubscribe { request_id, .. } => Some(*request_id),
        }
    }
}

pub(super) struct SessionWorker {
    session_id: SessionId,
    session_span: Span,
    ctx: RelayContext,
    pending_subscribes: PendingSubscribes,
    held_subscription_requests: Vec<SubscriptionRequest>,
    running_fetches: Arc<RunningFetches>,
}

impl SessionWorker {
    pub(super) async fn run(
        session_id: SessionId,
        mut mailbox_receiver: mpsc::UnboundedReceiver<SessionEvent>,
        ctx: RelayContext,
    ) -> SessionId {
        let (session, session_span) = {
            let repo = ctx.forwarder.repository.lock().await;
            (repo.session(session_id), repo.session_span(session_id))
        };
        // The entry is inserted before SessionAdded is sent and removed only
        // by this worker's terminal cleanup.
        let session: Arc<dyn Session> = session
            .unwrap_or_else(|| unreachable!("worker started for a session not in the repository"));
        let session_span = session_span
            .unwrap_or_else(|| unreachable!("worker started for a session without a span"));
        let mut worker = Self {
            session_id,
            session_span,
            ctx,
            pending_subscribes: PendingSubscribes::default(),
            held_subscription_requests: Vec::new(),
            running_fetches: Arc::new(RunningFetches::default()),
        };

        loop {
            tokio::select! {
                biased;
                event = mailbox_receiver.recv() => {
                    let Some(event) = event else { break };
                    worker.handle_relay_event(event).await;
                }
                Some((pending, end)) = worker.pending_subscribes.next_wait_end(session_id) => {
                    worker.resume_subscribe(pending, end).await;
                }
                received = session.receive_moqt_session_event() => match received {
                    Ok(event) => {
                        let is_terminal = matches!(
                            event,
                            MoqtSessionEvent::Disconnected() | MoqtSessionEvent::ProtocolViolation()
                        );
                        worker.handle_moqt_event(event).await;
                        if is_terminal {
                            break;
                        }
                    }
                    Err(error) => {
                        worker.session_span.in_scope(|| {
                            tracing::warn!(
                                session_id = session_id.as_u64(),
                                %error,
                                "session event stream ended without a close; cleaning up"
                            );
                        });
                        let session_span = worker.session_span.clone();
                        worker.leave().instrument(session_span).await;
                        break;
                    }
                },
            }
        }
        worker.cancel_pending_subscribes().await;
        worker.running_fetches.cancel_all();

        session_id
    }

    async fn leave(&mut self) {
        self.cancel_pending_subscribes().await;
        self.running_fetches.cancel_all();
        cleanup_session(self.session_id, &self.ctx).await;
    }

    async fn cancel_pending_subscribes(&mut self) {
        for pending in self.pending_subscribes.take_all() {
            // An unanswered update only has its demand to drop.
            if let HeldRequest::Subscribe(subscribe) = pending.held {
                subscribe.cancel(&self.ctx).instrument(pending.span).await;
            }
        }
    }

    async fn resume_subscribe(&mut self, pending: Pending, end: WaitEnd) {
        let Pending {
            held,
            span,
            follow_ups,
            ..
        } = pending;
        match held {
            HeldRequest::Subscribe(subscribe) => {
                let step = Subscribe
                    .resume(&self.ctx, self.session_id, subscribe, end)
                    .instrument(span.clone())
                    .await;
                self.settle_subscribe(step, span, follow_ups).await;
            }
            HeldRequest::Update(handler, update) => {
                let verdict = span.in_scope(|| {
                    SubscribeUpdate.answer(
                        DownstreamRequestKey::new(
                            self.session_id,
                            handler.subscription_request_id(),
                        ),
                        &self.ctx.directory,
                        &self.ctx.cache_store,
                        handler.as_ref(),
                        update,
                    )
                });
                if let UpdateVerdict::EndSubscription(end) = verdict {
                    self.end_downstream(handler.subscription_request_id(), Some(end), span)
                        .await;
                }
                self.handle_follow_ups(follow_ups).await;
            }
        }
    }

    async fn settle_subscribe(
        &mut self,
        step: SubscribeStep,
        span: Span,
        follow_ups: Vec<FollowUp>,
    ) {
        match step {
            SubscribeStep::Waiting(subscribe, wait) => {
                self.pending_subscribes.wait(
                    HeldRequest::Subscribe(subscribe),
                    wait,
                    span,
                    follow_ups,
                );
            }
            SubscribeStep::Answered => self.handle_follow_ups(follow_ups).await,
        }
    }

    async fn handle_follow_ups(&mut self, follow_ups: Vec<FollowUp>) {
        for follow_up in follow_ups {
            self.follow_up(follow_up).await;
        }
    }

    async fn follow_up(&mut self, follow_up: FollowUp) {
        // An update ahead of it may have just started to wait.
        let Some(follow_up) = self.pending_subscribes.hold(follow_up) else {
            return;
        };
        match follow_up {
            FollowUp::JoiningFetch(handler, span) => self.fetch(handler, span).await,
            FollowUp::Update(handler, span) => self.subscribe_update(handler, span).await,
        }
    }

    // PUBLISH_OK and the subscriber's next request reach different tasks.
    fn must_hold(&self, request: &SubscriptionRequest) -> bool {
        let Some(request_id) = request.subscription_request_id() else {
            return false;
        };
        if let SubscriptionRequest::FollowUp(FollowUp::JoiningFetch(handler, _)) = request
            && request_id % 2 == handler.request_id() % 2
        {
            // The subscriber's own SUBSCRIBE: a PUBLISH of this relay takes a
            // Request ID of the other parity (draft-14 §9.1, draft-18 §10.1).
            return false;
        }
        self.held_subscription_requests
            .iter()
            .any(|held| held.subscription_request_id() == Some(request_id))
            || (self
                .ctx
                .directory
                .joinable_subscription(DownstreamRequestKey::new(self.session_id, request_id))
                .is_none()
                && self
                    .ctx
                    .directory
                    .has_forwarded_publish_in_flight(self.session_id))
    }

    async fn follow_up_or_hold(&mut self, follow_up: FollowUp) {
        if let Some(follow_up) = self.pending_subscribes.hold(follow_up) {
            self.subscription_request(SubscriptionRequest::FollowUp(follow_up))
                .await;
        }
    }

    async fn subscription_request(&mut self, request: SubscriptionRequest) {
        if self.must_hold(&request) {
            self.held_subscription_requests.push(request);
            return;
        }
        match request {
            SubscriptionRequest::FollowUp(follow_up) => self.follow_up(follow_up).await,
            SubscriptionRequest::Unsubscribe { request_id, span } => {
                let update = self.pending_subscribes.take_update(request_id);
                self.end_downstream(request_id, None, span).await;
                if let Some(update) = update {
                    self.handle_follow_ups(update.follow_ups).await;
                }
            }
        }
    }

    async fn end_downstream(&self, request_id: u64, end: Option<PublishDoneReason>, span: Span) {
        let key = DownstreamRequestKey::new(self.session_id, request_id);
        Unsubscribe {}
            .handle(&self.ctx, key, end)
            .instrument(span)
            .await;
    }

    async fn handle_relay_event(&mut self, event: SessionEvent) {
        let session_id = self.session_id;
        match event {
            SessionEvent::MalformedTrackDetected(track_key) => {
                let event_span = tracing::info_span!(
                    parent: None,
                    "relay.malformed_track_detected",
                    session_id = %session_id,
                    relay_hostname = relay_hostname(),
                    track_namespace = %track_key.track_namespace, track_name = %track_key.track_name,
                );
                link_span(&event_span, &self.session_span);
                MalformedTrackCleanup {}
                    .handle(&self.ctx, &track_key)
                    .instrument(event_span)
                    .await;
            }
            SessionEvent::UpstreamForwardChanged(track_key) => {
                UpstreamForward
                    .handle(
                        session_id,
                        &track_key,
                        &self.ctx.directory,
                        &self.ctx.forwarder,
                    )
                    .instrument(self.session_span.clone())
                    .await;
            }
            SessionEvent::ReleaseUnwatchedPublishes => {
                ReleaseUnwatchedPublishes
                    .handle(&self.ctx, session_id)
                    .instrument(self.session_span.clone())
                    .await;
            }
            SessionEvent::DownstreamSubscriptionEnded { request_id } => {
                let event_span = tracing::info_span!(
                    parent: None,
                    "relay.downstream_subscription_ended",
                    session_id = %session_id,
                    relay_hostname = relay_hostname(),
                    request_id,
                );
                link_span(&event_span, &self.session_span);
                self.end_downstream(request_id, None, event_span).await;
            }
            SessionEvent::ForwardedPublishEnded => {
                for request in std::mem::take(&mut self.held_subscription_requests) {
                    self.subscription_request(request).await;
                }
            }
            SessionEvent::UpstreamSubscriptionDrained { request_id, reason } => {
                let event_span = tracing::info_span!(
                    parent: None,
                    "relay.upstream_subscription_drained",
                    session_id = %session_id,
                    relay_hostname = relay_hostname(),
                    request_id,
                );
                link_span(&event_span, &self.session_span);
                UpstreamPublishDone
                    .finish(
                        &self.ctx,
                        UpstreamRequestKey::new(session_id, request_id),
                        reason,
                    )
                    .instrument(event_span)
                    .await;
            }
            SessionEvent::ProtocolViolationDetected { reason } => {
                let repository = self.ctx.forwarder.repository.lock().await;
                self.session_span
                    .in_scope(|| repository.close_with_protocol_violation(session_id, &reason));
            }
        }
    }

    /// Ends the wait of the relay's upstream SUBSCRIBE of the track to this
    /// session whose place the PUBLISH took, whether the PUBLISH was
    /// accepted or refused (draft-18 §5.1).
    fn publish_handled(&self, track_key: &TrackKey) {
        self.ctx
            .directory
            .publish_handled(&self.ctx.cache_store, self.session_id, track_key);
    }

    async fn handle_moqt_event(&mut self, event: MoqtSessionEvent) {
        let session_id = self.session_id;
        let session_span = self.session_span.clone();
        let ctx = &self.ctx;
        let verified_token = ctx
            .forwarder
            .repository
            .lock()
            .await
            .verified_token(session_id);
        let verified_token = verified_token.as_deref();
        let event = scope_anonymous_root_subscription(verified_token, event);
        let event_span = session_event_span(session_id, &session_span, verified_token, &event);
        event_span.in_scope(|| tracing::debug!("Received session event"));
        let published_track = published_track(&event);
        if let Err(denied) = authorize_request(verified_token, &event) {
            let reject_span = tracing::info_span!(
                parent: &event_span,
                "relay.session.unauthorized_request",
                error_reason = denied.reason,
            );
            reject_unauthorized(event, denied)
                .instrument(reject_span)
                .await;
            if let Some(track_key) = published_track {
                self.publish_handled(&track_key);
            }
            return;
        }

        match event {
            MoqtSessionEvent::PublishNamespace(handler) => {
                PublishNamespace {}
                    .handle(&self.ctx, session_id, handler.as_ref())
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::PublishNamespaceDone(handler) => {
                PublishNamespaceDone {}
                    .handle(&self.ctx, session_id, &handler)
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::SubscribeNamespace(handler) => {
                SubscribeNameSpace {}
                    .handle(&self.ctx, session_id, handler.as_ref())
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::SubscribeNamespaceUpdate(handler) => {
                SubscribeNameSpace {}
                    .handle_update(&self.ctx, session_id, handler.as_ref())
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::UnsubscribeNamespace(handler) => {
                UnsubscribeNamespace {}
                    .handle(
                        &self.ctx,
                        session_id,
                        &scope_anonymous_root_prefix(
                            verified_token,
                            &handler.track_namespace_prefix,
                        ),
                        handler.interest,
                        handler.request_id,
                    )
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::Publish(handler) => {
                Publish {}
                    .handle(&self.ctx, session_id, handler)
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::Subscribe(handler) => {
                let step = Subscribe
                    .begin(ctx, session_id, handler)
                    .instrument(event_span.clone())
                    .await;
                self.settle_subscribe(step, event_span, Vec::new()).await;
            }
            MoqtSessionEvent::Unsubscribe { request_id } => {
                match self.pending_subscribes.take_subscribe(request_id) {
                    Some(Pending {
                        held: HeldRequest::Subscribe(subscribe),
                        follow_ups,
                        ..
                    }) => {
                        event_span.in_scope(|| {
                            tracing::debug!(
                                session_id = session_id.as_u64(),
                                request_id,
                                "pending SUBSCRIBE cancelled"
                            );
                        });
                        subscribe.cancel(&self.ctx).instrument(event_span).await;
                        self.handle_follow_ups(follow_ups).await;
                    }
                    _ => {
                        self.subscription_request(SubscriptionRequest::Unsubscribe {
                            request_id,
                            span: event_span,
                        })
                        .await;
                    }
                }
            }
            MoqtSessionEvent::Fetch(handler) => {
                self.follow_up_or_hold(FollowUp::JoiningFetch(handler, event_span))
                    .await;
            }
            MoqtSessionEvent::TrackStatus(handler) if handler.authorization_tokens().is_empty() => {
                TrackStatus {}
                    .handle(ctx.directory.as_ref(), &ctx.cache_store, handler.as_ref())
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::TrackStatus(handler) => {
                self.refresh_token(verified_token, handler.as_ref())
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::SubscribeUpdate(handler) => {
                self.follow_up_or_hold(FollowUp::Update(handler, event_span))
                    .await;
            }
            MoqtSessionEvent::PublishDone {
                request_id,
                reason,
                stream_count,
            } => {
                UpstreamPublishDone
                    .handle(
                        ctx,
                        UpstreamRequestKey::new(session_id, request_id),
                        UpstreamEnd {
                            reason,
                            stream_count,
                        },
                    )
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::GoAway(..) => {
                GoAway.handle(ctx, session_id).instrument(event_span).await;
            }
            MoqtSessionEvent::PublishBlocked(..) => {
                // §6.1: a downstream SUBSCRIBE for the track still reaches it
                // through an upstream SUBSCRIBE.
                event_span.in_scope(|| {
                    tracing::info!(
                        session_id = session_id.as_u64(),
                        "upstream peer sends no PUBLISH for the track"
                    );
                });
            }
            MoqtSessionEvent::PublishNamespaceCancel(handler) => {
                PublishNamespaceCancel {}
                    .handle(ctx, session_id, &handler)
                    .instrument(event_span)
                    .await;
            }
            MoqtSessionEvent::FetchCancel { request_id } => {
                let cancelled_running = self.running_fetches.cancel(request_id);
                let held = self.held_subscription_requests.len();
                self.held_subscription_requests.retain(|request| {
                    !matches!(request, SubscriptionRequest::FollowUp(FollowUp::JoiningFetch(handler, _))
                        if handler.request_id() == request_id)
                });
                let cancelled_held = self.pending_subscribes.cancel_joining_fetch(request_id)
                    || self.held_subscription_requests.len() < held;
                event_span.in_scope(|| {
                    if cancelled_running || cancelled_held {
                        tracing::debug!(
                            session_id = session_id.as_u64(),
                            request_id,
                            "FETCH cancelled"
                        );
                    } else {
                        tracing::debug!(
                            session_id = session_id.as_u64(),
                            request_id,
                            "FETCH_CANCEL for an unknown or finished FETCH"
                        );
                    }
                });
            }
            MoqtSessionEvent::Disconnected() | MoqtSessionEvent::ProtocolViolation() => {
                event_span.in_scope(|| {
                    if matches!(event, MoqtSessionEvent::Disconnected()) {
                        tracing::info!(session_id = session_id.as_u64(), "session disconnected");
                    } else {
                        tracing::info!(
                            session_id = session_id.as_u64(),
                            "session closed for a protocol violation"
                        );
                    }
                });
                self.leave().instrument(event_span).await;
            }
        }
        if let Some(track_key) = published_track {
            self.publish_handled(&track_key);
        }
    }

    async fn fetch(&self, handler: Box<dyn FetchHandler>, span: Span) {
        Fetch
            .handle(&self.ctx, self.session_id, handler, &self.running_fetches)
            .instrument(span)
            .await;
    }

    async fn subscribe_update(
        &mut self,
        handler: Box<dyn SubscribeUpdateHandler>,
        event_span: Span,
    ) {
        let session_id = self.session_id;
        let ctx = &self.ctx;
        let requester = session_peer(session_id, &ctx.forwarder).await;
        let key = DownstreamRequestKey::new(session_id, handler.subscription_request_id());
        let verdict = event_span.in_scope(|| {
            SubscribeUpdate.handle(
                key,
                requester,
                &ctx.directory,
                &ctx.cache_store,
                handler.as_ref(),
            )
        });
        match verdict {
            UpdateVerdict::Done => {
                self.request_new_group(handler.as_ref(), event_span).await;
            }
            UpdateVerdict::AwaitResume(update, wait) => {
                self.request_new_group(handler.as_ref(), event_span.clone())
                    .await;
                self.pending_subscribes.wait(
                    HeldRequest::Update(handler, update),
                    wait,
                    event_span,
                    Vec::new(),
                );
            }
            UpdateVerdict::EndSubscription(end) => {
                self.end_downstream(handler.subscription_request_id(), Some(end), event_span)
                    .await;
            }
            UpdateVerdict::CloseSession(reason) => {
                let repository = ctx.forwarder.repository.lock().await;
                event_span
                    .in_scope(|| repository.close_with_protocol_violation(session_id, reason));
            }
        }
    }

    async fn request_new_group(&self, handler: &dyn SubscribeUpdateHandler, span: Span) {
        let requested =
            handler
                .new_group_request()
                .zip(
                    self.ctx
                        .directory
                        .get_downstream_subscription(DownstreamRequestKey::new(
                            self.session_id,
                            handler.subscription_request_id(),
                        )),
                );
        if let Some((new_group_request, subscription)) = requested {
            NewGroupRequest
                .handle(
                    &self.ctx,
                    self.session_id,
                    &subscription.track_key,
                    new_group_request,
                )
                .instrument(span)
                .await;
        }
    }

    async fn refresh_token(
        &self,
        current: Option<&VerifiedToken>,
        handler: &dyn TrackStatusHandler,
    ) {
        let refreshed = refresh_token(
            self.ctx.token_verifier.as_ref(),
            current,
            handler.authorization_tokens(),
        )
        .await;
        let response = match refreshed {
            Ok(token) => {
                let replaced = self
                    .ctx
                    .forwarder
                    .repository
                    .lock()
                    .await
                    .replace_verified_token(self.session_id, token);
                match replaced {
                    Some(token) => {
                        tracing::info!(
                            expires_at = ?token.expires_at,
                            "authorization token refreshed"
                        );
                        handler
                            .ok(
                                Duration::ZERO,
                                ContentExists::False,
                                moqt::TrackProperties::default(),
                            )
                            .await
                    }
                    None => {
                        handler
                            .error(
                                RequestErrorCode::InternalError,
                                "session not found".to_string(),
                            )
                            .await
                    }
                }
            }
            Err(rejected) => {
                tracing::warn!(
                    error_code = ?rejected.code,
                    error_reason = %rejected.reason,
                    "authorization token refresh rejected"
                );
                handler.error(rejected.code, rejected.reason).await
            }
        };
        if let Err(error) = response {
            tracing::warn!(?error, "failed to answer TRACK_STATUS");
        }
    }
}

fn published_track(event: &MoqtSessionEvent) -> Option<TrackKey> {
    match event {
        MoqtSessionEvent::Publish(handler) => Some(TrackKey::new(
            handler.track_namespace().clone(),
            handler.track_name().clone(),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use moqt::{
        RequestErrorCode, Session, SessionEvent, Subscription,
        namespace::NamespaceInterest,
        object::Location,
        publish::PublishDoneCode,
        subscribe::{FilterType, SubscribeOption},
    };

    use crate::modules::domain::session_id::SessionId;
    use crate::modules::domain::track_key::{TrackKey, TrackName};
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::test_support::{
            RunningRelay, app_token, connect_client, spawn_relay_and_connect_client,
        },
        domain::request_key::DownstreamRequestKey,
        test_support::{
            mock_session::{MockSubscribeUpdateHandler, UpdateDraft},
            relay_clients::{
                NAMESPACE, TRACK, TrackPublisher, next_event, publish_namespace,
                subscribe_namespace, subscribe_track,
            },
            relay_harness::fixtures::cached_object::insert_closed_group,
            running_session_workers::RunningSessionWorkers,
            scripted_session::{PublishAnswer, ScriptedPeer, Sent},
            settle,
            track_steps::TrackStep,
        },
    };

    fn from_group_1() -> SubscribeOption {
        SubscribeOption {
            filter_type: FilterType::AbsoluteStart {
                location: Location {
                    group_id: 1,
                    object_id: 0,
                },
            },
            ..SubscribeOption::default()
        }
    }

    async fn end_before_start(subscriber: &Session, subscription: &Subscription) {
        subscriber
            .subscriber()
            .end_before_group(subscription, 1)
            .await
            .unwrap();
    }

    async fn next_publish_done(session: &Session) -> (u64, PublishDoneCode) {
        let event = next_event(session).await;
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        (done.request_id(), done.status_code())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn publish_namespace_done_reaches_the_namespace_subscribers() {
        // Arrange
        let (relay, watcher) = spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let announcer = connect_client(&relay).await;
        subscribe_namespace(&watcher, "APP/room").await;
        publish_namespace(&announcer, "APP/room/x").await;
        let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        announced.ok().await.unwrap();

        // Act
        announcer
            .publisher()
            .publish_namespace_done(ns("APP/room/x"))
            .await
            .unwrap();
        let event = next_event(&watcher).await;

        // Assert
        let SessionEvent::PublishNamespaceDone(done) = event else {
            panic!("expected PUBLISH_NAMESPACE_DONE, got {event:?}");
        };
        assert_eq!(done.track_namespace, ns("APP/room/x"));
    }

    async fn watched_after_its_publication() -> (RunningRelay, Session, Session) {
        let (relay, watcher) = spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let announcer = connect_client(&relay).await;
        publish_namespace(&announcer, "APP/room/x").await;
        subscribe_namespace(&watcher, "APP/room").await;
        let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        announced.ok().await.unwrap();
        (relay, watcher, announcer)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_namespace_published_before_the_watch_is_withdrawn_and_published_again() {
        // Arrange
        let (_relay, watcher, announcer) = watched_after_its_publication().await;

        // Act
        announcer
            .publisher()
            .publish_namespace_done(ns("APP/room/x"))
            .await
            .unwrap();
        let withdrawn = next_event(&watcher).await;
        publish_namespace(&announcer, "APP/room/x").await;
        let published_again = next_event(&watcher).await;

        // Assert
        assert!(
            matches!(&withdrawn, SessionEvent::PublishNamespaceDone(done) if done.track_namespace == ns("APP/room/x")),
            "{withdrawn:?}"
        );
        let SessionEvent::PublishNamespace(announced) = published_again else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        assert_eq!(announced.track_namespace, ns("APP/room/x"));
        announced.ok().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_namespace_published_before_the_watch_is_withdrawn_when_its_publisher_leaves() {
        // Arrange
        let (_relay, watcher, announcer) = watched_after_its_publication().await;

        // Act
        drop(announcer);
        let withdrawn = next_event(&watcher).await;

        // Assert
        assert!(
            matches!(&withdrawn, SessionEvent::PublishNamespaceDone(done) if done.track_namespace == ns("APP/room/x")),
            "{withdrawn:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsubscribe_of_the_only_subscriber_releases_the_upstream_subscription() {
        // Arrange
        let (relay, subscriber) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let mut publisher = TrackPublisher::run(&relay).await;
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;

        // Act
        subscriber
            .subscriber()
            .unsubscribe(&subscription)
            .await
            .unwrap();
        let unsubscribed = publisher.next_unsubscribe().await;

        // Assert
        assert!(
            unsubscribed.is_some(),
            "the relay kept its upstream subscription"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn publish_done_of_the_publisher_ends_the_downstream_subscription() {
        // Arrange
        let (relay, subscriber) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let publisher = TrackPublisher::run(&relay).await;
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;

        // Act
        publisher
            .origin
            .end_track(&ns(NAMESPACE), &TrackName::from(TRACK))
            .await
            .unwrap();
        let done = next_publish_done(&subscriber).await;

        // Assert
        assert_eq!(
            done,
            (subscription.request_id(), PublishDoneCode::TrackEnded)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_update_that_leaves_nothing_to_deliver_ends_the_subscription() {
        // Arrange
        let (relay, subscriber) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let _publisher = TrackPublisher::run(&relay).await;
        let subscription = subscribe_track(&subscriber, from_group_1()).await;

        // Act
        end_before_start(&subscriber, &subscription).await;
        let done = next_publish_done(&subscriber).await;

        // Assert
        assert_eq!(
            done,
            (
                subscription.request_id(),
                PublishDoneCode::SubscriptionEnded
            )
        );
    }

    struct HeldForwardedPublish {
        workers: RunningSessionWorkers,
        publisher: ScriptedPeer,
        subscriber: ScriptedPeer,
        publish_request_id: u64,
        downstream_request_id: u64,
        held_task: tokio::task::Id,
    }

    async fn held_forwarded_publish() -> HeldForwardedPublish {
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(SessionId::new(1)).await;
        let subscriber = workers.connect(SessionId::new(2)).await;
        publisher.publish_namespace("ns");
        settle().await;
        subscriber.subscribe_namespace("ns", NamespaceInterest::NamespacesAndTracks);
        settle().await;
        workers.local_pub_sub_directory.steps.hold();
        let publish_request_id = publisher.publish_on_demand(&TrackKey::new(ns("ns"), "track"));
        settle().await;
        let [downstream_request_id] = subscriber.pending_publishes()[..] else {
            panic!("expected one forwarded PUBLISH");
        };
        subscriber.answer_publish(
            downstream_request_id,
            PublishAnswer::AcceptWithForward(false),
        );
        settle().await;
        let held_task = workers
            .local_pub_sub_directory
            .steps
            .held()
            .into_iter()
            .find_map(|(task, step)| {
                matches!(step, TrackStep::ForwardedPublishAnswered).then_some(task)
            })
            .expect("the forwarded PUBLISH should be held after PUBLISH_OK");
        HeldForwardedPublish {
            workers,
            publisher,
            subscriber,
            publish_request_id,
            downstream_request_id,
            held_task,
        }
    }

    #[tokio::test]
    async fn a_subscribe_update_arriving_after_publish_ok_reaches_the_publisher() {
        // Arrange
        let held = held_forwarded_publish().await;

        // Act
        held.subscriber
            .update_forward(held.downstream_request_id, true);
        settle().await;
        held.workers
            .local_pub_sub_directory
            .steps
            .release(held.held_task);
        settle().await;

        // Assert
        assert!(
            held.publisher
                .forward_updates()
                .contains(&(held.publish_request_id, true)),
            "publisher was not told Forward State 1: {:?}",
            held.publisher.forward_updates()
        );
    }

    #[tokio::test]
    async fn requests_held_for_a_forwarded_publish_run_in_the_order_they_arrived() {
        // Arrange
        let held = held_forwarded_publish().await;

        let track_key = TrackKey::new(ns("ns"), "track");
        insert_closed_group(&held.workers.cache_store.get_or_create(&track_key), 0, &[0]);

        // Act: the subscriber updates the subscription, then leaves
        let answers = held.subscriber.update(
            MockSubscribeUpdateHandler::new(
                UpdateDraft::Draft14,
                held.downstream_request_id,
                false,
                None,
            )
            .with_subscriber_priority(1),
        );
        held.subscriber.unsubscribe(held.downstream_request_id);
        settle().await;
        held.workers
            .local_pub_sub_directory
            .steps
            .release(held.held_task);
        settle().await;

        // Assert: only an update run before the UNSUBSCRIBE finds the
        // subscription and is answered with its Largest Object
        assert_eq!(
            *answers.lock().unwrap(),
            [Some(Location {
                group_id: 0,
                object_id: 0
            })]
        );
    }

    #[tokio::test]
    async fn a_joining_fetch_arriving_after_publish_ok_finds_the_subscription() {
        // Arrange
        let held = held_forwarded_publish().await;

        // Act
        let fetch = held.subscriber.joining_fetch(held.downstream_request_id);
        settle().await;
        let answered_early = held.subscriber.sent().iter().any(
            |sent| matches!(sent, Sent::FetchError { request_id, .. } if *request_id == fetch),
        );
        held.workers
            .local_pub_sub_directory
            .steps
            .release(held.held_task);
        settle().await;

        // Assert: draft-18 §10.12.2, the relay's PUBLISH is known once it is registered
        assert!(!answered_early, "{:?}", held.subscriber.sent());
        assert!(
            !held.subscriber.sent().contains(&Sent::FetchError {
                request_id: fetch,
                code: RequestErrorCode::InvalidJoiningRequestId,
            }),
            "{:?}",
            held.subscriber.sent()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_of_an_ending_subscription_does_not_wait_for_another_forwarded_publish()
    {
        // Arrange: a subscription of a cached track, and a forwarded PUBLISH of
        // another track the subscriber has yet to answer
        let workers = RunningSessionWorkers::start();
        let publisher_a = workers.connect(SessionId::new(1)).await;
        let publisher_b = workers.connect(SessionId::new(2)).await;
        let subscriber = workers.connect(SessionId::new(3)).await;
        let track_a = TrackKey::new(ns("app/room"), "video");
        let track_b = TrackKey::new(ns("other"), "audio");
        insert_closed_group(&workers.cache_store.get_or_create(&track_a), 0, &[0]);
        publisher_a.publish(&track_a);
        settle().await;
        let sub_a = subscriber.subscribe(&track_a);
        settle().await;
        subscriber.subscribe_namespace("other", NamespaceInterest::Tracks);
        settle().await;
        publisher_b.publish(&track_b);
        settle().await;
        let publish_b = subscriber.pending_publishes()[0];

        // Act: the publisher leaves, and the Joining FETCH arrives before PUBLISH_DONE
        workers
            .local_pub_sub_directory
            .remove_session(SessionId::new(1));
        let fetch = subscriber.joining_fetch(sub_a);
        settle().await;
        subscriber.answer_publish(publish_b, PublishAnswer::Refuse);
        settle().await;

        // Assert
        let sent = subscriber.sent();
        assert!(
            sent.contains(&Sent::FetchOk { request_id: fetch }),
            "{sent:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_of_a_refused_subscribe_does_not_wait_for_a_forwarded_publish() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(SessionId::new(1)).await;
        let subscriber = workers.connect(SessionId::new(2)).await;
        subscriber.subscribe_namespace("room", NamespaceInterest::Tracks);
        let refused = subscriber.subscribe(&TrackKey::new(ns("other"), "x"));
        settle().await;
        publisher.publish(&TrackKey::new(ns("room"), "video"));
        settle().await;
        assert_eq!(subscriber.pending_publishes().len(), 1);

        // Act
        let fetch = subscriber.joining_fetch(refused);
        settle().await;

        // Assert
        assert!(
            subscriber.sent().contains(&Sent::FetchError {
                request_id: fetch,
                code: RequestErrorCode::InvalidJoiningRequestId,
            }),
            "{:?}",
            subscriber.sent()
        );
    }

    #[tokio::test]
    async fn a_fetch_cancel_drops_a_joining_fetch_held_for_a_forwarded_publish() {
        // Arrange
        let held = held_forwarded_publish().await;
        let fetch = held.subscriber.joining_fetch(held.downstream_request_id);
        settle().await;

        // Act
        held.subscriber.fetch_cancel(fetch);
        settle().await;
        held.workers
            .local_pub_sub_directory
            .steps
            .release(held.held_task);
        settle().await;

        // Assert
        assert!(
            !held.subscriber.sent().iter().any(|sent| {
                matches!(sent, Sent::FetchError { request_id, .. } if *request_id == fetch)
            }),
            "{:?}",
            held.subscriber.sent()
        );
    }

    #[tokio::test]
    async fn an_unsubscribe_arriving_after_publish_ok_leaves_no_downstream_subscription() {
        // Arrange
        let held = held_forwarded_publish().await;

        // Act
        held.subscriber.unsubscribe(held.downstream_request_id);
        settle().await;
        held.workers
            .local_pub_sub_directory
            .steps
            .release(held.held_task);
        settle().await;

        // Assert
        assert!(
            held.workers
                .local_pub_sub_directory
                .get_downstream_subscription(DownstreamRequestKey::new(
                    SessionId::new(2),
                    held.downstream_request_id
                ))
                .is_none(),
            "the downstream subscription remained after UNSUBSCRIBE"
        );
    }

    fn published_track() -> TrackKey {
        TrackKey::new(ns("ns"), "track")
    }

    fn publish_kept(workers: &RunningSessionWorkers, publisher: &ScriptedPeer) -> bool {
        workers
            .local_pub_sub_directory
            .has_client_published_track(&published_track())
            && !publisher
                .sent()
                .iter()
                .any(|sent| matches!(sent, Sent::Unsubscribe { .. }))
    }

    fn publish_released(
        workers: &RunningSessionWorkers,
        publisher: &ScriptedPeer,
        request_id: u64,
    ) -> bool {
        !workers
            .local_pub_sub_directory
            .has_client_published_track(&published_track())
            && publisher.sent()
                == [
                    Sent::PublishOk { request_id },
                    Sent::Unsubscribe { request_id },
                ]
    }

    #[tokio::test]
    async fn a_publish_on_a_draining_relay_with_no_subscriber_is_unsubscribed_after_publish_ok() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(SessionId::new(1)).await;
        workers.local_pub_sub_directory.begin_draining(0);

        // Act
        let request_id = publisher.publish(&published_track());
        settle().await;

        // Assert
        assert!(
            publish_released(&workers, &publisher, request_id),
            "{:?}",
            publisher.sent()
        );
    }

    #[tokio::test]
    async fn a_publish_on_a_draining_relay_with_a_waiting_subscriber_is_kept() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(SessionId::new(1)).await;
        let subscriber = workers.connect(SessionId::new(2)).await;
        subscriber.subscribe_awaiting(&published_track(), std::time::Duration::from_secs(30));
        settle().await;
        workers.local_pub_sub_directory.begin_draining(0);

        // Act
        publisher.publish(&published_track());
        settle().await;

        // Assert
        assert!(publish_kept(&workers, &publisher), "{:?}", publisher.sent());
    }

    #[tokio::test]
    async fn a_publish_on_a_relay_that_is_not_draining_is_kept() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(SessionId::new(1)).await;

        // Act
        publisher.publish(&published_track());
        settle().await;

        // Assert
        assert!(publish_kept(&workers, &publisher), "{:?}", publisher.sent());
    }

    /// A PUBLISH on a draining relay whose forwarded PUBLISH to a namespace
    /// subscriber is not answered yet.
    async fn offered_publish_on_a_draining_relay()
    -> (RunningSessionWorkers, ScriptedPeer, ScriptedPeer, u64, u64) {
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(SessionId::new(1)).await;
        let subscriber = workers.connect(SessionId::new(2)).await;
        subscriber.subscribe_namespace("ns", NamespaceInterest::NamespacesAndTracks);
        settle().await;
        workers.local_pub_sub_directory.begin_draining(0);
        let request_id = publisher.publish(&published_track());
        settle().await;
        let [offer_request_id] = subscriber.pending_publishes()[..] else {
            panic!("expected one forwarded PUBLISH");
        };
        (workers, publisher, subscriber, request_id, offer_request_id)
    }

    #[tokio::test]
    async fn an_offered_publish_on_a_draining_relay_is_kept_once_accepted() {
        // Arrange
        let (workers, publisher, subscriber, _, offer_request_id) =
            offered_publish_on_a_draining_relay().await;
        assert!(publish_kept(&workers, &publisher), "{:?}", publisher.sent());

        // Act
        subscriber.answer_publish(offer_request_id, PublishAnswer::Accept);
        settle().await;

        // Assert
        assert!(publish_kept(&workers, &publisher), "{:?}", publisher.sent());
    }

    #[tokio::test]
    async fn an_offered_publish_on_a_draining_relay_is_released_once_refused() {
        // Arrange
        let (workers, publisher, subscriber, request_id, offer_request_id) =
            offered_publish_on_a_draining_relay().await;
        assert!(publish_kept(&workers, &publisher), "{:?}", publisher.sent());

        // Act
        subscriber.answer_publish(offer_request_id, PublishAnswer::Refuse);
        settle().await;

        // Assert
        assert!(
            publish_released(&workers, &publisher, request_id),
            "{:?}",
            publisher.sent()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_subscription_whose_range_is_delivered_releases_the_upstream_subscription() {
        // Arrange
        let (relay, subscriber) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let mut publisher = TrackPublisher::run(&relay).await;
        let subscription = subscribe_track(&subscriber, from_group_1()).await;

        // Act
        end_before_start(&subscriber, &subscription).await;
        let unsubscribed = publisher.next_unsubscribe().await;

        // Assert
        assert!(
            unsubscribed.is_some(),
            "the relay kept its upstream subscription"
        );
    }
}
