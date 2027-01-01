# `tracing-subscriber` for Test Logs and Client Telemetry

**Status:** Accepted (2026-10-13)

## What

`tracing-subscriber` 0.3 installs the subscriber that turns `tracing` events and spans into output. Services install it through `telemetry-otlp`. The `moqt` tests install a `fmt` subscriber, and the browser and Python SDKs install a `Registry` with custom layers whose records `telemetry-report` builds.

## Context

`moqt`, `broadcast`, and the SDK crates emit `tracing` events and spans. Without an installed subscriber every event is dropped. A failing test shows only the panic, browser and bot events (`SUBSCRIBE`, `PUBLISH`, and connection events) are lost, and requests carry no trace context.

## Alternatives

- **`test-log`** (`moqt`): Adds a crate, and every test needs `#[test_log::test]` instead of one call in the shared helper.
- **`eprintln!` in failing tests** (`moqt`): Instruments only tests that someone edits, and misses library-level events.
- **`tracing-wasm` or `tracing-web`** (`wasm`): Format straight to `console.*` as strings, which loses the structured fields needed for forwarding, and add a crate.
- **A custom `tracing::Subscriber`** (`wasm`): Avoids `Registry`, but span ID allocation and enter and exit bookkeeping, which `Registry` already provides, must be hand-written.
- **Call Python directly from a `tracing` layer** (`python`): Takes the GIL on Tokio workers for every event and stalls session tasks.
- **`pyo3-log`** (`python`): Bridges `log`, not `tracing` spans, so trace context is lost, and adds a crate.

## Decision

Use `tracing-subscriber`. In the SDKs, record construction lives in the target-independent `telemetry-report`, which is unit-tested on the host ([telemetry-report/architecture.md](../telemetry-report/architecture.md)).

## Usage

- **`moqt`**: A dev-dependency with `env-filter`. The `fmt` subscriber writes through libtest capture (`with_test_writer`), so only failing tests print their logs. Capture covers the test thread, which is enough because most `moqt` async tests use the current-thread `#[tokio::test]`. Raise verbosity per run with `RUST_LOG=moqt=debug cargo test -p moqt`.
- **`wasm`**: `default-features = false` with `registry` and `std`, which leaves `fmt` out. Pages get structured records through `init({ onLog, onSpan, logLevel })`.
- **`python`**: The same features as `wasm`. A Python daemon thread drains a queue of records with the GIL released.

## Consequences

- Records keep typed fields, target, and level without text parsing. `LevelFilter` drops events below the threshold before allocation.
- `Registry` pulls `sharded-slab` and `thread_local` into the wasm binary.
- `fmt` stays off on `wasm32`, because its default timer reads `SystemTime`, which panics on `wasm32-unknown-unknown`.
- The subscriber is global. A second `init({ onLog })` in the browser rejects, and a Python process that installs its own subscriber cannot also install the module's.
