use std::sync::Arc;

use crate::{
    Session, TrackNamespace,
    modules::{
        client::routes::Routes, executor, moqt::domains::namespace_watchers::NamespaceEventReceiver,
    },
    namespace::NamespaceEvent,
};

/// The namespaces published and withdrawn under one SUBSCRIBE_NAMESPACE
/// prefix (draft-18 §10.18), until the session ends or `close`. A reader that
/// falls behind gets one event per changed namespace with its latest state.
/// Dropping it before it ended sends UNSUBSCRIBE_NAMESPACE from a spawned
/// task, or nothing outside a tokio runtime; a watch of the same prefix
/// sends its SUBSCRIBE_NAMESPACE after it.
pub struct NamespaceWatch {
    session: Arc<Session>,
    routes: Arc<Routes>,
    prefix: TrackNamespace,
    events: NamespaceEventReceiver,
}

impl NamespaceWatch {
    pub(super) fn new(
        session: Arc<Session>,
        routes: Arc<Routes>,
        prefix: TrackNamespace,
        events: NamespaceEventReceiver,
    ) -> Self {
        Self {
            session,
            routes,
            prefix,
            events,
        }
    }

    /// The next namespace published or withdrawn; `None` once the session
    /// ends or `close` is called.
    pub async fn next(&self) -> Option<NamespaceEvent> {
        self.events.recv().await
    }

    /// UNSUBSCRIBE_NAMESPACE (draft-18 §10.18); a `next` that waits returns
    /// `None`.
    pub async fn close(&self) -> anyhow::Result<()> {
        self.events.close();
        self.session
            .subscriber()
            .unsubscribe_namespace(self.prefix.clone())
            .await?;
        Ok(())
    }
}

impl Drop for NamespaceWatch {
    fn drop(&mut self) {
        if self.events.is_closed() {
            return;
        }
        let session = self.session.clone();
        let prefix = std::mem::take(&mut self.prefix);
        let unsubscribing = self.routes.unsubscribing(prefix.clone());
        executor::try_spawn("unsubscribe a dropped namespace watch", async move {
            let _unsubscribing = unsubscribing;
            if let Err(error) = session
                .subscriber()
                .unsubscribe_namespace(prefix.clone())
                .await
            {
                tracing::debug!(%error, track_namespace_prefix = %prefix, "UNSUBSCRIBE_NAMESPACE of a dropped watch failed");
            }
        });
    }
}
