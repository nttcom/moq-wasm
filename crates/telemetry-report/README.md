# telemetry-report

Lightweight client-side `tracing` collector that converts events and closed spans into [`telemetry::client_report`](../telemetry/README.md) (`ClientLog` and `ClientSpan`) records and propagates W3C `traceparent` headers without pulling in the OpenTelemetry SDK.

> **Workspace crate**: Internal library used by `sdk/js` (wasm32), `sdk/python`, and `sdk/rust`. Compiles on native targets and `wasm32`.

## Usage

### Native clients (`now_ms`, `random_u64`)

`now_ms` and `random_u64` use `std::time::SystemTime` / `RandomState` and are for **native clients only**. Build `SpanRecordLayer { now_ms, random_byte: || random_u64() as u8, emit }` for closed spans, call `log_record(event, now_ms())` from a custom `Layer` for events, and register `current_traceparent` with `moqt::set_trace_context_provider` so MoQT requests attach the active span's traceparent. Call `continue_trace_from_traceparent` before a span is first entered to attach an incoming `TRACE_CONTEXT`.

### Browser / `wasm32` clients (`SpanRecordLayer` + `log_record`)

On `wasm32`, construct `SpanRecordLayer { now_ms, random_byte, emit }` with JavaScript clock/RNG callbacks, call `log_record(event, js_now_ms())` in a custom `Layer`, and wrap per-session futures with `scoped(scope_id, fut)` to route spans and logs to the right session.

## Public API

| Item | Role |
| --- | --- |
| `now_ms()`, `random_u64()` | Native clock and RNG helpers for `SpanRecordLayer` and `log_record` |
| `SpanRecordLayer { now_ms, random_byte, emit }` | Target-agnostic span layer emitting closed `ClientSpan`s with their optional `u64` scope |
| `log_record(event, time_ms)` | Converts a `tracing::Event` into a `ClientLog` stamped with the active entered span's trace/span IDs |
| `current_traceparent`, `continue_trace_from_traceparent` | Reads the active W3C `traceparent` (`00-<trace>-<span>-01`) or attaches an incoming one to a new span |
| `scoped(scope, future)`, `in_scope(scope, f)`, `current_scope()` | Associates async tasks and spans with an opaque `u64` scope (e.g. a browser session ID) |

## Behavior & caveats

- **`continue_trace_from_traceparent` requirements**: Must be called **before** the span is first entered, and requires the active subscriber to be `tracing_subscriber::Registry` (otherwise it is a no-op). Strictly validates W3C version `00` lowercase-hex non-zero IDs; invalid values are ignored.
- **Scope inheritance**: New spans inherit their parent span's scope, or fall back to `current_scope()` (`scoped`/`in_scope`). The `u64` scope is routing metadata only and is never serialized into `ClientLog` or `ClientSpan`.

## Further reading

- Architecture: [docs/architecture/telemetry-report/architecture.md](../../docs/architecture/telemetry-report/architecture.md)
- Wire record definitions: [`crates/telemetry`](../telemetry/README.md)
