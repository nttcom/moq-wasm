use moqt::RequestErrorCode;
use std::sync::Arc;

use moqt::object::ContentExists;
use tokio::sync::mpsc;
use tracing::{Instrument, Span};

use super::{
    pending_subscribes::{FollowUp, Pending, PendingSubscribes},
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
            publish_namespace_done::PublishNamespaceDone,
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
    domain::{session_id::SessionId, track_key::TrackKey},
    session::{
        Session,
        handler::{
            fetch::FetchHandler, subscribe_update::SubscribeUpdateHandler,
            track_status::TrackStatusHandler,
        },
        moqt_session_event::MoqtSessionEvent,
        session_event::SessionEvent,
    },
};

/// Handles one session's events strictly in order: each handler, including
/// its peer round-trips, completes before the next event is pulled. A
/// SUBSCRIBE that waits for a publisher or for its track's creation stays
/// pending meanwhile (`PendingSubscribes`), and the worker goes on with it
/// when the wait ends, in order with the session's events.
pub(super) struct SessionWorker {
    session_id: SessionId,
    session_span: Span,
    ctx: RelayContext,
    pending_subscribes: PendingSubscribes,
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
        };

        loop {
            tokio::select! {
                biased;
                event = mailbox_receiver.recv() => {
                    // The entry owns the sender, so `None` means the session left.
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
                                session_id,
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
        // Only a session that left by its mailbox closing still has SUBSCRIBEs pending.
        worker.cancel_pending_subscribes().await;

        session_id
    }

    /// Cancels the session's pending SUBSCRIBEs, then cleans the session up.
    async fn leave(&mut self) {
        self.cancel_pending_subscribes().await;
        cleanup_session(self.session_id, &self.ctx).await;
    }

    /// Leaves every pending SUBSCRIBE unanswered for good and lets go of the
    /// tracks reserved for them; the requests waiting for their answers are
    /// dropped with the session.
    async fn cancel_pending_subscribes(&mut self) {
        for pending in self.pending_subscribes.take_all() {
            pending
                .subscribe
                .cancel(&self.ctx)
                .instrument(pending.span)
                .await;
        }
    }

    fn subscribe(&self) -> Subscribe {
        Subscribe {
            rendezvous_timeout: self.ctx.rendezvous_timeout,
        }
    }

    /// Goes on with a pending SUBSCRIBE whose wait ended.
    async fn resume_subscribe(&mut self, pending: Pending, end: WaitEnd) {
        let Pending {
            subscribe,
            span,
            follow_ups,
            ..
        } = pending;
        let step = self
            .subscribe()
            .resume(&self.ctx, self.session_id, subscribe, end)
            .instrument(span.clone())
            .await;
        self.settle_subscribe(step, span, follow_ups).await;
    }

    /// Keeps a SUBSCRIBE that waits pending, with the requests about it;
    /// once it is answered, handles those requests in arrival order: against
    /// its subscription if it was accepted, or as requests about an unknown
    /// one otherwise.
    async fn settle_subscribe(
        &mut self,
        step: SubscribeStep,
        span: Span,
        follow_ups: Vec<FollowUp>,
    ) {
        match step {
            SubscribeStep::Waiting(subscribe, wait) => {
                self.pending_subscribes
                    .wait(subscribe, wait, span, follow_ups);
            }
            SubscribeStep::Answered => self.handle_follow_ups(follow_ups).await,
        }
    }

    async fn handle_follow_ups(&mut self, follow_ups: Vec<FollowUp>) {
        for follow_up in follow_ups {
            match follow_up {
                FollowUp::JoiningFetch(handler, span) => self.fetch(handler, span).await,
                FollowUp::Update(handler, span) => self.subscribe_update(handler, span).await,
            }
        }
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
                        self.ctx.directory.as_ref(),
                        &self.ctx.forwarder,
                    )
                    .instrument(self.session_span.clone())
                    .await;
            }
            SessionEvent::GoAwaySent => {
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
                Unsubscribe {}
                    .handle(&self.ctx, session_id, request_id, None)
                    .instrument(event_span)
                    .await;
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
                    .finish(&self.ctx, session_id, request_id, reason)
                    .instrument(event_span)
                    .await;
            }
            SessionEvent::ProtocolViolationDetected { reason } => {
                self.session_span.in_scope(|| {
                    tracing::error!(
                        session_id,
                        error = %reason,
                        "protocol violation detected; closing session"
                    );
                });
                self.ctx
                    .forwarder
                    .repository
                    .lock()
                    .await
                    .close_with_protocol_violation(session_id, &reason);
            }
        }
    }

    /// Ends the wait of the relay's upstream SUBSCRIBE of the track to this
    /// session whose place the PUBLISH took, whether the PUBLISH was
    /// accepted or refused (draft-18 §5.1).
    fn publish_handled(&self, track_key: &TrackKey) {
        if self
            .ctx
            .directory
            .publish_handled(self.session_id, track_key)
        {
            self.ctx.cache_store.publisher_left(track_key);
        }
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
                let step = self
                    .subscribe()
                    .begin(ctx, session_id, handler)
                    .instrument(event_span.clone())
                    .await;
                self.settle_subscribe(step, event_span, Vec::new()).await;
            }
            MoqtSessionEvent::Unsubscribe { request_id } => {
                match self.pending_subscribes.take(request_id) {
                    Some(Pending {
                        subscribe,
                        follow_ups,
                        ..
                    }) => {
                        event_span.in_scope(|| {
                            tracing::debug!(session_id, request_id, "pending SUBSCRIBE cancelled");
                        });
                        subscribe.cancel(&self.ctx).instrument(event_span).await;
                        self.handle_follow_ups(follow_ups).await;
                    }
                    None => {
                        Unsubscribe {}
                            .handle(&self.ctx, session_id, request_id, None)
                            .instrument(event_span)
                            .await;
                    }
                }
            }
            MoqtSessionEvent::Fetch(handler) => {
                if let Some(FollowUp::JoiningFetch(handler, span)) = self
                    .pending_subscribes
                    .hold(FollowUp::JoiningFetch(handler, event_span))
                {
                    self.fetch(handler, span).await;
                }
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
                if let Some(FollowUp::Update(handler, span)) = self
                    .pending_subscribes
                    .hold(FollowUp::Update(handler, event_span))
                {
                    self.subscribe_update(handler, span).await;
                }
            }
            MoqtSessionEvent::PublishDone {
                request_id,
                reason,
                stream_count,
            } => {
                UpstreamPublishDone
                    .handle(
                        ctx,
                        session_id,
                        request_id,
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
                    tracing::info!(session_id, "upstream peer sends no PUBLISH for the track");
                });
            }
            MoqtSessionEvent::PublishNamespaceCancel(..) | MoqtSessionEvent::FetchCancel(..) => {
                event_span.in_scope(|| {
                    tracing::warn!("Relay handling for this event is not implemented");
                });
            }
            MoqtSessionEvent::Disconnected() | MoqtSessionEvent::ProtocolViolation() => {
                event_span.in_scope(|| {
                    if matches!(event, MoqtSessionEvent::Disconnected()) {
                        tracing::info!(session_id, "session disconnected");
                    } else {
                        tracing::info!(session_id, "session closed for a protocol violation");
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
        Fetch {
            fill_timeout: self.ctx.fetch_fill_timeout,
        }
        .handle(&self.ctx, self.session_id, handler)
        .instrument(span)
        .await;
    }

    async fn subscribe_update(&self, handler: Box<dyn SubscribeUpdateHandler>, event_span: Span) {
        let session_id = self.session_id;
        let ctx = &self.ctx;
        let verdict = event_span.in_scope(|| {
            SubscribeUpdate {}.handle(
                session_id,
                ctx.directory.as_ref(),
                &ctx.cache_store,
                handler.as_ref(),
            )
        });
        match verdict {
            UpdateVerdict::Done => {
                let requested =
                    handler
                        .new_group_request()
                        .zip(ctx.directory.get_downstream_subscription(
                            session_id,
                            handler.subscription_request_id(),
                        ));
                if let Some((new_group_request, subscription)) = requested {
                    NewGroupRequest
                        .handle(ctx, session_id, &subscription.track_key, new_group_request)
                        .instrument(event_span)
                        .await;
                }
            }
            UpdateVerdict::EndSubscription(end) => {
                Unsubscribe {}
                    .handle(
                        ctx,
                        session_id,
                        handler.subscription_request_id(),
                        Some(end),
                    )
                    .instrument(event_span)
                    .await;
            }
            UpdateVerdict::CloseSession(reason) => {
                event_span.in_scope(|| {
                    tracing::error!(
                        session_id,
                        error = %reason,
                        "protocol violation detected; closing session"
                    );
                });
                ctx.forwarder
                    .repository
                    .lock()
                    .await
                    .close_with_protocol_violation(session_id, reason);
            }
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
                        // The token refresh answers for no track.
                        handler
                            .ok(0, ContentExists::False, moqt::TrackProperties::default())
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

/// The track of a PUBLISH event.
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
        Session, SessionEvent, Subscription,
        object::Location,
        publish::PublishDoneCode,
        subscribe::{FilterType, SubscribeOption},
    };

    use crate::modules::domain::track_key::TrackName;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::test_support::{
            RunningRelay, app_token, connect_client, spawn_relay_and_connect_client,
        },
        test_support::relay_clients::{
            NAMESPACE, TRACK, TrackPublisher, next_event, publish_namespace, subscribe_namespace,
            subscribe_track,
        },
    };

    /// Starts at group 1 so that `end_before_start` leaves nothing to deliver.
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
        let SessionEvent::PublishNamespace(_) = next_event(&watcher).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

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

    /// `APP/room/x` is published, then watched under `APP/room`; returns once
    /// the watcher has received its PUBLISH_NAMESPACE.
    async fn watched_after_its_publication() -> (RunningRelay, Session, Session) {
        let (relay, watcher) = spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let announcer = connect_client(&relay).await;
        publish_namespace(&announcer, "APP/room/x").await;
        subscribe_namespace(&watcher, "APP/room").await;
        let SessionEvent::PublishNamespace(_) = next_event(&watcher).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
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
        assert!(
            matches!(&published_again, SessionEvent::PublishNamespace(_)),
            "{published_again:?}"
        );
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
