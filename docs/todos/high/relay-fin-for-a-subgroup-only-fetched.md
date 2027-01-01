# [M] Send no FIN for a subgroup known only from a FETCH

Next: in a `RelayHarness` test, cache objects 0 and 1 as a FETCH does, send an End Group update that rescans the cache, then open the subgroup with object 2. `next_subgroup_object_for` (`services/relay/src/modules/data_plane/cache/track_cache/open_subgroup.rs:467`) answers `Finished` for a subgroup that never opened.

## Goal

The viewer gets 0, 1, 2. Today it gets 0, 1 and a FIN, and `ScheduledRuns::record` (`services/relay/src/modules/data_plane/egress/scheduler.rs:108`) skips the opening as the same run, so the FIN is false (draft-14 §10.4.3).

## Plan

No FIN for such a subgroup unless the rest of its group is known, and schedule its first live opening from the next unsent object.
