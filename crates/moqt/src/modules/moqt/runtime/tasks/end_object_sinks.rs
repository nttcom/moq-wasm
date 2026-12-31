use std::sync::Arc;

use crate::modules::{executor, moqt::domains::connection::Connection};

/// Ends the connection's object sinks when its last owner drops it. The two
/// receive tasks own it, so a closed connection's sinks end once both have
/// delivered what the transport still hands out; the `ConnectionTasks` of a
/// session that follows GOAWAY owns it too, so that a lost connection keeps its
/// sinks for the one replacing it.
pub(crate) struct EndObjectSinks {
    pub(crate) connection: Arc<Connection>,
}

impl Drop for EndObjectSinks {
    fn drop(&mut self) {
        let connection = self.connection.clone();
        executor::try_spawn("end the object sinks", async move {
            connection.end_object_sinks().await;
        });
    }
}
