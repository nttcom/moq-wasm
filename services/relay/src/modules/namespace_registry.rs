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

use tracing::Instrument;

#[cfg(test)]
use crate::modules::test_support::{namespace_steps::NamespaceStep, steps::Steps};
use crate::modules::{
    domain::{session_id::SessionId, track_key::TrackNamespace},
    namespace_registry::{
        announcement::{Announcement, AnnouncementId, Delivery},
        keyed_locks::{KeyedGuard, KeyedLocks},
        namespace_state::NamespaceState,
        publish_namespace_response_task::PublishNamespaceResponseTask,
        routes::NamespaceRoute,
    },
    session::session_repository::SessionRepository,
};

#[derive(Default)]
pub(crate) struct NamespaceRegistry {
    state: std::sync::Mutex<NamespaceState>,
    announcing: KeyedLocks<SessionId>,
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

    pub(crate) async fn deliver(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
    ) -> bool {
        #[cfg(test)]
        self.steps
            .before(NamespaceStep::Deliver(announcement.clone()))
            .await;
        let span = announcement.span();
        self.deliver_in_turn(sessions, announcement)
            .instrument(span)
            .await
    }

    async fn deliver_in_turn(
        self: &Arc<Self>,
        sessions: &Arc<tokio::sync::Mutex<SessionRepository>>,
        announcement: Announcement,
    ) -> bool {
        let Announcement {
            session_id,
            ref track_namespace,
            ..
        } = announcement;
        let _turn = self.announcing.lock(session_id).await;
        let repository = sessions;
        let (publisher, delivery) = {
            let sessions = sessions.lock().await;
            let Some(publisher) = sessions.publisher(session_id) else {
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
                            repository.clone(),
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
                            repository.clone(),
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
        let next = {
            let _turn = self.announcing.lock(session_id).await;
            self.state()
                .decline_announcement(session_id, track_namespace, announcement)
        };
        if let Some(next) = next {
            self.deliver(sessions, next).await;
        }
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
        let next = {
            let _turn = self.announcing.lock(session_id).await;
            self.state().decline(session_id, track_namespace)
        };
        if let Some(next) = next {
            self.deliver(sessions, next).await;
        }
    }
}
