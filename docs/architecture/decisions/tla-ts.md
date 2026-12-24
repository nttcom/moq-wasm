# tla-ts for Models of the Browser SDK (`wasm`)

**Status:** Accepted (2026-12-24)

## What

Check models of the browser SDK's state machines with [tla-ts](https://github.com/aidenybai/tla-ts) (npm package `tla`), pinned to 0.0.24 in `docs/architecture/wasm/models/check.sh`. It turns TypeScript into TLA+ and explores every reachable state. It is run by hand through `npx`, and no `package.json` lists it.

## Context

`ReviewClock` and `PlaybackGroup` broke in orders of calls that no unit test had: a pause while a review loads, or a player added after the group ended. A trial of tla-ts found four such bugs (fixed in #2960 and #2961).

## Alternatives

- **Quint, as for the Rust crates:** Mature, and already in CI. Its models are a second description of the code, which needs trace replay to stay true, and the replay harness is Rust. tla-ts loads the SDK's own classes, so a model of synchronous code cannot drift from it.
- **Property-based tests (`fast-check`):** Run in the unit test suite, but sample call orders instead of covering all of them.
- **More unit tests:** Cover only the orders someone thought of.

## Decision

Use tla-ts for state machines of the browser SDK, and keep Quint for Rust. Run it by hand when changing the state logic of modeled code, not in CI, until it is stable. A bug it finds gets a unit test, which CI runs.

## Consequences

- **Positive:** Every order of calls within the model's bounds is checked against the real code.
- **Negative:** An `async` function runs as one step, so a race across `await` needs a handwritten model that splits it.
- **Negative:** The package is young (first published 2026-10-27). More than one worker crashes 0.0.24 on `playback_group.tla.ts`, so `check.sh` uses one.
- **Negative:** Nothing reports a model that no longer passes until someone runs it.
- **Neutral:** Modeled code must load without the wasm package.
