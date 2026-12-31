# [S] Send a subgroup that opens again after its records were forgotten

Next: add a `RelayHarness` test: a stream is reset after its header, `TrackCache::evict` runs, and the subgroup opens again with objects 0 and 1.

## Goal

The viewer gets 0, 1 and a FIN. Today it gets nothing, not even a reset (reproduced 2027-01-01): `forget_runs_of_groups` (`services/relay/src/modules/data_plane/cache/track_cache/ledger.rs`) drops the runs of a group without objects, the new run starts at generation 0 again, and `ScheduledRuns::record` (`services/relay/src/modules/data_plane/egress/scheduler.rs`) takes it for one already sent.
Without the eviction, which runs every 5 s, all is sent.

## Plan

Open: number the runs so that a generation never returns for a subgroup, or let the scheduler hold the group's run token.
