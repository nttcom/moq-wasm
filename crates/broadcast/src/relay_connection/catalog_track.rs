use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use moqt::{TrackName, client, executor, publish::WriteOutcome};
use msf::CATALOG_TRACK_NAME;
use tokio::sync::{Mutex, watch};

use super::BroadcastContext;
use crate::broadcast::{build_catalog, is_cmaf};

/// How long a PUBLISH waits for its answer once the broadcast is closing.
const CLOSING_PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct CatalogTrack {
    pub(super) context: Arc<BroadcastContext>,
    pub(super) client: Arc<client::Session>,
    sending: Mutex<()>,
    closing: watch::Sender<bool>,
}

impl CatalogTrack {
    pub(super) fn new(context: Arc<BroadcastContext>, client: Arc<client::Session>) -> Self {
        Self {
            context,
            client,
            sending: Mutex::new(()),
            closing: watch::Sender::new(false),
        }
    }

    pub(super) fn start_closing(&self) {
        self.closing.send_replace(true);
    }

    pub(super) async fn send(&self) -> Result<()> {
        let _sending = self.sending.lock().await;
        let track_namespace = &self.context.track_namespace;
        let catalog = {
            let guard = self.context.state.lock().await;
            guard.ensure_open()?;
            let Some(metadata) = &guard.catalog else {
                return Ok(());
            };
            // MSF draft-02 §5.2.2 lists the fields as they are, split at `/`.
            build_catalog(&self.context.namespace.join("/"), metadata)?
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
        if self.context.keys.is_none() {
            tracing::debug!(track_namespace = %track_namespace, catalog = %String::from_utf8_lossy(&payload), "catalog snapshot");
        }
        self.context.state.lock().await.catalog_sent_since_tick = Some(true);
        let (outcome, bytes) = self
            .context
            .write_group(CATALOG_TRACK_NAME, payload)
            .await
            .context("send catalog group")?;
        self.context
            .ledger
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

    pub(super) async fn end(&self) -> Result<()> {
        let _sending = self.sending.lock().await;
        let track_namespace = &self.context.track_namespace;
        {
            let mut guard = self.context.state.lock().await;
            if guard.disconnected {
                bail!("MoQ publisher disconnected");
            }
            guard.catalog = None;
            guard.catalog_sent_since_tick = None;
        }
        self.context
            .origin
            .end_track(track_namespace, &TrackName::from(CATALOG_TRACK_NAME))
            .await?;
        self.context.ledger.finish(CATALOG_TRACK_NAME);
        tracing::info!(track_namespace = %track_namespace, track_name = CATALOG_TRACK_NAME, "track removed");
        Ok(())
    }

    async fn publish_track(&self, track_name: &str) -> Result<()> {
        self.context.register_track(track_name).await?;
        self.context
            .state
            .lock()
            .await
            .published_tracks
            .insert(track_name.to_string());
        let mut closing = self.closing.subscribe();
        let unanswered_while_closing = async move {
            let _ = closing.wait_for(|closing| *closing).await;
            executor::sleep(CLOSING_PUBLISH_TIMEOUT).await;
        };
        tokio::select! {
            published = self.client.publish(&self.context.namespace, track_name) => Ok(published?),
            () = unanswered_while_closing => {
                bail!("PUBLISH of {track_name} not answered while the broadcast closed")
            }
        }
    }
}
