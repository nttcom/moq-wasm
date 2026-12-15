use std::sync::Arc;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use moqt::{
    TrackName, TrackNamespace, client,
    publish::{OriginalPublisher, WriteOutcome},
};
use msf::CATALOG_TRACK_NAME;
use tokio::sync::Mutex;

use super::{NamespaceState, ensure_origin_track};
use crate::{
    broadcast::{build_catalog, is_cmaf},
    stream_ledger::StreamLedger,
};

/// Writes a namespace's catalog as a new group, when the catalog changes and
/// when `CatalogRefreshTask` resends it.
pub(super) struct CatalogTrack {
    pub(super) client: Arc<client::Session>,
    origin: OriginalPublisher,
    namespace: Vec<String>,
    pub(super) track_namespace: TrackNamespace,
    pub(super) state: Arc<Mutex<NamespaceState>>,
    ledger: StreamLedger,
    sending: Mutex<()>,
}

impl CatalogTrack {
    pub(super) fn new(
        client: Arc<client::Session>,
        origin: OriginalPublisher,
        namespace: Vec<String>,
        track_namespace: TrackNamespace,
        state: Arc<Mutex<NamespaceState>>,
        ledger: StreamLedger,
    ) -> Self {
        Self {
            client,
            origin,
            namespace,
            track_namespace,
            state,
            ledger,
            sending: Mutex::new(()),
        }
    }

    /// Publishes the non-CMAF tracks and the catalog track, then writes the
    /// catalog as a new group. The caller announces the namespace first, since
    /// the relay routes a PUBLISH by its namespace. The non-CMAF tracks are
    /// published before the catalog is sent, so a viewer subscribing to a
    /// track it read there finds the relay already ingesting it; the relay
    /// would otherwise forward the SUBSCRIBE here. CMAF tracks wait for that
    /// SUBSCRIBE, so the uplink carries them only while someone watches them.
    ///
    /// Sends do not overlap, so a snapshot built earlier cannot be written
    /// last. Sends nothing once `end` forgot the catalog, as for a refresh
    /// that was due before the end.
    pub(super) async fn send(&self) -> Result<()> {
        let _sending = self.sending.lock().await;
        let track_namespace = &self.track_namespace;
        let catalog = {
            let guard = self.state.lock().await;
            guard.ensure_open()?;
            let Some(metadata) = &guard.catalog else {
                return Ok(());
            };
            // MSF draft-02 §5.2.2 lists the fields as they are, split at `/`.
            build_catalog(&self.namespace.join("/"), metadata)?
        };
        let published_tracks = catalog
            .tracks
            .iter()
            .filter(|track| !is_cmaf(track))
            .map(|track| track.name.as_str());
        for track_name in published_tracks.chain([CATALOG_TRACK_NAME]) {
            self.publish_track(track_name).await?;
        }
        let payload = Bytes::from(catalog.to_json());
        tracing::debug!(track_namespace = %track_namespace, catalog = %String::from_utf8_lossy(&payload), "catalog snapshot");
        self.state.lock().await.catalog_sent_since_tick = Some(true);
        let bytes = payload.len();
        let outcome = self
            .origin
            .write_group(
                track_namespace,
                &TrackName::from(CATALOG_TRACK_NAME),
                payload,
            )
            .await
            .context("send catalog group")?;
        self.ledger
            .record_group(CATALOG_TRACK_NAME, &outcome, bytes);
        match outcome {
            WriteOutcome::Sent(placement) => {
                tracing::info!(track_namespace = %track_namespace, group_id = placement.location.group_id, "catalog sent");
            }
            WriteOutcome::Stopped(_) => {
                tracing::info!(track_namespace = %track_namespace, "subscriber stopped the catalog group");
            }
            WriteOutcome::NotSent => {}
        }
        Ok(())
    }

    /// Forgets the catalog, so it is neither refreshed nor subscribable any
    /// more, then ends the catalog track with PUBLISH_DONE. Updating the
    /// catalog again publishes it again.
    pub(super) async fn end(&self) -> Result<()> {
        let _sending = self.sending.lock().await;
        let track_namespace = &self.track_namespace;
        {
            let mut guard = self.state.lock().await;
            if guard.disconnected {
                bail!("MoQ publisher disconnected");
            }
            guard.catalog = None;
            guard.catalog_sent_since_tick = None;
        }
        self.origin
            .end_track(track_namespace, &TrackName::from(CATALOG_TRACK_NAME))
            .await?;
        self.ledger.finish(CATALOG_TRACK_NAME);
        tracing::info!(track_namespace = %track_namespace, track_name = CATALOG_TRACK_NAME, "track removed");
        Ok(())
    }

    async fn publish_track(&self, track_name: &str) -> Result<()> {
        let retention = self.state.lock().await.retention(track_name);
        ensure_origin_track(&self.origin, &self.track_namespace, track_name, retention).await?;
        self.state
            .lock()
            .await
            .published_tracks
            .insert(track_name.to_string());
        Ok(self.client.publish(&self.namespace, track_name).await?)
    }
}
