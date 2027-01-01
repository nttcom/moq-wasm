# [M] Check the track and namespace announcement models exhaustively in CI

Next: bound the queue of `docs/architecture/relay/models/namespace_announcements.qnt` and what `track.qnt` leaves open, for an instance with `// expect: ok`.

## Goal

`check.sh` skips a model without an `// expect:` line, so CI replays these two on the code but never checks their `safety`.
TLC did not finish either in 20 min on 16 cores (2027-01-01), not even the announcements with one publisher, subscriber and namespace.

## Plan

TLC also finds `quiescentRecordMatchesTold` violated by a subscriber that is sent PUBLISH_NAMESPACE without a subscription (draft-14 only) and updates its prefix (draft-18 only). Keep those actions apart.
