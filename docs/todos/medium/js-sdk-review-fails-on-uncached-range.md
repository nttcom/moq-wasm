# [XS] Treat TRACK_DOES_NOT_EXIST and NOT_SUPPORTED of a review FETCH as an evicted range

Next: add both to `EVICTED_RANGE_CODES` at `sdk/js/src/media/player/reviewFetch.ts:9`, with a test.

## Goal

A review of a range nobody can serve any more skips it and goes on. A relay answers `TRACK_DOES_NOT_EXIST` when it has no publisher to ask, and passes on a publisher's `NOT_SUPPORTED`; the player reports both as a failed review.
Found by reading.

## Plan

Open: `TRACK_DOES_NOT_EXIST` for an audio or video track that never existed must still show an error.
