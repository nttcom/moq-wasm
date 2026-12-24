# [S] Tell listeners when a `BroadcastCatalog` stops waiting for the publisher

Next: decide what a refused wait does at `sdk/js/src/media/player/broadcastCatalog.ts:193`.

## Goal

When the relay refuses the SUBSCRIBE sent while the publisher is absent, the page learns that nobody waits any more. Today it is only logged: `LivePlayer` stays at `waitingForPublisher` and `RemoteBroadcast` stays empty after the publisher returns, until something calls `start()`.

## Plan

Open: report the refusal to the listeners, or keep retrying.
