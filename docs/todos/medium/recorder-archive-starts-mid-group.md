# [M] Find why a recorded video archive can start inside a group

Next: check whether a subscription accepted while the relay knows no Largest Location filters out a partial group: `NextGroupStart` then resolves to `{0, 0}` (`crates/moqt/src/modules/moqt/control_plane/control_messages/messages/parameters/filter_type.rs:50`). Then reproduce with two chained relays, or a relay already caching the track.

## Goal

A recorded video track starts at object 0 of a group. The archives of all 16 test recordings of a `moq-broadcast` participant could not be indexed; the four opened start at object 1 or 15, although `record_part` (`services/recorder/src/archive.rs`) subscribes with `NextGroupStart`.
Reading such archives already works.

## Plan

Ruled out by reading: `CurrentGroup::Skipped` (only omits the joining FETCH), `MediaOnClock::store` (drops the rest of a group after an early object), arrival order (the reader sorts by location).
Ruled out by a test (2026-12-30): the first `NextGroupStart` subscriber through one relay to an `OriginalPublisher` inside a group gets object 0 of the next group.
