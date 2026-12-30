use std::sync::Arc;

use bytes::Bytes;
use moq_wasm::media::BroadcastTrackWriter;
use moq_wasm::{ExtensionHeaders, TrackWriter as SessionTrackWriter};

use crate::errors::{MoqError, anyhow_error};
use crate::runtime::{RuntimeValue, SessionContext};

enum Writer {
    Session(Arc<SessionTrackWriter>),
    Broadcast(Arc<BroadcastTrackWriter>),
}

/// A track this session publishes, directly or through a broadcast.
#[derive(uniffi::Object)]
pub struct TrackWriter {
    inner: RuntimeValue<Writer>,
}

impl TrackWriter {
    pub(crate) fn new_session(writer: SessionTrackWriter, context: SessionContext) -> Self {
        Self {
            inner: RuntimeValue::new(Writer::Session(Arc::new(writer)), context),
        }
    }

    pub(crate) fn new_broadcast(writer: BroadcastTrackWriter, context: SessionContext) -> Self {
        Self {
            inner: RuntimeValue::new(Writer::Broadcast(Arc::new(writer)), context),
        }
    }
}

#[uniffi::export]
impl TrackWriter {
    /// Writes one object, starting a new group when `new_group` is true.
    /// Returns the object's group id when a subscriber took it, `None`
    /// otherwise; the object is cached either way.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn write(&self, payload: Vec<u8>, new_group: bool) -> Result<Option<u64>, MoqError> {
        let payload = Bytes::from(payload);
        let headers = ExtensionHeaders::default();
        let write = async {
            match &*self.inner {
                Writer::Session(writer) => writer.write(payload, new_group, headers).await,
                Writer::Broadcast(writer) => writer.write(payload, new_group, headers).await,
            }
        };
        let result = self.inner.context().scoped(write).await;
        result.map_err(anyhow_error)
    }

    /// Writes `payload` as a group of its own.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn write_group(&self, payload: Vec<u8>) -> Result<Option<u64>, MoqError> {
        let payload = Bytes::from(payload);
        let write = async {
            match &*self.inner {
                Writer::Session(writer) => writer.write_group(payload).await,
                Writer::Broadcast(writer) => writer.write_group(payload).await,
            }
        };
        let result = self.inner.context().scoped(write).await;
        result.map_err(anyhow_error)
    }

    /// Resolves `true` once a SUBSCRIBE for the track is answered, and `false`
    /// once the session has ended.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next_subscriber(&self) -> bool {
        let next = async {
            match &*self.inner {
                Writer::Session(writer) => writer.next_subscriber().await,
                Writer::Broadcast(writer) => writer.next_subscriber().await,
            }
        };
        self.inner.context().scoped(next).await
    }

    /// Ends every subscription to the track with PUBLISH_DONE.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn close(&self) -> Result<(), MoqError> {
        let end = async {
            match &*self.inner {
                Writer::Session(writer) => writer.end().await,
                Writer::Broadcast(writer) => writer.end().await,
            }
        };
        let result = self.inner.context().scoped(end).await;
        result.map_err(anyhow_error)
    }
}
