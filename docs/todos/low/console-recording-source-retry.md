# [S] Let a recording's tile recover when its catalog is not there at first

Next: in `listsMedia` (`services/console/web/src/recordingPlayback.ts:516`), call `catalogText` again for a limited time while the publisher is absent.

## Goal

A tile starts to play when its catalog becomes available a moment later. `BroadcastCatalog` already keeps waiting for the publisher, but the console closes it on the first absence and shows 「再生できません」 until the user opens the recording again. Found by reading; not reproduced.

## Plan

Keep a limit, so a recording without a catalog still ends in the error text.
