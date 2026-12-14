use std::sync::{Mutex, MutexGuard};

/// Locks `mutex`, taking the guard even when a panic poisoned it. Use it only
/// for data that a panic cannot leave half-updated, such as a table changed by
/// single map or vector calls. Every other mutex panics on poison with
/// `expect("... poisoned")`; a `Drop` skips its cleanup instead, since a panic
/// there while unwinding aborts the process.
pub(crate) fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
