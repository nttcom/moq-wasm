# Browser SDK State Machines

Catalog of the state machines in `sdk/js/src` that the code encodes in field combinations and `await` order, the explicit states they stand for, and whether a [tla-ts model](models/README.md) checks them. Paths are relative to `sdk/js/src/media/`. The list holds the machines surveyed so far, not every one. `LivePlayer` has too many states for one model, so model the parts it is made of.

Update the row in the PR that adds a model or changes the states. The next machine to model is a TODO in `docs/todos/`, one at a time.

## Synchronous

A model loads the class itself.

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| `ReviewClock` | `anchorMicros`, `pausedAtMs`, `holders`, `started` in `player/reviewClock.ts` | `Unanchored`, `Anchored{Running \| Paused}` × (`Held` → `Started`, never back unless the only follower leaves) | [`review_clock.tla.ts`](models/review_clock.tla.ts) |
| `PlaybackGroup` | `reviewing`, `paused`, `ended`, each member's `placement` in `player/playbackGroup.ts` | `Live`, `Review` × `Playing`, `Paused`, `Ended` | [`playback_group.tla.ts`](models/playback_group.tla.ts) |
| `GroupOrderGate` | `open`, `held`, `timer` in `internal/groupOrderGate.ts` | `Idle`, `Open(group)`, `Holding(group, later groups)` | — |

## Asynchronous

A model of these is handwritten until the state logic moves into a synchronous class. Move it when the logic next changes a lot, not for the model alone.

| Machine | Encoding | Explicit states | Races to check | Model |
| --- | --- | --- | --- | --- |
| `BroadcastCatalog` | `starting`, `generation`, `latest` in `player/broadcastCatalog.ts` | `Stopped`, `Subscribing`, `Subscribed`, `WaitingForPublisher` | `close` and `start` while a SUBSCRIBE is unanswered | [`broadcast_catalog.tla.ts`](models/broadcast_catalog.tla.ts), handwritten |
| `TrackSubscriptions`, per media kind | `subscriptions`, `retiring`, `forwardPaused`, the `updates` chain in `player/trackSubscriptions.ts` | `Absent`, `Opening`, `Active`, `Retiring` × `Forwarding`, `Paused` | Pause, hand-over, or unsubscribe while a SUBSCRIBE is unanswered | [`track_subscriptions.tla.ts`](models/track_subscriptions.tla.ts), handwritten |
| `LocalBroadcast`, per source name | `closed`, `pending`, `sources`, `closing` in `localBroadcast.ts` | `Free`, `Pending`, `Published`, `Closing` | `close` while a source is captured or declared | [`local_broadcast.tla.ts`](models/local_broadcast.tla.ts), handwritten |
| `LocalSource`, per media kind | `tracks`, `setRevisions`, `closed` in `localBroadcast.ts` | `Off`, `Changing(revision)`, `On` | A newer `setVideo` or `close` during a capture; a track that ends by itself | — |
| `ReviewSession` | `ended`, the position of the `run` and `pollLiveEdge` loops in `player/reviewSession.ts` | `Fetching`, `Playing`, `Ended` | `end` during a fetch; the live edge moving meanwhile | — |
