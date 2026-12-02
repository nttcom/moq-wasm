use std::{collections::HashMap, hash::Hash, sync::Arc};

/// One async lock per key, made on first use and dropped once nobody holds
/// or awaits it. It orders work on a key that awaits between its steps and
/// guards no state.
pub(crate) struct KeyedLocks<K> {
    locks: std::sync::Mutex<HashMap<K, Arc<tokio::sync::Mutex<()>>>>,
}

impl<K> Default for KeyedLocks<K> {
    fn default() -> Self {
        Self {
            locks: std::sync::Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash + Clone> KeyedLocks<K> {
    pub(crate) async fn lock(&self, key: K) -> KeyedGuard<'_, K> {
        let lock = self.locks().entry(key.clone()).or_default().clone();
        let guard = lock.lock_owned().await;
        KeyedGuard {
            locks: self,
            key,
            guard: Some(guard),
        }
    }

    fn locks(&self) -> std::sync::MutexGuard<'_, HashMap<K, Arc<tokio::sync::Mutex<()>>>> {
        self.locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.locks().is_empty()
    }
}

pub(crate) struct KeyedGuard<'a, K: Eq + Hash + Clone> {
    locks: &'a KeyedLocks<K>,
    key: K,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl<K: Eq + Hash + Clone> Drop for KeyedGuard<'_, K> {
    /// A caller clones a key's lock only under the map's lock, so a lock the
    /// map alone still references has nobody holding or awaiting it.
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut locks = self.locks.locks();
        if locks
            .get(&self.key)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_key_is_held_by_one_caller_at_a_time_and_forgotten_after() {
        // Arrange
        let locks = KeyedLocks::default();
        let first = locks.lock(1).await;

        // Act
        let second = tokio::time::timeout(std::time::Duration::from_millis(10), locks.lock(1));
        let other_key = locks.lock(2).await;
        let second_waited = second.await.is_err();
        drop(other_key);
        drop(first);

        // Assert
        assert!(second_waited);
        assert!(locks.is_empty());
    }

    #[tokio::test]
    async fn a_key_awaited_by_another_caller_is_kept_for_it() {
        // Arrange
        let locks = Arc::new(KeyedLocks::default());
        let first = locks.lock(1).await;
        let waiter = tokio::spawn({
            let locks = locks.clone();
            async move {
                let _second = locks.lock(1).await;
            }
        });
        tokio::task::yield_now().await;

        // Act
        drop(first);
        waiter.await.unwrap();

        // Assert
        assert!(locks.is_empty());
    }
}
