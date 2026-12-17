use std::sync::Arc;

use crate::{
    Session,
    modules::{
        client::routes::Routes,
        executor::{self, JoinHandle},
    },
};

pub(super) struct EventLoopTask {
    handle: JoinHandle,
    routes: Arc<Routes>,
}

impl EventLoopTask {
    pub(super) fn run(session: Arc<Session>, routes: Arc<Routes>) -> Self {
        let routed = Arc::clone(&routes);
        let handle = executor::spawn("moqt-client-session-events", async move {
            routed.route(&session).await;
        });
        Self { handle, routes }
    }

    pub(super) fn stop(&self) {
        self.handle.abort();
    }
}

impl Drop for EventLoopTask {
    fn drop(&mut self) {
        self.handle.abort();
        self.routes.end();
    }
}
