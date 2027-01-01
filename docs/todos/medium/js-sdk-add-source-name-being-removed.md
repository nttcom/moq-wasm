# [S] Decide what `addSource` does with a name whose removal is pending

Next: check what the old source's removal does to the new one's tracks on the real publisher (`sdk/js/src/media/localBroadcast.ts`, `addSource`).

## Goal

A suspected bug, found by reading. `publishTrack` rejects a track of a source until its removal ends; `addSource` accepts it, so two native sources hold the same track names.
