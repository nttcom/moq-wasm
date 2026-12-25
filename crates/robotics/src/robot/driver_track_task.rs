use broadcast::TrackDecryption;
use moqt::{
    TrackNamespace,
    client::{GroupStartOptions, PublishRequest},
};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    record::{Action, decode_object},
    tracks::TrackKind,
};

#[derive(Debug, Clone, PartialEq)]
pub(super) struct DriverRecord {
    pub(super) sender: String,
    pub(super) action: Action,
}

pub(super) struct DriverTrack {
    pub(super) request: PublishRequest,
    pub(super) options: GroupStartOptions,
    pub(super) namespace: TrackNamespace,
    pub(super) sender: String,
    pub(super) decryption: Option<TrackDecryption>,
    pub(super) record_sender: mpsc::UnboundedSender<DriverRecord>,
}

/// Accepts a driver's PUBLISH and reads its records: the PUBLISH_OK waits on the
/// relay, so the robot's loop does not send it.
///
/// Each record is a group on its own stream, so groups may arrive out of order.
pub(super) struct DriverTrackTask {
    handle: JoinHandle<()>,
}

impl DriverTrackTask {
    pub(super) fn run(track: DriverTrack) -> Self {
        Self {
            handle: tokio::spawn(track.read()),
        }
    }
}

impl Drop for DriverTrackTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl DriverTrack {
    async fn read(self) {
        let subscription = match self.request.accept_current_group(self.options).await {
            Ok(subscription) => subscription,
            Err(error) => {
                tracing::warn!(%error, track_namespace = %self.namespace, track_name = TrackKind::Action.name(), "driver track not accepted");
                return;
            }
        };
        tracing::debug!(track_namespace = %self.namespace, track_name = TrackKind::Action.name(), "driver track read");
        let done = subscription.done();
        tokio::pin!(done);
        let mut last_read = None;
        loop {
            let object = tokio::select! {
                object = subscription.next() => object,
                _ = &mut done => return,
            };
            let object = match object {
                Ok(Some(object)) => object,
                Ok(None) => return,
                Err(error) => {
                    tracing::debug!(%error, track_namespace = %self.namespace, track_name = TrackKind::Action.name(), "driver track ended");
                    return;
                }
            };
            let Some(object) = TrackDecryption::decrypt(self.decryption.as_ref(), object) else {
                continue;
            };
            let location = (object.group_id, object.object_id);
            if last_read.is_some_and(|last| location <= last) {
                continue;
            }
            last_read = Some(location);
            for action in decode(&self.namespace, &object.payload) {
                let record = DriverRecord {
                    sender: self.sender.clone(),
                    action,
                };
                if self.record_sender.send(record).is_err() {
                    return;
                }
            }
        }
    }
}

fn decode(namespace: &TrackNamespace, payload: &[u8]) -> Vec<Action> {
    match decode_object::<Action>(payload) {
        Ok(records) => records.into_iter().map(|record| record.data).collect(),
        Err(error) => {
            tracing::warn!(%error, track_namespace = %namespace, track_name = TrackKind::Action.name(), "malformed driver record dropped");
            Vec::new()
        }
    }
}
