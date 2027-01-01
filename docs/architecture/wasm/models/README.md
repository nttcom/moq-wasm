# `wasm` tla-ts models

Models of the state machines listed in [`../state-machines.md`](../state-machines.md), from the browser SDK (`sdk/js/src`), checked with [tla-ts](../../decisions/tla-ts.md). Run them after changing the state logic of the code they load; CI does not.

| Model | Checks |
| --- | --- |
| `review_clock.tla.ts` | `ReviewClock`: the position stays at the anchor while a review loads, and never passes what could play |
| `playback_group.tla.ts` | `PlaybackGroup`: players are placed by the current position and share the pause, and `ended` means that every known range is over |
| `broadcast_catalog.tla.ts` | `BroadcastCatalog`: at most one SUBSCRIBE that is unanswered or accepted, nothing to replay once it stopped, and a started catalog keeps subscribing. Handwritten: compare it with the code when either changes |
| `local_broadcast.tla.ts` | `LocalBroadcast`: once closed it lists no source, and a resolved `close` left no listed or closing source. Handwritten: compare it with the code when either changes |
| `track_subscriptions.tla.ts` | `TrackSubscriptions` with `VideoSwitcher`: every open subscription is held, none its publisher ended is, and Forward follows the pause. Handwritten: compare it with the code when either changes |

## Running
Needs Node 22.22+. `playback_group.tla.ts` takes about two minutes, the others a few seconds.

```sh
docs/architecture/wasm/models/check.sh                       # every model
docs/architecture/wasm/models/check.sh review_clock.tla.ts   # one model
```

A violation prints the calls that lead to it, one state per call.

## Conventions
- A top-level `let` is state. Give it a value: without one, tla-ts starts it at every value of its type.
- An exported function that changes state is an action, called in any order with every value of its parameter types. Bound time and other growing values, or the run does not end.
- An exported function that takes nothing and returns a boolean must be true in every state.
- Load the SDK's class instead of copying it. Fake only its surroundings, such as `performance.now`, `setTimeout`, and the players.
- An `async` function runs as one step. To model a race across `await`, move the state logic into a synchronous class that the model can load. While that is not worth a refactor, write the model by hand, one action per stretch between two `await`s.
- A handwritten model names its code in a `// models: <path>` line, and `.github/workflows/models.yml` lists that path. CI (`model-sync`) then warns when the code changes without the model.
- Reproduce a violation of a handwritten model on the real code before fixing it: the model can allow an order that the code cannot reach.
- To check that an invariant is not vacuous, break the code it guards and confirm that the model fails.
