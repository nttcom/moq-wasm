# [S] Decide what `removeSource` does while `addSource` is pending

Next: choose whether the pending `addSource` rejects (`sdk/js/src/media/localBroadcast.ts`, `removeSource`).

## Goal

A page that stops a source while its permission prompt is open ends with it stopped. Today `removeSource` resolves at once and the source is published later.
