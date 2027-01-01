# [S] Send one catalog SUBSCRIBE at a time across `LivePlayer.stop` and `start`

Next: keep the player's own `BroadcastCatalog` across `stop` and `start` while the session and namespace are the same, or make the new one wait for the old SUBSCRIBE (`sdk/js/src/media/player/livePlayer.ts:468`).

## Goal

`stop()` then `start()` on a `LivePlayer` without a shared catalog, while its first catalog SUBSCRIBE is unanswered, never leaves two SUBSCRIBEs of the catalog track on the session, which draft-14 §9.7 forbids. Today each `start` creates a `BroadcastCatalog`, and only one that is reused waits for its unanswered SUBSCRIBE. Found by reading; not reproduced.
