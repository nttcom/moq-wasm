# `serde` for Typed Data Boundaries

**Status:** Accepted (2026-09-18)

## What

`serde` (`derive`) maps Rust types to the JSON documents and JavaScript objects that cross a package boundary. `serde_json` reads and writes the JSON text ([serde_json.md](serde_json.md)).

## Context

Packages pass structured data across boundaries. `sdk/js` passes LOC properties between Rust and JavaScript, and `relay` hands relay snapshots to `observability` as JSON.

## Alternatives

- **Hand-written field encoding and decoding** (`telemetry`): Duplicates the field mappings and defaults that `serde` derives, and makes it easier to break compatibility with older snapshots.
- **A separate serde DTO enum in `sdk/js`** (`mediapack`): Keeps `serde` out of `mediapack`, but keeps a duplicate ID-to-name mapping.
- **Build JavaScript objects by hand through `js_sys`** (`mediapack`): Avoids `serde`, but field names become string literals on both sides of the boundary.

## Decision

Derive `Serialize` and `Deserialize` on the shared types. `serde` and `serde_json` are already in the workspace lock.

## Usage

- **`mediapack`** (2026-09-18): Optional, behind the `serde` feature, which also enables `bytes/serde`. Native consumers (`ingest-gateway`, `transcode`, and `sdk/gstreamer`) do not compile it. The feature derives `Serialize` and `Deserialize` for `loc::LocExtension` and `loc::LocValue`. `sdk/js` passes LOC properties across the JavaScript boundary with `serde_wasm_bindgen`. Since the old `packages` crate folded into `mediapack`, `mediapack` owns the single LOC model. The serialized shape `{ id, value: { varint } | { bytes } }` matches `draft-ietf-moq-loc-04` §2.3 and mirrors `sdk/js/src/media/internal/loc.ts`. `serde_json` is a dev-dependency that pins this JSON shape in unit tests.
- **`wasm`**: derives `Deserialize` for the `MoqRangeFilter` objects JavaScript passes (`sdk/js/wasm/range_filters.rs`), read with `serde_wasm_bindgen`.
- **`telemetry`**: `telemetry::relay_stats` defines the shared schema of relay snapshots with `serde` derives and serializes them with `serde_json`. `relay` attaches snapshots as JSON attributes on OTLP log records, and `observability` decodes stored snapshots for `?at=` history queries.
