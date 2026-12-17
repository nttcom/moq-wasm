# `serde_json` for JSON Text

**Status:** Accepted (2026-11-13)

## What

`serde_json` 1.x parses and writes JSON text, together with the `serde` derives ([serde.md](serde.md)).

## Context

- `draft-ietf-moq-msf-02` §5.1.1 states: *"A subscriber MUST NOT attempt to parse a catalog version which it does not understand."* Before, every consumer (`recorder`, `live-translate`, `egress-gateway`, `moq-cli`, and `sdk/js`) deserialized catalogs with `serde_json` directly and never checked `version`. Delta updates (§5.1.6) omit `version` (§5.3), so validation must read the JSON document before it builds a `Catalog`.
- `telemetry_report::log_record` and `SpanRecordLayer` build JSON telemetry records that the Python SDK hands to Python.

## Alternatives

- **`Catalog::check(&self)` after deserialization** (`msf`): Keeps `serde_json` out of `msf`, but every consumer must call it, and delta updates fail deserialization before they can be told apart from malformed JSON.
- **A custom `Deserialize` that checks `version`** (`msf`): Hides validation inside `serde` and loses typed refusal reasons inside the `serde` error type.
- **`pythonize`** (`python`): Converts `serde_json::Value` directly into Python objects without intermediate JSON text, but adds a crate for low-volume records that a background sink thread parses a few at a time.

## Decision

Use `serde_json`. It is already in the workspace lock, so no package adds a crate.

## Usage

- **`msf`** (2026-11-13): Moved from a dev-dependency to a regular dependency. `msf::Catalog::parse` centralizes catalog parsing and rejects unsupported `version` values and delta updates.
- **`python`** (2026-11-16): `wait_log_records` returns each telemetry record as JSON text, and the Python sink thread parses it with `json.loads` ([tracing-subscriber.md](tracing-subscriber.md)). The cost is one serialize and parse round trip per record.
- **`telemetry`**: Serializes and deserializes relay snapshot JSON in `telemetry::relay_stats` ([serde.md](serde.md)).
