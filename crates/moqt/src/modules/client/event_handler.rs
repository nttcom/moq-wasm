use std::pin::Pin;

use crate::{
    SessionEvent,
    modules::executor::{MaybeSend, MaybeSync},
};

/// What `EventHandler::handle` returns: `Box::pin(async move { .. })`.
/// Not `async_trait`: rustc would prove `Send` again in every impl, which slows
/// the build.
#[cfg(not(target_arch = "wasm32"))]
pub type HandlerFuture<'a> = Pin<Box<dyn Future<Output = Option<SessionEvent>> + Send + 'a>>;
#[cfg(target_arch = "wasm32")]
pub type HandlerFuture<'a> = Pin<Box<dyn Future<Output = Option<SessionEvent>> + 'a>>;

/// Runs on peer requests before the session's `OriginalPublisher`.
pub trait EventHandler: MaybeSend + MaybeSync {
    /// Returns `event` when it is not taken, for the next handler. The event
    /// loop waits for the call, so do not wait on the peer beyond sending the
    /// answer.
    fn handle(&self, event: SessionEvent) -> HandlerFuture<'_>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HandlerId(pub(super) u64);
