# `itf` for Model Trace States

**Status:** Accepted (2026-12-24)

## What

`itf` 0.4 ([informalsystems/itf-rs](https://github.com/informalsystems/itf-rs)) deserializes the values of Quint's ITF traces into Rust types with `serde`. It is a dependency of `quint-replay`, a dev-only crate, so it reaches no shipped binary.

## Context

The model-based tests each parsed the model state field by field from `serde_json::Value`, unwrapping ITF's encodings of integers, sets, maps, and tuples by hand.

## Alternatives

- **Hand-written parsing with `serde_json`:** No new crate, but every test repeats the field mapping.
- **`quint-connect` 0.1.2:** Provides a whole replay framework, but its `Driver::step` is synchronous only, one driver is used for all traces, a step cannot see the previous state, and it has no `--invariant` option.
- **Own `serde::Deserializer` over ITF:** Reimplements what `itf` does.

## Decision

Use `itf` for the values only. `quint-replay` keeps its own loading of traces and its own replay loop, and `mbt.sh` keeps running `quint`.

## Consequences

- **Positive:** A test derives `Deserialize` on the state it compares.
- **Negative:** `serde` ignores a model field the test does not declare, so a field added to the model is not compared until the test adds it.
- **Negative:** It adds `serde_with` and `dashu-int` to the lock.
