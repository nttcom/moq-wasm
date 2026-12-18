use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Semaphore;

use super::connection_wrapper::ConnectionWrapper;
use super::in_memory_draft18_sessions_wrapping;
use crate::{
    Session,
    modules::transport::transport_connection::{BoxedConnection, BoxedSendStream},
};

/// Grants one unidirectional stream open per permit on the wrapped client
/// transport; an open with none waits for the next permit.
#[derive(Debug)]
pub(crate) struct StreamOpenGate {
    permits: Semaphore,
}

impl StreamOpenGate {
    fn new(permits: usize) -> Self {
        Self {
            permits: Semaphore::new(permits),
        }
    }

    /// Takes every permit currently available, so later opens wait.
    pub(crate) async fn drain(&self) {
        let available = self.permits.available_permits();
        if available > 0 {
            self.permits
                .acquire_many(u32::try_from(available).unwrap())
                .await
                .unwrap()
                .forget();
        }
    }

    pub(crate) fn add_permits(&self, permits: usize) {
        self.permits.add_permits(permits);
    }

    async fn acquire(&self) {
        self.permits.acquire().await.unwrap().forget();
    }
}

pub(crate) async fn in_memory_draft18_sessions_gating_open_uni(
    permits: usize,
) -> (Session, Session, Arc<StreamOpenGate>) {
    let gate = Arc::new(StreamOpenGate::new(permits));
    let transport_gate = gate.clone();
    let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
        Box::new(GatedOpenUni {
            inner,
            gate: transport_gate,
        })
    })
    .await;
    (client, server, gate)
}

#[derive(Debug)]
struct GatedOpenUni {
    inner: BoxedConnection,
    gate: Arc<StreamOpenGate>,
}

#[async_trait]
impl ConnectionWrapper for GatedOpenUni {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        self.gate.acquire().await;
        self.inner.open_uni().await
    }
}
