use std::{
    ops::Deref,
    sync::{Arc, Mutex, MutexGuard},
};

use moq_wasm::{Session, telemetry::SessionScope};
use tokio::{runtime::Handle, sync::watch};

/// Where a session's objects run: its tokio runtime, and the telemetry scope
/// that gives their log records and spans its token.
#[derive(Clone)]
pub(crate) struct SessionContext {
    handle: Handle,
    scope: SessionScope,
}

impl SessionContext {
    pub(crate) fn new(handle: Handle, session: &Session) -> Self {
        Self {
            handle,
            scope: session.telemetry_scope(),
        }
    }

    pub(crate) fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Runs a call that may start tasks.
    pub(crate) fn enter<R>(&self, call: impl FnOnce() -> R) -> R {
        let _runtime = self.handle.enter();
        self.scope.run(call)
    }

    /// Polls `future` in the session's scope; every async export that uses
    /// the session goes through it.
    pub(crate) fn scoped<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        self.scope.scoped(future)
    }
}

/// A value dropped in its session's context. The client types spawn cleanup
/// (UNSUBSCRIBE, closing a broadcast) from `Drop`, which only runs inside a
/// tokio runtime; foreign threads that release a UniFFI object have no runtime
/// context of their own.
pub(crate) struct RuntimeValue<T> {
    inner: Option<T>,
    context: SessionContext,
}

impl<T> RuntimeValue<T> {
    pub(crate) fn new(inner: T, context: SessionContext) -> Self {
        Self {
            inner: Some(inner),
            context,
        }
    }

    pub(crate) fn context(&self) -> &SessionContext {
        &self.context
    }

    pub(crate) fn get(&self) -> &T {
        self
    }
}

impl<T> Deref for RuntimeValue<T> {
    type Target = T;

    fn deref(&self) -> &T {
        match &self.inner {
            Some(inner) => inner,
            // The value is only taken in `Drop`, when no reference exists.
            None => unreachable!("the runtime value is present until it is dropped"),
        }
    }
}

impl<T> Drop for RuntimeValue<T> {
    fn drop(&mut self) {
        let inner = self.inner.take();
        self.context.enter(|| drop(inner));
    }
}

/// Ends a pulled stream from outside: a pending `next` returns `None`. Swift
/// cannot cancel a pending call, so it closes the stream instead.
pub(crate) struct Closer(watch::Sender<bool>);

impl Closer {
    pub(crate) fn new() -> Self {
        Self(watch::Sender::new(false))
    }

    pub(crate) fn close(&self) {
        self.0.send_replace(true);
    }

    /// The value of `next`, or `None` once closed.
    pub(crate) async fn unless_closed<T>(
        &self,
        next: impl Future<Output = Option<T>>,
    ) -> Option<T> {
        let mut closed = self.0.subscribe();
        tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => None,
            next = next => next,
        }
    }
}

/// A source of values pulled one at a time, which ends with its session or
/// after `close`.
pub(crate) struct Pulled<T> {
    source: RuntimeValue<tokio::sync::Mutex<T>>,
    session: Arc<Session>,
    closer: Closer,
}

impl<T> Pulled<T> {
    pub(crate) fn new(source: T, session: Arc<Session>, context: SessionContext) -> Self {
        Self {
            source: RuntimeValue::new(tokio::sync::Mutex::new(source), context),
            session,
            closer: Closer::new(),
        }
    }

    /// What `read` takes from the source, one caller at a time.
    pub(crate) async fn next<O>(&self, read: impl AsyncFnOnce(&mut T) -> Option<O>) -> Option<O> {
        let next = self.closer.unless_closed(async {
            let mut source = self.source.lock().await;
            tokio::select! {
                biased;
                _ = self.session.closed() => None,
                next = read(&mut source) => next,
            }
        });
        self.source.context().scoped(next).await
    }

    pub(crate) fn close(&self) {
        self.closer.close();
    }
}

/// Locks a plain mutex, recovering the value when a panic poisoned it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
