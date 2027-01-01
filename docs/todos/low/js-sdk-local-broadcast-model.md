# [M] Model `LocalBroadcast` with tla-ts

Next: list the stretches between two `await`s of `addSource`, `remove`, and `close` in `sdk/js/src/media/localBroadcast.ts`.

## Goal

A model in `docs/architecture/wasm/models/` shows that no order of add, remove, and close leaves a source captured or published. The `TrackSubscriptions` model found a dropped `PUBLISH_DONE` in code with no known bug.

## Plan

Follow `docs/architecture/wasm/models/README.md`, and reproduce each violation on the real class.
Go on to `ReviewSession` only if this model finds a real bug.
