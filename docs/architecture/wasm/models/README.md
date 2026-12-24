# `wasm` tla-ts models

Models of state machines in the browser SDK (`sdk/js/src`), checked with [tla-ts](../../decisions/tla-ts.md). Run them after changing the state logic of the code they load; CI does not.

| Model | Checks |
| --- | --- |
| `review_clock.tla.ts` | `ReviewClock`: the position stays at the anchor while a review loads, and never passes what could play |
| `playback_group.tla.ts` | `PlaybackGroup`: players are placed by the current position and share the pause, and `ended` means that every range is over |

## Running
Needs Node 24+. `playback_group.tla.ts` takes about two minutes, `review_clock.tla.ts` a few seconds.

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
- An `async` function runs as one step. To model a race across `await`, write one action per stretch between two `await`s.
- To check that an invariant is not vacuous, break the code it guards and confirm that the model fails.
