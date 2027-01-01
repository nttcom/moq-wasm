# [M] Model `ReviewSession` with tla-ts

Next: list the stretches between two `await`s of `run`, `pollLiveEdge`, and `end` in `sdk/js/src/media/player/reviewSession.ts`.

## Goal

A model in `docs/architecture/wasm/models/` shows that no order of seek, end, and a moving live edge leaves an ended session acting. The `LocalBroadcast` model found a source left published after `close`.

## Plan

Follow `docs/architecture/wasm/models/README.md`, and reproduce each violation on the real class.
