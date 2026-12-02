use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::mem::DropGuard;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::task::{Context, Poll};

use crate::span_record::entered_span_scope;

thread_local! {
    static TASK_SCOPE: Cell<Option<u64>> = const { Cell::new(None) };
}

/// The token of each scope `new_token_scope` opened with one.
static SCOPE_TOKENS: LazyLock<Mutex<HashMap<u64, Weak<Mutex<String>>>>> =
    LazyLock::new(Mutex::default);
static NEXT_SCOPE: AtomicU64 = AtomicU64::new(0);

type SpawnedTask = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A new scope, such as a session's, whose records carry `token`'s value at
/// the time they are emitted, as `token_of` reads it.
pub fn new_token_scope(token: Option<&Arc<Mutex<String>>>) -> u64 {
    let scope = NEXT_SCOPE.fetch_add(1, Ordering::Relaxed);
    if let Some(token) = token {
        let mut tokens = SCOPE_TOKENS.lock().unwrap();
        tokens.retain(|_, token| token.strong_count() > 0);
        tokens.insert(scope, Arc::downgrade(token));
    }
    scope
}

/// The token of `scope`; `None` outside a scope, for a scope opened without
/// a token, or once the token is dropped.
pub fn token_of(scope: Option<u64>) -> Option<String> {
    let token = SCOPE_TOKENS.lock().unwrap().get(&scope?)?.upgrade()?;
    let token = token.lock().unwrap().clone();
    Some(token)
}

/// Polls each task `moqt::executor::spawn` starts in the scope it was
/// spawned in, so a session's tasks keep its token; pass it to
/// `moqt::executor::set_spawn_wrapper`.
pub fn carry_scope(future: SpawnedTask) -> SpawnedTask {
    match current_scope() {
        Some(scope) => Box::pin(scoped(scope, future)),
        None => future,
    }
}

pub fn scoped<F: Future>(scope: u64, future: F) -> Scoped<F> {
    Scoped {
        scope,
        future: Box::pin(future),
    }
}

pub struct Scoped<F> {
    scope: u64,
    future: Pin<Box<F>>,
}

impl<F: Future> Future for Scoped<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let scope = self.scope;
        in_scope(scope, || self.future.as_mut().poll(cx))
    }
}

pub fn in_scope<R>(scope: u64, f: impl FnOnce() -> R) -> R {
    let _restore = DropGuard::new(TASK_SCOPE.replace(Some(scope)), |previous| {
        TASK_SCOPE.set(previous)
    });
    f()
}

/// The scope of the innermost span `SpanRecordLayer` saw entered on this
/// thread, else that of the `Scoped` future or `in_scope` call running;
/// `None` outside both.
pub fn current_scope() -> Option<u64> {
    entered_span_scope().or_else(|| TASK_SCOPE.get())
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use super::*;

    fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
        let mut future = Box::pin(future);
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn a_scoped_future_sees_its_scope_only_while_polled() {
        // Act
        let inside = poll_once(scoped(3, async { current_scope() }));

        // Assert
        assert_eq!(inside, Poll::Ready(Some(3)));
        assert_eq!(current_scope(), None);
    }

    #[test]
    fn a_token_scope_reads_the_token_s_value_until_the_token_is_dropped() {
        // Arrange
        let token = Arc::new(Mutex::new("first".to_string()));
        let scope = new_token_scope(Some(&token));
        let untokenized = new_token_scope(None);

        // Act
        *token.lock().unwrap() = "second".to_string();
        let refreshed = token_of(Some(scope));
        drop(token);

        // Assert
        assert_eq!(refreshed.as_deref(), Some("second"));
        assert_eq!(token_of(Some(scope)), None);
        assert_eq!(token_of(Some(untokenized)), None);
        assert_eq!(token_of(None), None);
    }

    #[test]
    fn a_task_spawned_in_a_scope_runs_in_it() {
        // Arrange
        let seen = Arc::new(Mutex::new(None));
        let task_seen = seen.clone();
        let task: SpawnedTask = Box::pin(async move {
            *task_seen.lock().unwrap() = Some(current_scope());
        });

        // Act
        let carried = in_scope(7, || carry_scope(task));
        let _ = poll_once(carried);

        // Assert
        assert_eq!(*seen.lock().unwrap(), Some(Some(7)));
    }

    #[test]
    fn an_inner_scope_wins_and_the_outer_one_comes_back() {
        // Act
        let (inner, outer) = in_scope(1, || (in_scope(2, current_scope), current_scope()));

        // Assert
        assert_eq!((inner, outer), (Some(2), Some(1)));
    }
}
