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

Use `tracing-subscriber`. It is already in the workspace lock through `relay`, `telemetry-otlp`, `vts`, and other services, so no package adds a crate. In the SDKs, record construction lives in the target-independent `telemetry-report`, which is unit-tested on the host ([telemetry-report/architecture.md](../telemetry-report/architecture.md)).

## Usage

- **`moqt`** (2026-10-13): A dev-dependency with `env-filter`. The shared test-server helper installs a `fmt` subscriber that writes through libtest capture (`with_test_writer`), filtered by `RUST_LOG` (default `warn`). Passing tests stay silent, and a failing test prints its logs, which matters for the tests that open real QUIC connections and fail intermittently. Most `moqt` async tests use current-thread `#[tokio::test]`, so spawned tasks stay inside the capture of the test thread. Raise verbosity per run with `RUST_LOG=moqt=debug cargo test -p moqt`. As a dev-dependency it never reaches dependent crates.
- **`wasm`** (2026-10-31): A `wasm32`-only dependency with `default-features = false` and the features `registry` and `std`. `setLogSink` installs a global `registry()` with a `LevelFilter` and a custom `Layer`. The layer converts events through `telemetry_report::log_record` into `{ timeMs, level, target, message, fields }` JSON records for the `onLog` callback of the page. When `init({ onSpan })` is set, a second layer (`telemetry_report::SpanRecordLayer`, `INFO` and above) emits each closed span as a `SpanRecord`. Before, every event on `wasm32` was discarded, including the `tracing::warn!` dropped-frame diagnostics in `sdk/js/wasm/media_broadcast.rs` and the client telemetry sent to ClickStack. Pages get structured records through `init({ onLog, logLevel })` instead of preformatted console strings ([wasm/browser-sdk.md](../wasm/browser-sdk.md)).
- **`python`** (2026-11-16): The same features as `wasm`, with the workspace crate `telemetry-report`. `moq_wasm.init` is the Python counterpart of the browser SDK's `init({ logLevel, onLog, onSpan })`, and `telemetry_report::SpanRecordLayer` and `log_record` need a `Registry`. `set_log_sink` installs a global `Registry` with a layer that queues `log_record`s, and `SpanRecordLayer` when spans are enabled. A Python daemon thread drains the queue with the GIL released and forwards the records to `logging` and the `init` callbacks ([serde_json.md](serde_json.md)).

## Consequences

- Records keep typed fields, target, and level without text parsing. `LevelFilter` drops events below the threshold before allocation.
- `Registry` pulls `sharded-slab` and `thread_local` into the wasm binary.
- `fmt` stays off on `wasm32`, because its default timer reads `SystemTime`, which panics on `wasm32-unknown-unknown`.
- The subscriber is global. A second `init({ onLog })` in the browser rejects, and a Python process that installs its own subscriber cannot also install the module's.

## References

- [tracing-subscriber `Layer`](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/layer/trait.Layer.html)
