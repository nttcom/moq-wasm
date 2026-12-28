use moq_wasm::media::loc_timestamp_micros;
use moq_wasm::{Location as RustLocation, ReceivedObject, Subscription as RustSubscription};

use crate::errors::{MoqError, anyhow_error};
use crate::runtime::{RuntimeValue, SessionContext};

/// One object of a track, with the LOC Timestamp property when present.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Object {
    pub group_id: u64,
    pub subgroup_id: u64,
    pub object_id: u64,
    pub publisher_priority: u8,
    pub payload: Vec<u8>,
    /// The LOC Timestamp in microseconds (draft-ietf-moq-loc-04 §2.3.1.1).
    pub timestamp_micros: Option<u64>,
}

impl Object {
    pub(crate) fn from_received(object: ReceivedObject) -> Self {
        Self {
            group_id: object.group_id,
            subgroup_id: object.subgroup_id,
            object_id: object.object_id,
            publisher_priority: object.publisher_priority,
            timestamp_micros: loc_timestamp_micros(&object.extension_headers),
            payload: object.payload.to_vec(),
        }
    }
}

/// A location (draft-14 §1.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Location {
    pub group_id: u64,
    pub object_id: u64,
}

impl From<RustLocation> for Location {
    fn from(location: RustLocation) -> Self {
        Self {
            group_id: location.group_id,
            object_id: location.object_id,
        }
    }
}

/// The PUBLISH_DONE that ended a subscription.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PublishDone {
    /// The PUBLISH_DONE code's name, e.g. `TRACK_ENDED`.
    pub code: String,
    pub reason: String,
}

/// A subscription, read with `next` until the publisher ends it; dropping it
/// sends UNSUBSCRIBE.
#[derive(uniffi::Object)]
pub struct Subscription {
    inner: RuntimeValue<RustSubscription>,
}

impl Subscription {
    pub(crate) fn new(subscription: RustSubscription, context: SessionContext) -> Self {
        Self {
            inner: RuntimeValue::new(subscription, context),
        }
    }
}

#[uniffi::export]
impl Subscription {
    /// The next object, or `None` once the publisher ends the track or the
    /// session ends.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next(&self) -> Option<Object> {
        match self.inner.context().scoped(self.inner.next()).await {
            Ok(Some(object)) => Some(Object::from_received(object)),
            Ok(None) => None,
            Err(error) => {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    "subscription stream ended with an error"
                );
                None
            }
        }
    }

    /// The largest location SUBSCRIBE_OK reported.
    pub fn largest(&self) -> Option<Location> {
        self.inner.largest().map(Location::from)
    }

    /// The PUBLISH_DONE that ends the subscription, or `None` when the
    /// session ended or `close` was called without one.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn done(&self) -> Option<PublishDone> {
        self.inner
            .context()
            .scoped(self.inner.done())
            .await
            .map(|done| PublishDone {
                code: done.code.name().to_string(),
                reason: done.reason,
            })
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn set_forward(&self, forward: bool) -> Result<(), MoqError> {
        self.inner
            .context()
            .scoped(self.inner.set_forward(forward))
            .await
            .map_err(anyhow_error)
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn set_priority(&self, priority: u8) -> Result<(), MoqError> {
        self.inner
            .context()
            .scoped(self.inner.set_priority(priority))
            .await
            .map_err(anyhow_error)
    }

    /// Asks the publisher to start a new group; `false` for a track without
    /// dynamic groups.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn request_new_group(&self, largest_group: Option<u64>) -> Result<bool, MoqError> {
        self.inner
            .context()
            .scoped(self.inner.request_new_group(largest_group))
            .await
            .map_err(anyhow_error)
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn end_before_group(&self, group_id: u64) -> Result<(), MoqError> {
        self.inner
            .end_before_group(group_id)
            .await
            .map_err(anyhow_error)
    }

    /// Sends UNSUBSCRIBE.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn close(&self) -> Result<(), MoqError> {
        self.inner
            .context()
            .scoped(self.inner.close())
            .await
            .map_err(anyhow_error)
    }
}
