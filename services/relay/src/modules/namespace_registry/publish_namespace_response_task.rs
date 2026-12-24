use std::sync::Arc;

use moqt::RequestFailure;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::modules::{
    domain::{session_id::SessionId, track_key::TrackNamespace},
    namespace_registry::{NamespaceRegistry, announcement::AnnouncementId},
    session::publisher::PublishNamespaceResponse,
};

pub(super) struct PublishNamespaceResponseTask {
    _join_handle: JoinHandle<()>,
}

impl PublishNamespaceResponseTask {
    pub(super) fn run(
        registry: Arc<NamespaceRegistry>,
        session_id: SessionId,
        track_namespace: TrackNamespace,
        announcement: AnnouncementId,
        response: PublishNamespaceResponse,
    ) -> Self {
        let join_handle = tokio::spawn(
            async move {
                match response.await {
                    Ok(()) => tracing::debug!("PUBLISH_NAMESPACE accepted"),
                    Err(error) => {
                        tracing::warn!(
                            session_id = %session_id,
                            track_namespace = %track_namespace,
                            ?error,
                            "PUBLISH_NAMESPACE not accepted"
                        );
                        if matches!(
                            error,
                            RequestFailure::Rejected { .. } | RequestFailure::Redirected { .. }
                        ) {
                            registry
                                .publish_namespace_refused(
                                    session_id,
                                    &track_namespace,
                                    announcement,
                                )
                                .await;
                        }
                    }
                }
            }
            .in_current_span(),
        );
        Self {
            _join_handle: join_handle,
        }
    }
}
