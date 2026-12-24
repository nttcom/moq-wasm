# [S] Send one catalog SUBSCRIBE at a time across `close` and `start`

Next: check how the relay answers a second catalog SUBSCRIBE while it holds the first (`sdk/js/src/media/player/broadcastCatalog.ts:111`).

## Goal

`close()` then `start()` while the first SUBSCRIBE is unanswered never leaves two SUBSCRIBEs of the catalog track on the session, which draft-14 §9.7 forbids. Today both are sent, and the first is unsubscribed once it is answered.

## Plan

Open: make the new `start()` wait for the pending answer, or cancel the pending SUBSCRIBE. Then count `sent` attempts in `oneSubscription` of `docs/architecture/wasm/models/broadcast_catalog.tla.ts`.
