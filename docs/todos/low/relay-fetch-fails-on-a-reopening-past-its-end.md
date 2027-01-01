# [S] Do not fail a waiting FETCH for a reopened subgroup that lost nothing of its range

Next: in `Ledger::reopen_count_in_group` (`services/relay/src/modules/data_plane/cache/track_cache/ledger.rs:490`), count only the aborted runs that can still have owed an object before the End Location.

## Goal

A `FETCH` waiting in the cache is reset when a subgroup of its group reopens after an abort, also when the aborted stream had passed the End Location and so lost nothing of the range.
The new run's first Object ID cannot tell: it follows the highest cached object, which an earlier `FETCH` may have brought from past the End Location while the live stream was still below it.

## Plan

Bound by the last object the aborted run received live, which the ledger does not record per subgroup.
