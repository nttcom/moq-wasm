# [S] Fix `RemoteBroadcast` firing `onSourceAdd` before `onSourceRemove` on re-add

Next: decide the removal-vs-addition notification order in `RemoteBroadcast.applySources` (`sdk/js/js/src/media/remoteBroadcast.ts:165-189`).

## Goal

When a source disappears (e.g. `onPublisherAbsent` calls `applySources([])` at `remoteBroadcast.ts:109`) and reappears in a later catalog, listeners always receive `onSourceRemove(old)` before `onSourceAdd(new)`.
Today `applySources` notifies `onSourceRemove` asynchronously after `view.dispose()` (`remoteBroadcast.ts:168-172`) while notifying `onSourceAdd` synchronously (`:186-188`), so a returning catalog fires `onSourceAdd(new)` before `onSourceRemove(old)` and name-keyed UIs drop the new tile.

## Plan

Open decision: whether `onSourceRemove` guarantees `view.dispose()` has already finished or only that the view left `sources`.
Options: (1) notify `onSourceRemove(old)` synchronously right after `this.views.delete(name)` and run `view.dispose()` in the background (matching `sources` immediately, while old audio/decoder teardown finishes asynchronously), or (2) keep post-dispose removal and queue a same-name `onSourceAdd(new)` (or view creation) until the old `view.dispose()` settles (strictly serial per name, adding dispose latency to recovery).
