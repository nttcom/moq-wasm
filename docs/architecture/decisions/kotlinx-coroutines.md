# kotlinx-coroutines for the Android SDK (`moqwasm`)

**Status:** Accepted (2026-12-28)

## What

Add `kotlinx-coroutines-android` 1.11.0 as an `api` dependency of `moqwasm` and expose the pulled FFI objects as `Flow` through `asFlow()` helpers.

## Context

UniFFI 0.33's async Kotlin bindings are `suspend fun`s implemented with `suspendCancellableCoroutine`, and the SDK presents streams as cold `Flow`s whose cancellation drops the FFI object ([mobile/sdk.md](../mobile/sdk.md)). The Swift side uses structured concurrency; Kotlin apps already expect coroutines, and cancellation must reach `finally` so `destroy()` runs.

## Alternatives

- **Callbacks or `Iterator` wrappers:** Need a thread per stream, lose structured cancellation, and do not map to the Flutter plugin's async methods.
- **`java.util.concurrent.Future`:** No cancellation-triggered cleanup without polling and no backpressure.
- **A private coroutine runtime inside the SDK:** Reinvents dispatchers and still needs `kotlinx.coroutines` in generated bindings.

## Decision

Depend on `kotlinx-coroutines-android` (and its core) as `api`, use `Dispatchers.Main` for CameraX lifecycle calls, and implement `BroadcastWatch.asFlow()`, `CatalogStream.asFlow()`, `FollowedTrack.asFlow()`, `Subscription.asFlow()` and `LogStream.asFlow()` with a `flow { ... } finally { destroy() }` body. Cancelling the collector destroys the FFI object, which unsubscribes or aborts its Rust task.
