use anyhow::{Result, anyhow};
use broadcast::Broadcast;
use moqt::{TrackNamespace, publish::OutgoingObject};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use crate::tracks::TrackKind;

const MAX_WAITING_RECORDS: usize = 64;

/// Sends the robot's records, so that neither the robot's loop nor the
/// application's waits on the relay. Of the `control` records that wait, only
/// the newest is sent: it alone says who drives.
///
/// The task is not aborted on drop: it still sends the records that wait, and
/// ends once they are sent or the session has ended.
pub(super) struct RecordTask {
    control_sender: watch::Sender<Option<OutgoingObject>>,
    episode_sender: mpsc::Sender<(u64, OutgoingObject)>,
    state_sender: mpsc::Sender<OutgoingObject>,
    _handle: JoinHandle<()>,
}

impl RecordTask {
    pub(super) fn run(broadcast: Broadcast) -> Self {
        let (control_sender, control_receiver) = watch::channel(None);
        let (episode_sender, episode_receiver) = mpsc::channel(MAX_WAITING_RECORDS);
        let (state_sender, state_receiver) = mpsc::channel(MAX_WAITING_RECORDS);
        let handle = tokio::spawn(async move {
            tokio::join!(
                send_controls(&broadcast, control_receiver),
                send_episodes(&broadcast, episode_receiver),
                send_states(&broadcast, state_receiver)
            );
        });
        Self {
            control_sender,
            episode_sender,
            state_sender,
            _handle: handle,
        }
    }

    pub(super) fn control(&self, object: OutgoingObject) {
        self.control_sender.send_replace(Some(object));
    }

    /// Fails, dropping the record, when `MAX_WAITING_RECORDS` already wait.
    pub(super) fn episode(&self, id: u64, object: OutgoingObject) -> Result<()> {
        self.episode_sender.try_send((id, object)).map_err(|_| {
            anyhow!(
                "{MAX_WAITING_RECORDS} episode records wait for the relay; this one was dropped"
            )
        })
    }

    pub(super) fn state_sender(&self) -> mpsc::Sender<OutgoingObject> {
        self.state_sender.clone()
    }
}

async fn send_controls(
    broadcast: &Broadcast,
    mut receiver: watch::Receiver<Option<OutgoingObject>>,
) {
    while receiver.changed().await.is_ok() {
        let Some(object) = receiver.borrow_and_update().clone() else {
            continue;
        };
        if let Err(error) = broadcast
            .send_object(TrackKind::Control.name(), object)
            .await
        {
            tracing::warn!(%error, track_namespace = %TrackNamespace::from(broadcast.namespace()), "control record not sent");
        }
    }
}

async fn send_episodes(broadcast: &Broadcast, mut receiver: mpsc::Receiver<(u64, OutgoingObject)>) {
    while let Some((id, object)) = receiver.recv().await {
        if let Err(error) = broadcast
            .send_object(TrackKind::Episode.name(), object)
            .await
        {
            tracing::warn!(%error, track_namespace = %TrackNamespace::from(broadcast.namespace()), episode_id = id, "episode record not sent");
        }
    }
}

async fn send_states(broadcast: &Broadcast, mut receiver: mpsc::Receiver<OutgoingObject>) {
    while let Some(object) = receiver.recv().await {
        if let Err(error) = broadcast.send_object(TrackKind::State.name(), object).await {
            tracing::debug!(%error, track_namespace = %TrackNamespace::from(broadcast.namespace()), "state record not sent");
        }
    }
}
