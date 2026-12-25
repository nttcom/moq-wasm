# [S] Return as many recordings as `limit` when one recording has many similar passages

Next: reproduce the group query of `services/recorder/src/search_index.rs:678` with a real Qdrant: 20 recordings of 80 near-identical points each, `limit=10`.

## Goal

`GET /apps/{app}/search` returns `limit` recordings when that many match. Qdrant's group search (`SearchIndex::search` in `services/recorder/src/search_index.rs`) stops filling groups when the best points all belong to a few recordings: with 80 points per recording and scores within 0.02 of each other, `limit=10` returned 5 of 20 recordings (Qdrant v1.20.4, synthetic vectors).

## Plan

Ask again without the recordings already found (`must_not` on `recording_id`) until `limit` is reached or a query returns no group.
