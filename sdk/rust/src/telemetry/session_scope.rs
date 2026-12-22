use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use telemetry_report::{Scoped, new_token_scope, scoped};

#[derive(Clone, Copy)]
pub(crate) struct SessionScope(u64);

impl SessionScope {
    pub(crate) fn new(token: Option<&Arc<Mutex<String>>>) -> Self {
        Self(new_token_scope(token))
    }

    pub(crate) fn scoped<F: Future>(self, future: F) -> Scoped<F> {
        scoped(self.0, future)
    }

    pub(crate) fn id(self) -> u64 {
        self.0
    }
}
