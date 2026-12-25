use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::modules::{
    data_plane::cache::{
        cached_object::CachedObject, track_cache::TrackCache, unfinished_bytes::session_byte_limit,
    },
    domain::session_peer::SessionPeer,
};

/// The memory of the objects that the send tasks of one downstream session hold
/// while writing them. A subscriber that stops reading blocks those writes, and
/// the cache no longer counts an object it evicts, so a task writes an object
/// only while holding its length here.
#[derive(Debug)]
pub(crate) struct SendingBytes {
    free: Arc<Semaphore>,
    limit: u32,
}

/// The bytes held for one object that takes `len` bytes, given back when dropped.
pub(crate) struct SendingPermit {
    pub(crate) len: usize,
    _permit: OwnedSemaphorePermit,
}

impl Default for SendingBytes {
    fn default() -> Self {
        Self::new(SessionPeer::Client)
    }
}

impl SendingBytes {
    pub(crate) fn new(peer: SessionPeer) -> Self {
        Self::with_limit(u32::try_from(session_byte_limit(peer)).unwrap_or(u32::MAX))
    }

    pub(crate) fn with_limit(limit: u32) -> Self {
        Self {
            free: Arc::new(Semaphore::new(limit as usize)),
            limit,
        }
    }

    /// An object longer than the whole limit takes all of it, so it is still sent.
    fn permits(&self, len: usize) -> u32 {
        u32::try_from(len).map_or(self.limit, |len| len.min(self.limit))
    }

    /// `None` when there is no room now, also while another task waits for it.
    pub(crate) fn try_hold(&self, len: usize) -> Option<SendingPermit> {
        let permit = self.free.clone().try_acquire_many_owned(self.permits(len));
        permit.ok().map(|_permit| SendingPermit { len, _permit })
    }

    /// Waits for room in arrival order. The caller must not keep the object
    /// while it waits.
    pub(crate) async fn hold(&self, len: usize) -> SendingPermit {
        let permit = self.free.clone().acquire_many_owned(self.permits(len));
        let Ok(_permit) = permit.await else {
            unreachable!("the semaphore is never closed");
        };
        SendingPermit { len, _permit }
    }

    /// Holds the bytes of a complete object. When that takes a wait, the
    /// object is dropped meanwhile and read from `cache` again, and `None`
    /// means it left the cache.
    pub(crate) async fn hold_object(
        &self,
        cache: &TrackCache,
        object: Arc<CachedObject>,
    ) -> Option<(SendingPermit, Arc<CachedObject>)> {
        let len = object.loaded_memory_len();
        if let Some(permit) = self.try_hold(len) {
            return Some((permit, object));
        }
        let at = object.object.location;
        drop(object);
        let permit = self.hold(len).await;
        Some((permit, cache.planned_object(at)?))
    }
}
