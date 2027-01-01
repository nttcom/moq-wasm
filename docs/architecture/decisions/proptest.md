# `proptest` for Property-Based Tests

**Status:** Accepted (2026-11-19)

## What

`proptest` (`default-features = false`, feature: `std`) is a dev-dependency of the packages whose codecs, parsers, state machines, or range and timestamp arithmetic need properties over generated inputs ([testing rules](../../../.agents/rules/testing.md)).

## Context

Bugs in these modules showed up on inputs that no example test listed: varint width edges, names and reason phrases at draft length limits, lengths over 32 bits on `wasm32`, non-UTF-8 fields, chunk splits inside a container boundary, repeated timestamps, and off-by-one range ends. Generated inputs explore field combinations automatically, and shrinking reduces a failure to a minimal counterexample.

## Alternatives

- **More example tests:** Check only the inputs that the author anticipated.
- **`quickcheck`:** Ties generation to one `Arbitrary` impl per type. Draft bounds (1 to 32 namespace fields, a 4,096-byte Full Track Name) need newtypes and hand-written `shrink` impls that keep the bounds.
- **`bolero` or `cargo-fuzz`:** Better for crash-finding fuzzing on malformed input. They need nightly Rust, run outside `cargo test`, and do not assert round trips or event equivalence on valid input. They can be added later beside `proptest`, not instead of it.
- **A custom random loop:** No minimal-case shrinking.
- **An exhaustive loop over a small domain or a single cut point:** No shrinking. A fast domain misses `u64::MAX` and widely separated IDs, is too small to fit an expired object between two known ranges across three groups, and a single cut misses multi-chunk splits. One loop per format duplicates boilerplate.
- **A fixed table of cases:** Covers only the listed pairs, for example audio and video durations without jitter or initial sample lateness.

## Decision

Use `proptest`. Combinator strategies encode draft constraints once and keep them while shrinking. Tests run under `cargo test` on stable, 256 cases per property by default (`PROPTEST_CASES` overrides the count). With default features off, it adds four crates to the lock (`proptest`, `rand_xorshift`, `unarray`, and `core_detect`). As a dev-dependency it never reaches dependent crates or binaries.

Failing cases are written to `proptest-regressions/` in the package directory (for example `crates/moqt/proptest-regressions/`) and replayed first on the next run. Commit regression files with their fixes.

## Usage

### `moqt`

The shared strategies in `modules/test_support/` bias toward encoding boundaries that uniform generation rarely hits: varint width edges, and object and group gaps of `0..=3` where deltas are omitted or shortened. `wire_noise()` checks panic and stall safety on malformed bytes, not round-trip fidelity on valid messages, so it does not replace the properties.

### `broadcast`

`GroupAlignment` receives source video, renditions, and audio in unpredictable orders. Example tests missed a bug where a CMAF keyframe with a repeated DTS started its own group.

### `ingest-gateway`

Whether `ArrivalClamp` keeps timestamps monotonic depends on the ratio between audio and video packet durations, the correction step, and initial sample lateness. Single-case unit tests missed a bug that stalled 10 ms audio and moved 30 fps video backward beside 5 ms audio, so the generated durations are weighted toward real camera intervals (audio: 5, 10, and 20 ms; video: 33.3 and 40 ms).
