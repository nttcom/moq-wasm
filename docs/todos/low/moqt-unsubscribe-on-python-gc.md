# [S] Send UNSUBSCRIBE when Python collects a subscription it never closed

Next: in the Python native `Subscription` / `NamespaceWatch` drop (`sdk/python/src`), hand the last `client::` handle to the tokio runtime instead of dropping it on the Python thread.

## Goal

A Python subscription or watch collected without `close()` unsubscribes, as one dropped in Rust does; today `client::Subscription::drop` runs outside the runtime, so `try_spawn` sends nothing.
When the last reference is instead released on a tokio thread, it does unsubscribe, so whether an unclosed subscription ends depends on the thread.
