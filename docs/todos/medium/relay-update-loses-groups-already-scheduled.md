# [M] Schedule a subgroup again when an update makes its objects wanted again

Next: reproduce on draft-18 by narrowing End Group while a send task is blocked, then widening it; `ScheduledRuns` never takes a run twice (`services/relay/src/modules/data_plane/egress/scheduler.rs:325`).

## Goal

An update that brings objects back into range gets them delivered. Today the task ends as past End Group (`group_sender.rs:708`) and the run is not scheduled again, so the group is lost.
A Start Location moved back, for a task still waiting at the old start, is the same. Widening End Group alone is unproven. Found by reading.

## Plan

For the moved start, signal the waiting send task to take its start again; draft-14 cannot widen (§9.10).
