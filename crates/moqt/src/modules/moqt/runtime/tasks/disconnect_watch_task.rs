use std::sync::Arc;

use tracing::{Instrument, Span};

use crate::{
    SessionEvent,
    modules::executor::{self, JoinHandle},
    modules::extensions::mutex::lock_ignoring_poison,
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
                drop(lock_ignoring_poison(&connection.violation_report));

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
