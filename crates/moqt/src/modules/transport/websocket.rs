pub(crate) mod tungstenite_transport;
pub(crate) mod websocket_client;
pub(crate) mod websocket_listener;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::{Notify, watch};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::modules::{executor, transport::qmux::session_state::wait_until};

pub(crate) const HTTP11_ALPN: &[u8] = b"http/1.1";
pub(crate) const CONNECT_ATTEMPT_HEADER: &str = "moqt-connect-attempt-id";
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Messages are QMux records of at most `max_record_size` (16382 by
/// default); the WebSocket limit sits above it so that an oversized record
/// is answered with QMux's FRAME_ENCODING_ERROR instead of a socket error.
pub(crate) fn web_socket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(64 * 1024))
        .max_frame_size(Some(64 * 1024))
}

#[derive(Default)]
pub(crate) struct LiveConnections {
    count: Mutex<usize>,
    notify: Notify,
}

impl LiveConnections {
    pub(crate) fn track(self: &Arc<Self>, mut transport_ended: watch::Receiver<bool>) {
        *self.count.lock().expect("live connections lock") += 1;
        let live = self.clone();
        executor::spawn(async move {
            let _ = transport_ended.wait_for(|ended| *ended).await;
            *live.count.lock().expect("live connections lock") -= 1;
            live.notify.notify_waiters();
        });
    }

    pub(crate) async fn wait_idle(&self) {
        wait_until(&self.notify, || {
            (*self.count.lock().expect("live connections lock") == 0).then_some(())
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;

    use super::*;
    use crate::modules::test_support::within;

    #[tokio::test]
    async fn wait_idle_ends_only_once_a_tracked_transport_has_ended() {
        // Arrange
        let live = Arc::new(LiveConnections::default());
        let (ended_sender, ended) = watch::channel(false);
        live.track(ended);

        // Act / Assert: pending while the transport is up
        assert!(live.wait_idle().now_or_never().is_none());

        // Act / Assert
        ended_sender.send_replace(true);
        within(live.wait_idle()).await;
    }
}
