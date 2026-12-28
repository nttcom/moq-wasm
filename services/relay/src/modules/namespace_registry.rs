pub(crate) mod announcement;
pub(crate) mod keyed_locks;
#[cfg(test)]
mod model_based_tests;
pub(crate) mod namespace_state;
mod publish_namespace_response_task;
pub(crate) mod relay_subscriptions;
pub(crate) mod routes;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use tokio::sync::oneshot;
use tracing::Instrument;

#[cfg(test)]
use crate::modules::test_support::{namespace_steps::NamespaceStep, steps::Steps};
use crate::modules::{
    domain::{session_id::SessionId, track_key::TrackNamespace},
    namespace_registry::{
        announcement::{Announcement, AnnouncementId, AnnouncementKind, Delivery},
        keyed_locks::{KeyedGuard, KeyedLocks},
        namespace_state::NamespaceState,
        publish_namespace_response_task::PublishNamespaceResponseTask,
        routes::NamespaceRoute,
    },
    session::{
        session_queues::{LatestJob, SessionQueues},
        session_repository::SessionRepository,
    },
};

#[derive(Default)]
pub(crate) struct NamespaceRegistry {
    state: std::sync::Mutex<NamespaceState>,
    announcements: SessionQueues,
    /// Held from reading or changing this relay's namespace subscriptions at
    /// a relay session until the SUBSCRIBE_NAMESPACE or UNSUBSCRIBE_NAMESPACE
    /// is answered or sent, so the publisher relay never gets one overlapping
    /// a subscription it holds (draft-18 §10.18).
    subscribing: KeyedLocks<SessionId>,
    routes: KeyedLocks<NamespaceRoute>,
    #[cfg(test)]
    pub(crate) steps: Steps<NamespaceStep>,
}

impl NamespaceRegistry {
    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, NamespaceState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) async fn lock_relay_session(
        &self,
        session_id: SessionId,
    ) -> KeyedGuard<'_, SessionId> {
        self.subscribing.lock(session_id).await
    }

    pub(crate) async fn lock_route(&self, route: NamespaceRoute) -> KeyedGuard<'_, NamespaceRoute> {
        self.routes.lock(route).await
    }

    /// Queues `announcement` behind those already waiting for its session.
    /// Whether to send it is decided when its turn comes, so one announcement
    /// of a namespace waits per session, and one withdrawal per publisher.
    pub(crate) async fn enqueue(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
    ) {
        self.push(sessions, announcement, None, None).await;
    }

    /// Like `enqueue`; `follow_up` goes right after `announcement`, if that one
    /// was sent. Every `PublisherWithdrew` needs its `StillPublishedBy`: a
    /// waiting announcement of the namespace may run before the withdrawal and
    /// stand for one queued after it.
    pub(crate) async fn enqueue_followed_by(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
        follow_up: Announcement,
    ) {
        self.push(sessions, announcement, Some(follow_up), None)
            .await;
    }

    /// Like `enqueue`, but waits until the announcement is sent or dropped and
    /// returns whether it was sent. Only for a relay peer, or for the session
    /// whose own request is being handled: any other session may hold the
    /// caller up for as long as it likes.
    pub(crate) async fn deliver(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
    ) -> bool {
        let (done, delivered) = oneshot::channel();
        self.push(sessions, announcement, None, Some(done)).await;
        delivered.await.unwrap_or(false)
    }

    /// Returns once the announcements queued for the session so far are sent or
    /// dropped.
    pub(crate) async fn announced(&self, session_id: SessionId) {
        self.announcements.flushed(session_id).await;
    }

    #[cfg(test)]
    pub(crate) async fn flush_announcements(&self) {
        self.announcements.flushed_all().await;
    }

    pub(crate) fn drop_announcements(&self, session_id: SessionId) {
        self.announcements.drop_session(session_id);
    }

    async fn push(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
        follow_up: Option<Announcement>,
        done: Option<oneshot::Sender<bool>>,
    ) {
        let session_id = announcement.session_id;
        let span = announcement.span();
        // A job somebody waits for must run.
        let latest = match announcement.kind {
            _ if done.is_some() => None,
            AnnouncementKind::Published { .. } => Some(LatestJob::Announcement(
                announcement.track_namespace.clone(),
            )),
            AnnouncementKind::PublisherWithdrew { publisher, .. } => Some(LatestJob::Withdrawal(
                announcement.track_namespace.clone(),
                publisher,
            )),
            _ => None,
        };
        let follow_up = follow_up.map(|follow_up| (follow_up.span(), follow_up));
        let registry = self.clone();
        let repository = sessions.clone();
        let job = async move {
            let sent = registry
                .send_announcement(&repository, announcement)
                .instrument(span)
                .await;
            if sent && let Some((span, follow_up)) = follow_up {
                registry
                    .send_announcement(&repository, follow_up)
                    .instrument(span)
                    .await;
            }
            if let Some(done) = done {
                let _ = done.send(sent);
            }
        };
        self.announcements
            .push_latest(sessions, session_id, latest, job)
            .await;
    }

    async fn send_announcement(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
    ) -> bool {
        #[cfg(test)]
        self.steps
            .before(NamespaceStep::Deliver(announcement.clone()))
            .await;
        let Announcement {
            session_id,
            ref track_namespace,
            ..
        } = announcement;
        let (publisher, delivery) = {
            let repository = sessions.lock().await;
            let Some(publisher) = repository.publisher(session_id) else {
                if announcement.kind.is_withdrawal() {
                    tracing::warn!(subscriber_session_id = %session_id, %track_namespace, "PUBLISH_NAMESPACE_DONE not forwarded: no publisher");
                } else {
                    tracing::warn!(subscriber_session_id = %session_id, %track_namespace, "PUBLISH_NAMESPACE not forwarded: no publisher");
                }
                return false;
            };
            match self.state().decide(&announcement) {
                Ok(delivery) => (publisher, delivery),
                Err(skipped) => {
                    tracing::debug!(?skipped, "namespace announcement not sent");
                    return false;
                }
            }
        };
        let track_namespace = track_namespace.clone();
        match delivery {
            Delivery::SubscribedNamespace(announcement_id) => {
                match publisher
                    .send_subscribed_namespace(track_namespace.clone())
                    .await
                {
                    Ok(Some(response)) => {
                        let _response_task = PublishNamespaceResponseTask::run(
                            self.clone(),
                            sessions.clone(),
                            session_id,
                            track_namespace,
                            announcement_id,
                            response,
                        );
                        tracing::debug!("forwarded PUBLISH_NAMESPACE");
                    }
                    Ok(None) => {
                        tracing::debug!(
                            "no namespace subscription of the session covers the namespace"
                        );
                        self.state().forget_one(session_id, &track_namespace);
                    }
                    Err(error) => tracing::error!(?error, "Failed to send publish namespace"),
                }
            }
            Delivery::PublishNamespace(announcement_id) => {
                match publisher
                    .send_publish_namespace(track_namespace.clone())
                    .await
                {
                    Ok(response) => {
                        let _response_task = PublishNamespaceResponseTask::run(
                            self.clone(),
                            sessions.clone(),
                            session_id,
                            track_namespace,
                            announcement_id,
                            response,
                        );
                        tracing::debug!("forwarded PUBLISH_NAMESPACE");
                    }
                    Err(error) => tracing::error!(?error, "Failed to send publish namespace"),
                }
            }
            Delivery::PublishNamespaceDone => {
                match publisher.send_publish_namespace_done(track_namespace).await {
                    Ok(()) => tracing::debug!("forwarded PUBLISH_NAMESPACE_DONE"),
                    Err(error) => tracing::error!(?error, "Failed to send publish namespace done"),
                }
            }
        }
        true
    }

    /// draft-14 §6.2: a subscriber's refusal declines the announcement it
    /// answers, unless the namespace was announced anew meanwhile.
    pub(crate) async fn publish_namespace_refused(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
        announcement: AnnouncementId,
    ) {
        let registry = self.clone();
        let repository = sessions.clone();
        let track_namespace = track_namespace.clone();
        self.announcements
            .run_in_turn(session_id, async move {
                let next = registry.state().decline_announcement(
                    session_id,
                    &track_namespace,
                    announcement,
                );
                registry.announce_next(&repository, next).await;
            })
            .await;
    }

    /// draft-14 §6.2: after PUBLISH_NAMESPACE_CANCEL the publisher sends no
    /// PUBLISH_NAMESPACE_DONE and announces the namespace again when published
    /// anew.
    pub(crate) async fn publish_namespace_cancelled(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) {
        let registry = self.clone();
        let repository = sessions.clone();
        let track_namespace = track_namespace.clone();
        self.announcements
            .run_in_turn(session_id, async move {
                let next = registry.state().decline(session_id, &track_namespace);
                registry.announce_next(&repository, next).await;
            })
            .await;
    }

    async fn announce_next(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        next: Option<Announcement>,
    ) {
        if let Some(next) = next {
            let span = next.span();
            self.send_announcement(sessions, next)
                .instrument(span)
                .await;
        }
    }
}
