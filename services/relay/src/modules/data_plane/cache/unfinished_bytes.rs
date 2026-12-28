use std::sync::atomic::{AtomicU64, Ordering};

use crate::modules::domain::{session_id::SessionId, session_peer::SessionPeer};

const CLIENT_LIMIT: u64 = 64 * 1024 * 1024;
/// A relay peer carries the tracks of many publishers.
const RELAY_LIMIT: u64 = 512 * 1024 * 1024;

/// The object bytes one session may make the relay hold, both as a publisher
/// (this module) and as a subscriber (`egress::sending_bytes`).
pub(crate) const fn session_byte_limit(peer: SessionPeer) -> u64 {
    match peer {
        SessionPeer::Client => CLIENT_LIMIT,
        SessionPeer::Relay => RELAY_LIMIT,
    }
}

/// The bytes of one publisher session's objects that are still arriving:
/// their payload pieces with `PIECE_OVERHEAD_BYTES` each, their extension
/// headers as decoded and `OBJECT_OVERHEAD_BYTES` each. The session may hold
/// them up to a limit.
#[derive(Debug)]
pub(crate) struct UnfinishedBytes {
    pub(crate) publisher_session_id: SessionId,
    held: AtomicU64,
    limit: u64,
}

impl UnfinishedBytes {
    pub(crate) fn new(publisher_session_id: SessionId, peer: SessionPeer) -> Self {
        Self::with_limit(publisher_session_id, session_byte_limit(peer))
    }

    pub(crate) fn with_limit(publisher_session_id: SessionId, limit: u64) -> Self {
        Self {
            publisher_session_id,
            held: AtomicU64::new(0),
            limit,
        }
    }

    pub(crate) fn held(&self) -> u64 {
        self.held.load(Ordering::Relaxed)
    }

    /// The bytes of one more arriving object, none so far.
    pub(crate) fn object(&self) -> UnfinishedObject<'_> {
        UnfinishedObject {
            session: self,
            held: 0,
        }
    }
}

/// The bytes of one arriving object, given back when dropped.
pub(crate) struct UnfinishedObject<'a> {
    session: &'a UnfinishedBytes,
    held: u64,
}

impl UnfinishedObject<'_> {
    pub(crate) fn publisher_session_id(&self) -> SessionId {
        self.session.publisher_session_id
    }

    /// Counts `len` more bytes, or returns false and counts nothing when they
    /// would take the session over its limit.
    #[must_use]
    pub(crate) fn add(&mut self, len: usize) -> bool {
        let len = len as u64;
        let added = self
            .session
            .held
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                held.checked_add(len)
                    .filter(|held| *held <= self.session.limit)
            });
        if added.is_err() {
            return false;
        }
        self.held += len;
        true
    }
}

impl Drop for UnfinishedObject<'_> {
    fn drop(&mut self) {
        self.session.held.fetch_sub(self.held, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const LIMIT: u64 = 100;
    const STREAMS: usize = 4;

    #[derive(Debug, Clone)]
    enum Step {
        Start(usize),
        Append(usize, usize),
        End(usize),
    }

    fn step() -> impl Strategy<Value = Step> {
        let len = prop_oneof![0..=1usize, 1..40usize, 99..=101usize];
        prop_oneof![
            (0..STREAMS).prop_map(Step::Start),
            (0..STREAMS, len).prop_map(|(stream, len)| Step::Append(stream, len)),
            (0..STREAMS).prop_map(Step::End),
        ]
    }

    proptest! {
        #[test]
        fn the_count_is_the_sum_of_the_arriving_objects_and_never_over_the_limit(
            steps in prop::collection::vec(step(), 0..200),
        ) {
            // Arrange
            let session = UnfinishedBytes::with_limit(SessionId::new(1), LIMIT);
            let mut objects: [Option<UnfinishedObject<'_>>; STREAMS] = Default::default();
            let mut model = [0u64; STREAMS];

            for step in steps {
                // Act
                match step {
                    Step::Start(stream) => {
                        objects[stream] = Some(session.object());
                        model[stream] = 0;
                    }
                    Step::Append(stream, len) => {
                        if let Some(object) = &mut objects[stream] {
                            let fits = model.iter().sum::<u64>() + len as u64 <= LIMIT;
                            prop_assert_eq!(object.add(len), fits);
                            if fits {
                                model[stream] += len as u64;
                            }
                        }
                    }
                    Step::End(stream) => {
                        objects[stream] = None;
                        model[stream] = 0;
                    }
                }

                // Assert
                prop_assert_eq!(session.held(), model.iter().sum::<u64>());
                prop_assert!(session.held() <= LIMIT);
            }
            drop(objects);
            prop_assert_eq!(session.held(), 0);
        }
    }
}
