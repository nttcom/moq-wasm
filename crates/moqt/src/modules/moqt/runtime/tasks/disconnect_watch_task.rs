use std::sync::{Arc, atomic::Ordering};

use tracing::{Instrument, Span};

use crate::{
    SessionEvent,
    modules::executor::{self, JoinHandle},
    modules::moqt::domains::connection::Connection,
};

pub(crate) struct DisconnectWatchTask;

impl DisconnectWatchTask {
    pub(crate) fn run(connection: Arc<Connection>, session_span: Span) -> JoinHandle {
        executor::spawn(
            "Connection Close Watcher",
            async move {
                connection.transport.closed().await;
                connection.end_pending_fetches();
                if connection.closed_for_violation.load(Ordering::SeqCst) {
                    let _ = connection
                        .event_sender
                        .send(SessionEvent::ProtocolViolation());
                }

                if connection
                    .event_sender
                    .send(SessionEvent::Disconnected())
                    .is_err()
                {
                    tracing::debug!(
                        "disconnect event not delivered: nobody reads the connection's events"
                    );
                }
            }
            .instrument(session_span),
        )
    }
}
