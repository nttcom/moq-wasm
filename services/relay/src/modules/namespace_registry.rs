pub(crate) mod announcement;
pub(crate) mod keyed_locks;
pub(crate) mod namespace_state;
mod publish_namespace_response_task;
mod relay_subscriptions;
pub(crate) mod routes;
#[cfg(test)]
mod tests;

use tracing::Instrument;

use crate::modules::{
    domain::session_id::SessionId,
    namespace_registry::{
        announcement::{Announcement, Delivery},
        keyed_locks::{KeyedGuard, KeyedLocks},
        namespace_state::NamespaceState,
        publish_namespace_response_task::PublishNamespaceResponseTask,
        routes::NamespaceRoute,
    },
    session::session_repository::SessionRepository,
};

/// The one owner of the relay's namespace state (`NamespaceState`). Callers
/// change it only through its transitions, under one lock never held across
/// an `.await`, and send what a transition calls for after releasing it.
///
/// Sends that must keep their order on a session take that session's turn,
/// which orders them and guards no state.
#[derive(Default)]
pub(crate) struct NamespaceRegistry {
    state: std::sync::Mutex<NamespaceState>,
    /// Held across the decision, the record and the send of each
    /// PUBLISH_NAMESPACE and PUBLISH_NAMESPACE_DONE on a session, so the
    /// session gets them in the order they were recorded.
    announcing: KeyedLocks<SessionId>,
    /// Held from reading or changing this relay's namespace subscriptions at
    /// a relay session until the SUBSCRIBE_NAMESPACE or UNSUBSCRIBE_NAMESPACE
    /// is answered or sent, so the publisher relay never gets one overlapping
    /// a subscription it holds (draft-18 §10.18).
    subscribing: KeyedLocks<SessionId>,
    /// Held from reading whether clients want a namespace route until the
    /// route registry took the change, so crossing reconciles leave the route
    /// clients want.
    routes: KeyedLocks<NamespaceRoute>,
}

impl NamespaceRegistry {
    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, NamespaceState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Serializes subscribing, replacing and ending this relay's namespace
    /// subscriptions at the relay session: hold the guard from
    /// `NamespaceState::subscribe_at_relay` and its kin until the
    /// SUBSCRIBE_NAMESPACE or UNSUBSCRIBE_NAMESPACE is answered or sent.
    pub(crate) async fn lock_relay_session(
        &self,
        session_id: SessionId,
    ) -> KeyedGuard<'_, SessionId> {
        self.subscribing.lock(session_id).await
    }

    /// The route's turn: hold it across `NamespaceState::route_change`, the
    /// route registry call and `NamespaceState::route_changed`.
    pub(crate) async fn lock_route(&self, route: NamespaceRoute) -> KeyedGuard<'_, NamespaceRoute> {
        self.routes.lock(route).await
    }

    /// Sends the announcement if `NamespaceState::decide` calls for it on the
    /// session's turn. Returns whether it decided to send it, even when the
    /// send then fails.
    pub(crate) async fn deliver(
        &self,
        sessions: &tokio::sync::Mutex<SessionRepository>,
        announcement: Announcement,
    ) -> bool {
        let span = announcement.span();
        self.deliver_in_turn(sessions, announcement)
            .instrument(span)
            .await
    }

    async fn deliver_in_turn(
        &self,
        sessions: &tokio::sync::Mutex<SessionRepository>,
        announcement: Announcement,
    ) -> bool {
        let Announcement {
            session_id,
            ref track_namespace,
            ..
        } = announcement;
        let _turn = self.announcing.lock(session_id).await;
        // Decided under the repository lock, so nothing is recorded for a
        // session that left: it leaves the repository before this registry.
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
            Delivery::SubscribedNamespace => {
                match publisher
                    .send_subscribed_namespace(track_namespace.clone())
                    .await
                {
                    Ok(Some(response)) => {
                        let _response_task = PublishNamespaceResponseTask::run(response);
                        tracing::debug!("forwarded PUBLISH_NAMESPACE");
                    }
                    Ok(None) => {
                        tracing::debug!(
                            "no namespace subscription of the session covers the namespace"
                        );
                        self.state().not_covered(session_id, &track_namespace);
                    }
                    Err(error) => tracing::error!(?error, "Failed to send publish namespace"),
                }
            }
            Delivery::PublishNamespace => {
                match publisher.send_publish_namespace(track_namespace).await {
                    Ok(response) => {
                        let _response_task = PublishNamespaceResponseTask::run(response);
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
}
