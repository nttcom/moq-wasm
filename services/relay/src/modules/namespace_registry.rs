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
    ///
    /// A sent `PublisherWithdrew` is followed by its `StillPublishedBy`: a
    /// waiting announcement of the namespace may run before the withdrawal and
    /// stand for one queued after it.
    pub(crate) async fn enqueue(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
    ) {
        self.push(sessions, announcement, None).await;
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
        self.push(sessions, announcement, Some(done)).await;
        delivered.await.unwrap_or(false)
    }

    /// Queues one job that sends `announcements` to the session in order, so
    /// that however many there are, they count once against the limit of jobs
    /// waiting. Returns once it is queued: `announced` waits until all are sent
    /// or dropped.
    pub(crate) async fn queue_all(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        session_id: SessionId,
        announcements: Vec<Announcement>,
    ) {
        if announcements.is_empty() {
            return;
        }
        let announcements: Vec<_> = announcements
            .into_iter()
            .map(|announcement| (announcement.span(), announcement))
            .collect();
        let registry = self.clone();
        let repository = sessions.clone();
        let job = async move {
            for (span, announcement) in announcements {
                registry
                    .send_announcement(&repository, announcement)
                    .instrument(span)
                    .await;
            }
        };
        self.announcements
            .push_latest(sessions, session_id, None, job)
            .await;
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
        // Sent if the publisher holds the namespace again, as after a DONE that
        // arrives late.
        let follow_up = match announcement.kind {
            AnnouncementKind::PublisherWithdrew { publisher, .. } => {
                let follow_up = Announcement {
                    session_id,
                    track_namespace: announcement.track_namespace.clone(),
                    kind: AnnouncementKind::StillPublishedBy { publisher },
                };
                Some((follow_up.span(), follow_up))
            }
            _ => None,
        };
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
        let (announcement_id, sent) = match delivery {
            Delivery::SubscribedNamespace(announcement_id) => (
                announcement_id,
                publisher
                    .send_subscribed_namespace(track_namespace.clone())
                    .await,
            ),
            Delivery::PublishNamespace(announcement_id) => (
                announcement_id,
                publisher
                    .send_publish_namespace(track_namespace.clone())
                    .await
                    .map(Some),
            ),
            Delivery::PublishNamespaceDone => {
                match publisher.send_publish_namespace_done(track_namespace).await {
                    Ok(()) => tracing::debug!("forwarded PUBLISH_NAMESPACE_DONE"),
                    Err(error) => tracing::error!(?error, "Failed to send publish namespace done"),
                }
                return true;
            }
        };
        match sent {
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
                tracing::debug!("no namespace subscription of the session covers the namespace");
                self.state().forget_one(session_id, &track_namespace);
            }
            Err(error) => tracing::error!(?error, "Failed to send publish namespace"),
        }
        true
    }

    /// Declines the announcement a refusal answers (`only`), or for a
    /// PUBLISH_NAMESPACE_CANCEL (`None`) what the session has been told of by now,
    /// not what is sent before its turn (draft-14 §6.2).
    pub(crate) async fn decline(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
        only: Option<AnnouncementId>,
    ) {
        let Some(only) = only.or_else(|| {
            self.state()
                .current_announcement(session_id, track_namespace)
        }) else {
            return;
        };
        let registry = self.clone();
        let repository = sessions.clone();
        let track_namespace = track_namespace.clone();
        self.announcements
            .run_in_turn(session_id, async move {
                let next = registry.state().decline(session_id, &track_namespace, only);
                let Some(next) = next else {
                    return;
                };
                let span = next.span();
                registry
                    .send_announcement(&repository, next)
                    .instrument(span)
                    .await;
            })
            .await;
    }
}
