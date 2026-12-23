use std::{sync::Arc, time::Duration};

use moqt::executor::{self, AbortOnDrop};

use super::catalog_track::CatalogTrack;
use crate::e2ee::NamespaceKeys;

/// Sends of a namespace's catalog are at most two ticks (30 s) apart, half the
/// relay's default RELAY_CACHE_TTL_SECS (draft-ietf-moq-msf-02 §5): a tick
/// resends a catalog only when none was sent since the previous tick.
const CATALOG_REFRESH_TICK: Duration = Duration::from_secs(15);

pub(super) struct CatalogRefreshTask {
    _join_handle: AbortOnDrop,
}

impl CatalogRefreshTask {
    pub(super) fn run(catalog: Arc<CatalogTrack>, keys: Option<&NamespaceKeys>) -> Self {
        let key_changes = keys.map(NamespaceKeys::send_key_changes);
        Self {
            _join_handle: executor::spawn(
                "broadcast-catalog-refresh",
                Self::refresh(catalog, key_changes),
            )
            .abort_on_drop(),
        }
    }

    async fn refresh(
        catalog: Arc<CatalogTrack>,
        mut key_changes: Option<tokio::sync::watch::Receiver<()>>,
    ) {
        let mut generation = catalog.client.connection_generation();
        let mut may_move = true;
        loop {
            let due = tokio::select! {
                _ = executor::sleep(CATALOG_REFRESH_TICK) => {
                    catalog.context.state.lock().await.take_refresh_due()
                }
                moved = catalog.client.moved_past(generation), if may_move => {
                    if !moved {
                        may_move = false;
                        continue;
                    }
                    generation = catalog.client.connection_generation();
                    catalog.context.state.lock().await.catalog_sent()
                }
                _ = send_key_changed(&mut key_changes) => {
                    catalog.context.state.lock().await.catalog_sent()
                }
            };
            if due && !Self::resend(&catalog).await {
                return;
            }
        }
    }

    pub(super) async fn resend(catalog: &CatalogTrack) -> bool {
        let Err(error) = catalog.send().await else {
            return true;
        };
        let state = catalog.context.state.lock().await;
        if state.disconnected || state.closed {
            tracing::debug!(%error, "catalog refresh ended with the session or the broadcast");
            return false;
        }
        tracing::warn!(%error, track_namespace = %catalog.context.track_namespace, "catalog refresh failed");
        true
    }
}

/// Pending for ever without keys, or once the key set is gone.
async fn send_key_changed(key_changes: &mut Option<tokio::sync::watch::Receiver<()>>) {
    let Some(receiver) = key_changes else {
        std::future::pending::<()>().await;
        return;
    };
    if receiver.changed().await.is_err() {
        *key_changes = None;
        std::future::pending::<()>().await;
    }
}
