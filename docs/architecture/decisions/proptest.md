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

Verifies wire codecs and protocol state machines.

**Wire framing and varints**
- Draft-14 control messages round-trip identically and consume every encoded byte.
- Varints of either draft decode identically across arbitrary byte-chunk splits.
- Framed control streams, subgroup streams, and FETCH responses of either draft decode identically across arbitrary chunk splits.

**Draft-18 and cross-version relaying**
- Received draft-18 Track Properties re-encode byte-identically regardless of integer encoding width. Calling setters re-encodes only the modified properties.
- Draft-18 `SUBSCRIBE`, `SUBSCRIBE_NAMESPACE`, `PUBLISH`, `FETCH`, and `PUBLISH_DONE` round-trip up to draft-18 limits (`FETCH` reads publisher group order as `Ascending`, and reason phrases truncate at 1,024 bytes). They fail to encode only for a `DELETE` auth token or an inverted range.
- Sequences of model `SUBSCRIBE_UPDATE`s encoded as draft-18 `REQUEST_UPDATE`s match the receiver baseline state. Received Subscription Filters cover the same groups.
- Cross-draft forwarding (`SUBSCRIBE`, `TRACK_STATUS`, `SUBSCRIBE_NAMESPACE`, `PUBLISH_NAMESPACE`, `PUBLISH`, `PUBLISH_DONE`, and `FETCH`) preserves meaning up to the fields a draft omits: reason phrases truncated at 1,024 bytes on a UTF-8 boundary, fields absent in draft-14 `PUBLISH`, and `PUBLISH_DONE` codes undefined in draft-14. Encoding fails only at exact draft limits (draft-14: empty namespaces or integers `>= 2^62`; draft-18: empty namespace fields, `DELETE` tokens, or inverted ranges).

**Session state**
- During session migration, `GroupCutover` delivers each group from at most one subscription (all objects or none). It starts from the current subscription only at a group start, while the previous subscription may still deliver that group. Once the cutover is fixed, and signalled exactly then, it lies above every group taken from the previous subscription and at or below every group taken from the current one.
- `UpdateWaiters` hands every REQUEST_UPDATE answer to the caller of the update it answers, when updates are written or withdrawn one at a time.
- `ObjectLedger` rejects an object copy if and only if it conflicts with an accepted copy, so malformation detection does not depend on arrival order.
- Across 300 connections of one session (more than the 256 that an 8-bit generation held), every request registered under a (connection, wire ID) pair gets its own logical ID, which maps back to that wire ID on that connection only. Every peer-assigned track alias gets its own logical alias, for wire IDs at block, 2^56, 2^62, and 64-bit edges.

Shared strategies live in `modules/test_support/control_message_strategies.rs` and `modules/test_support/object_strategies.rs`. They bias toward encoding boundaries that uniform generation rarely hits: varint width edges, and object and group gaps of `0..=3` where deltas are omitted or shortened. `wire_noise()` checks panic and stall safety on malformed bytes, not round-trip fidelity on valid messages, so it does not replace these properties.

### `playout`

Verifies the playback decisions on simulated time.

- `render_audio` fills every sample of `out` with finite values in `[-1, 1]` for any arrival order, including pause, reset, format changes, silence, and gaps.
- Rendered capture time goes back at most the 100 ms contiguous tolerance across overlapping chunks, skips, silence, and clock shifts.
- Once a stream is steady again after late chunks and a stall, playback returns to normal speed and stays there.
- A steady audio stream with jitter below the target hides no loss (`audio_breaks == 0`, `concealed == 0`) after warm-up.
- Video due times do not decrease for increasing capture times between clock shifts.
- `JitterBuffer::spread_micros` matches a brute-force sliding-window model.
- `AdaptiveBitrate` decisions only ever name a rung of the ladder.

### `mediapack`

Checks two properties of the byte-stream demuxers.

- **Chunk-boundary invariance:** MPEG-TS, FLV, fragmented MP4, and Annex-B demuxers emit identical events from a fixture regardless of how the input bytes are chunked. The ADTS reader recovers generated frames across arbitrary splits.
- **Mux and demux round trip:** Demuxing the output of the MPEG-TS and RTP muxers recovers the generated video and audio samples and timestamps, also when adjacent RTP packets are reordered.

Network and file reads deliver streams in arbitrary chunk sizes, so container boundaries land inside or between chunks. Shared helpers `test_support::cuts` and `test_support::push_in_chunks` split and feed inputs for every format test.

### `broadcast`

Tests `GroupAlignment` across arbitrary interleavings of source video, rendition video, and audio, including repeated timestamps.

- The group IDs of every track strictly increase, so `OriginalPublisher` always accepts them.
- All tracks use only source-assigned group IDs, and a rendition keyframe that matches a remembered source keyframe reuses its ID.
- Each CMAF fragment starts the exact group that its LOC sibling started (`draft-ietf-moq-cmsf-01` §3.2).

`GroupAlignment` receives source video, renditions, and audio in unpredictable orders, and the fMP4 muxer buffers one frame and shifts duplicate decode times. Example tests missed a bug where a repeated-DTS CMAF keyframe started its own group.

### `relay`

Tests the known-position bookkeeping of the cache against brute-force reference models.

- **`KnownRanges`:** After arbitrary range insertions and removals, `covers_until` and `end_of_range_containing` match a position set, and stored ranges stay disjoint and non-adjacent.
- **Upstream FETCH ingestion:** An ascending upstream FETCH response records its full range minus the stretches marked unknown.
- **`plan_fetch`:** Plans exactly the unexpired cached objects in range, in either group order, and emits one unknown stretch through the position before the next object for every unknown run.

The shared generator `test_support::location_strategies` models each group with Object IDs `0..=5`, `u64::MAX`, and one stand-in for intermediate IDs, with groups that start at `0` or end at `u64::MAX` (covering draft-18 ranges that end past the last `Location`). Cache-served FETCH responses emit unknown stretches for unknown positions and omit known empty positions, which tells subscribers that no object exists there. An off-by-one at a range end or group boundary either hides an object or reports a bogus gap, and the combinations of group boundaries, adjacent ranges, expired objects, and descending order outgrow hand-written examples.

### `recorder`

Verifies replay FETCH range matching. `in_fetch_range` includes exactly the locations in `[start, end)` that `draft-14` §9.16.1 and §9.16.3 specify: from Start Location through the object before End Location, or through the entire group when the Object ID of End Location is `0`.

The generator biases toward edge cases: `end` in the group before, equal to, or after `start`, at object `0`, `1`, or next to `start`, and group and object IDs `0` and `u64::MAX`. It checks every location next to `start` and `end`. Replay reads archived objects from storage instead of a track cache, so it has its own range check instead of the one in `moqt`. Range bugs appear at single boundary conditions (inclusive ends, the whole-group `object == 0` rule, same-group bounds), and comparing generated ranges with a spec-derived model catches them on every run.

### `ingest-gateway`

Verifies `ArrivalClamp` across generated interleaved video and audio streams (packet durations `1..=40 ms`, arrival jitter up to `30 ms`, first sample up to `500 ms` late).

- The presentation timestamps of each track strictly increase.
- Once the shift of a track settles, no capture time lies after its arrival time.

`ArrivalClamp` pulls the presentation timestamps of both tracks toward the earliest observed arrival. Whether timestamps stay monotonic depends on the ratio between audio and video packet durations, the correction step, and initial sample lateness. Single-case unit tests missed a bug that stalled 10 ms audio and moved 30 fps video backward beside 5 ms audio. The generated durations are weighted toward real camera intervals (audio: 5, 10, and 20 ms; video: 33.3 and 40 ms).

### `transcode`

Verifies interval frame sampling (`sample_frames`). `select_slot_frames` takes the first frame at or after each slot start: at most one frame per slot, each chosen frame is the first at or after its slot start, chosen timestamps are monotonic, and an empty input selects nothing.

The generator biases toward duplicate timestamps, gaps longer than an interval, and backward steps, and includes a start at `0` and `u64::MAX`.

### `mobile`

Verifies the audio order gates of the player (`player/order.rs`) over generated arrivals, group ends and waits: each object is released at most once and in order, none is lost, and no hold outlives its limit.
