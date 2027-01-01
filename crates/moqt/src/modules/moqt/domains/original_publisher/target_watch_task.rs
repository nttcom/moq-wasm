use std::sync::Weak;

use tokio::sync::{Mutex, watch};

use super::{OriginState, TrackKey};
use crate::modules::{executor, moqt::domains::session_context::PublishSubscriptionTarget};

/// Follows the connections that take one PUBLISH of `key`: a move adds and
/// drops them without an event for the application, which changes the track's
/// demand. Ends with the PUBLISH.
pub(super) fn run(
    state: Weak<Mutex<OriginState>>,
    key: TrackKey,
    mut targets: watch::Receiver<Vec<PublishSubscriptionTarget>>,
) {
    executor::spawn("OriginalPublisher Target Watch", async move {
        while targets.changed().await.is_ok() {
            let Some(state) = state.upgrade() else {
                return;
            };
            if let Some(track) = state.lock().await.tracks.get_mut(&key) {
                track.follow_targets();
            }
        }
    });
}
