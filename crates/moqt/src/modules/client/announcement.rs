use std::sync::Arc;

use crate::{Session, TrackNamespace};

pub struct Announcement {
    session: Arc<Session>,
    namespace: TrackNamespace,
}

impl Announcement {
    pub(super) fn new(session: Arc<Session>, namespace: TrackNamespace) -> Self {
        Self { session, namespace }
    }

    /// PUBLISH_NAMESPACE_DONE (draft-14 §9.26).
    pub async fn close(&self) -> anyhow::Result<()> {
        self.session
            .publisher()
            .publish_namespace_done(self.namespace.clone())
            .await
    }
}
