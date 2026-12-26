use std::{pin::Pin, sync::Arc};

use moqt::RequestFailure;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::modules::{
    domain::{session_id::SessionId, track_key::TrackNamespace},
    namespace_registry::{NamespaceRegistry, announcement::AnnouncementId},
    session::{publisher::PublishNamespaceResponse, session_repository::SessionRepository},
};

pub(super) struct PublishNamespaceResponseTask {
    _join_handle: JoinHandle<()>,
}

impl PublishNamespaceResponseTask {
    pub(super) fn run(
        registry: Arc<NamespaceRegistry>,
        sessions: Arc<tokio::sync::Mutex<SessionRepository>>,
        session_id: SessionId,
        track_namespace: TrackNamespace,
        announcement: AnnouncementId,
        response: PublishNamespaceResponse,
    ) -> Self {
        // Boxed: a refusal delivers the next announcement, which runs this task
        // again.
        let answered: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(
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
                                    &sessions,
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
            _join_handle: tokio::spawn(answered),
        }
    }
}
