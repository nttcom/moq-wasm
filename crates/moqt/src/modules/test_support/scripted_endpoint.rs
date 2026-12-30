use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, oneshot};

use super::within;
use crate::{
    AuthorizationTokenSource,
    modules::{
        executor::BoxFuture,
        moqt::{
            domains::{
                connection::{Connection, Lineage},
                session_creator::ClientEndpoint,
                session_events::SessionEventSender,
            },
            version::ControlReceiver,
        },
    },
};

pub(crate) struct Attempt {
    pub(crate) lineage: Lineage,
    pub(crate) to_router: SessionEventSender,
    pub(crate) answer: oneshot::Sender<anyhow::Result<(Connection, ControlReceiver)>>,
}

/// Leaves every connection attempt of a session's router unanswered for the
/// test.
#[derive(Default)]
pub(crate) struct ScriptedEndpoint {
    attempt: Mutex<Option<Attempt>>,
    attempted: Notify,
}

impl ScriptedEndpoint {
    pub(crate) fn is_connecting(&self) -> bool {
        self.attempt
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|attempt| !attempt.answer.is_closed())
    }

    /// Whether a connection was asked for that `attempt` has not taken.
    pub(crate) fn was_dialed(&self) -> bool {
        self.attempt.lock().unwrap().is_some()
    }

    pub(crate) async fn attempt(&self) -> Attempt {
        within(self.attempted.notified()).await;
        self.attempt.lock().unwrap().take().unwrap()
    }

    pub(crate) async fn fail(&self, error: impl Into<anyhow::Error>) {
        let attempt = self.attempt().await;
        assert!(attempt.answer.send(Err(error.into())).is_ok());
    }
}

impl ClientEndpoint for ScriptedEndpoint {
    fn authorization_token(&self) -> Option<&AuthorizationTokenSource> {
        None
    }

    fn yields_new_token(self: Arc<Self>) -> BoxFuture<bool> {
        Box::pin(async { false })
    }

    fn connect(
        self: Arc<Self>,
        _url: String,
        lineage: Lineage,
        event_sender: SessionEventSender,
    ) -> BoxFuture<anyhow::Result<(Connection, ControlReceiver)>> {
        let (answer, answered) = oneshot::channel();
        *self.attempt.lock().unwrap() = Some(Attempt {
            lineage,
            to_router: event_sender,
            answer,
        });
        self.attempted.notify_one();
        Box::pin(async move { answered.await? })
    }

    fn wait_idle(self: Arc<Self>) -> BoxFuture<()> {
        Box::pin(async {})
    }
}
