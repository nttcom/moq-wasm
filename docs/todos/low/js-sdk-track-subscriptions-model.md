# [M] Model `TrackSubscriptions` with tla-ts

Next: list the stretches between two `await`s from `sdk/js/src/media/player/trackSubscriptions.ts:73`, after `docs/todos/high/js-sdk-catalog-overlapping-subscribe.md` is done.

## Goal

A model in `docs/architecture/wasm/models/` shows that no order of subscribe, hand-over, pause, and unsubscribe leaks a subscription or leaves its forwarding state wrong. No such bug is known; `BroadcastCatalog`, which races in the same way, had two.

## Plan

Follow the conventions in `docs/architecture/wasm/models/README.md`, and reproduce each violation on the real class.
Go on to `LocalBroadcast` and `ReviewSession` only if this model finds a real bug.
