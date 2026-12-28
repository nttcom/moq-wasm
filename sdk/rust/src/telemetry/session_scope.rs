use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use telemetry_report::{Scoped, in_scope, new_token_scope, scoped};

/// Which session a future or call belongs to, so its logs and spans are
/// reported with that session's latest token; see `Session::scoped`. It does
/// not keep the session alive.
#[derive(Debug, Clone, Copy)]
pub struct SessionScope(u64);

impl SessionScope {
    pub(crate) fn new(token: Option<&Arc<Mutex<String>>>) -> Self {
        Self(new_token_scope(token))
    }

    pub fn scoped<F: Future>(self, future: F) -> Scoped<F> {
        scoped(self.0, future)
    }

    /// As `scoped`, for a call that is not async, such as one that starts
    /// tasks.
    pub fn run<R>(self, call: impl FnOnce() -> R) -> R {
        in_scope(self.0, call)
    }

    pub(crate) fn id(self) -> u64 {
        self.0
    }
}
