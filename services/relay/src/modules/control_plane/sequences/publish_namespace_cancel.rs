use moqt::namespace::PublishNamespaceCancelHandler;

use crate::modules::{control_plane::relay_context::RelayContext, domain::session_id::SessionId};

pub(crate) struct PublishNamespaceCancel;

impl PublishNamespaceCancel {
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        handler: &PublishNamespaceCancelHandler,
    ) {
        let track_namespace = handler.track_namespace();
        tracing::info!(
            session_id = %session_id,
            track_namespace = %track_namespace,
            error_code = ?handler.error_code(),
            error_reason = %handler.error_reason(),
            "PUBLISH_NAMESPACE_CANCEL received"
        );
        ctx.namespaces
            .publish_namespace_cancelled(&ctx.forwarder.repository, session_id, track_namespace)
            .await;
    }
}
