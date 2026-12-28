use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Identifies a session within this relay process. Only
/// [`generate_session_id`] makes one, so no other `u64` can stand in for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SessionId(u64);

impl SessionId {
    #[cfg(test)]
    pub(crate) const fn new(id: u64) -> Self {
        Self(id)
    }

    /// The number for log fields and stats that carry the ID as an integer.
    pub(crate) fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

static LAST_SESSION_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn generate_session_id() -> SessionId {
    let epoch_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_else(|_| LAST_SESSION_ID.load(Ordering::Relaxed).saturating_add(1));

    let previous = LAST_SESSION_ID
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |previous| {
            Some(epoch_nanos.max(previous.saturating_add(1)))
        })
        .expect("the closure always returns Some");
    SessionId(epoch_nanos.max(previous.saturating_add(1)))
}

#[cfg(test)]
mod tests {
    use super::SessionId;

    #[test]
    fn a_session_id_is_logged_as_its_bare_number() {
        // Act / Assert
        assert_eq!(SessionId::new(42).to_string(), "42");
    }
}
