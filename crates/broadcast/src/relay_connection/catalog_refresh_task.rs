use std::{sync::Arc, time::Duration};

use moqt::executor::{self, AbortOnDrop};

use super::catalog_track::CatalogTrack;

/// Sends of a namespace's catalog are at most two ticks (30 s) apart, half the
/// relay's default RELAY_CACHE_TTL_SECS (draft-ietf-moq-msf-02 §5): a tick
/// resends a catalog only when none was sent since the previous tick.
const CATALOG_REFRESH_TICK: Duration = Duration::from_secs(15);

/// Resends the catalog on a timer, whether or not media flows, and when the
/// session moves to the relay named in a GOAWAY, since that relay has no
/// catalog until the next group. Ends with the session or the broadcast.
pub(super) struct CatalogRefreshTask {
    _join_handle: AbortOnDrop,
}

impl CatalogRefreshTask {
    pub(super) fn run(catalog: Arc<CatalogTrack>) -> Self {
        Self {
            _join_handle: executor::spawn("broadcast-catalog-refresh", Self::refresh(catalog))
                .abort_on_drop(),
        }
    }

    async fn refresh(catalog: Arc<CatalogTrack>) {
        let mut generation = catalog.session.connection_generation();
        let mut may_move = true;
        loop {
            let due = tokio::select! {
                _ = executor::sleep(CATALOG_REFRESH_TICK) => {
                    catalog.state.lock().await.take_refresh_due()
                }
                moved = catalog.session.moved_past(generation), if may_move => {
                    if !moved {
                        may_move = false;
                        continue;
                    }
                    generation = catalog.session.connection_generation();
                    catalog.state.lock().await.catalog_sent()
                }
            };
            if due && !Self::resend(&catalog).await {
                return;
            }
        }
    }

    /// Sends the catalog. A failed send is logged, and a later tick sends the
    /// catalog again. `false` once the session ended or the broadcast closed,
    /// which ends the refresh.
    pub(super) async fn resend(catalog: &CatalogTrack) -> bool {
        let Err(error) = catalog.send().await else {
            return true;
        };
        let state = catalog.state.lock().await;
        if state.disconnected || state.closed {
            tracing::debug!(%error, "catalog refresh ended with the session or the broadcast");
            return false;
        }
        tracing::warn!(%error, track_namespace = %catalog.namespace_path, "catalog refresh failed");
        true
    }
}
